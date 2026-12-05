//! One parser per agent.
//!
//! A parser is a function `fn(&Path, &ScanConfig) -> ParsedFile` that reads
//! one file of an agent's store and returns its usage events. It is paired
//! with a predicate that picks the agent's files out of a directory walk, and
//! both are registered in `sources` in this file. `claude.rs` is the smallest
//! JSONL parser and `hermes.rs` the smallest SQLite parser.

pub mod agy;
pub mod claude;
pub mod codex;
pub mod dsh;
pub mod hermes;
pub mod openclaw;
pub mod opencode_family;
pub mod pi_family;

use crate::cursor::{file_identity, CachedFileEntry, FileCacheKey, ScanCache, PARSER_CACHE_SCHEMA};
use crate::model::{
    AgentDiagnostics, AgentId, ScanConfig, ScanDiagnostics, ScanError, SkipCounts, SkipReason,
    UsageRecord,
};
use crate::model_id::dated_model_id;
use crate::store::{ScanBudget, ScanStore};
use crate::util::{
    file_mtime_ms, is_sqlite_path, live_wal_mtime_ms, opaque_id, remove_stale_scratch_dirs,
    scan_jsonl_lines, unix_now_ms, DiscoveredFile, WalkLimits,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

pub struct RawCollection {
    pub records: Vec<UsageRecord>,
    pub diagnostics: ScanDiagnostics,
}

/// What a parser returns for one file: the usage events it found and a count
/// of everything it dropped.
#[derive(Debug, Clone, Default)]
pub struct ParsedFile {
    pub records: Vec<UsageRecord>,
    pub skipped: SkipCounts,
}

impl ParsedFile {
    #[must_use]
    pub fn skipped_for(reason: SkipReason) -> Self {
        let mut parsed = Self::default();
        parsed.skipped.add(reason, 1);
        parsed
    }
}

pub(crate) fn read_jsonl<F>(path: &Path, config: &ScanConfig, on_line: F) -> SkipCounts
where
    F: FnMut(usize, &str),
{
    let mut skipped = SkipCounts::default();
    match scan_jsonl_lines(
        path,
        config.max_line_bytes,
        config.max_zstd_decoded_bytes,
        on_line,
    ) {
        Ok(stats) => {
            skipped.add(SkipReason::OversizeLine, stats.oversize_lines);
            skipped.add(SkipReason::InvalidUtf8, stats.invalid_utf8_lines);
            if stats.zstd_truncated {
                skipped.add(SkipReason::TruncatedZstd, 1);
            }
        }
        Err(_) => skipped.add(SkipReason::Unreadable, 1),
    }
    skipped
}

pub(crate) fn decode_json(text: &str, skipped: &mut SkipCounts) -> Option<serde_json::Value> {
    let decoded = serde_json::from_str(text).ok();
    if decoded.is_none() {
        skipped.add(SkipReason::InvalidJson, 1);
    }
    decoded
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TimeAnchor(Option<i64>);

impl TimeAnchor {
    pub(crate) fn observe(&mut self, timestamp_ms: Option<i64>) {
        if timestamp_ms.is_some() {
            self.0 = timestamp_ms;
        }
    }

    pub(crate) fn stamp(&mut self, timestamp_ms: Option<i64>) -> Option<i64> {
        self.observe(timestamp_ms);
        self.0
    }
}

pub struct BudgetedCollection {
    pub records: Vec<UsageRecord>,
    pub diagnostics: ScanDiagnostics,
    pub files_total: u64,
    pub files_done: u64,
    pub newest_pending_mtime_ms: Option<i64>,
    pub live: Vec<FileCacheKey>,
}

pub fn collect_all(config: &ScanConfig, cache: &mut ScanCache) -> Result<RawCollection, ScanError> {
    let collected = collect_budgeted(config, cache, ScanBudget::UNLIMITED)?;
    Ok(RawCollection {
        records: collected.records,
        diagnostics: collected.diagnostics,
    })
}

struct Source {
    agent: AgentId,
    roots: Vec<PathBuf>,
    is_candidate: fn(&Path) -> bool,
    parse: fn(&Path, &ScanConfig) -> ParsedFile,
}

fn is_jsonl(path: &Path) -> bool {
    has_ext(path, "jsonl")
}

fn is_agy_candidate(path: &Path) -> bool {
    has_ext(path, "db") || has_ext(path, "json")
}

fn parse_pi(path: &Path, config: &ScanConfig) -> ParsedFile {
    pi_family::parse_file(AgentId::Pi, path, config)
}

fn parse_omp(path: &Path, config: &ScanConfig) -> ParsedFile {
    pi_family::parse_file(AgentId::Omp, path, config)
}

fn codex_roots(config: &ScanConfig) -> Vec<PathBuf> {
    let mut roots = config.codex_roots.clone();
    if config.allows(AgentId::Codex) {
        for oc_root in &config.openclaw_roots {
            if let Ok(entries) = std::fs::read_dir(oc_root) {
                for entry in entries.flatten() {
                    let codex_home = entry.path().join("agent/codex-home/sessions");
                    if codex_home.is_dir() {
                        roots.push(codex_home);
                    }
                }
            }
        }
    }
    roots
}

/// The registration point: every agent's roots, file predicate and parser.
fn sources(config: &ScanConfig) -> [Source; 10] {
    let source = |agent, roots: &[PathBuf], is_candidate, parse| Source {
        agent,
        roots: roots.to_vec(),
        is_candidate,
        parse,
    };
    [
        source(
            AgentId::Claude,
            &config.claude_roots,
            is_jsonl,
            claude::parse_file,
        ),
        source(
            AgentId::Codex,
            &codex_roots(config),
            is_jsonl_or_zst,
            codex::parse_file,
        ),
        source(
            AgentId::Agy,
            &config.agy_roots,
            is_agy_candidate,
            agy::parse_file,
        ),
        source(AgentId::Pi, &config.pi_roots, is_jsonl, parse_pi),
        source(AgentId::Omp, &config.omp_roots, is_jsonl, parse_omp),
        source(
            AgentId::OpenCode,
            &config.opencode_roots,
            opencode_family::is_opencode_candidate,
            opencode_family::parse_opencode_file,
        ),
        source(
            AgentId::Hermes,
            &config.hermes_roots,
            hermes::is_hermes_db,
            hermes::parse_db,
        ),
        source(
            AgentId::Dsh,
            &config.dsh_roots,
            dsh::is_dsh_session_file,
            dsh::parse_file,
        ),
        source(
            AgentId::Kilo,
            &config.kilo_roots,
            opencode_family::is_kilo_candidate,
            opencode_family::parse_kilo_file,
        ),
        source(
            AgentId::OpenClaw,
            &config.openclaw_roots,
            openclaw::is_openclaw_candidate,
            openclaw::parse_file,
        ),
    ]
}

struct PlannedFile {
    agent_slot: usize,
    path: PathBuf,
    key: Option<FileCacheKey>,
    size: u64,
    mtime_ns: i128,
    freshness_ms: i64,
    is_cacheable: bool,
    parse: fn(&Path, &ScanConfig) -> ParsedFile,
}

enum Outcome {
    Pending,
    Cached(CachedFileEntry),
    Parsed(ParsedFile),
}

const SQLITE_SETTLE_MS: i64 = 2_000;

fn plan_file(
    agent_slot: usize,
    source: &Source,
    file: DiscoveredFile,
    key: Option<FileCacheKey>,
    size: u64,
    mtime_ns: i128,
    now_ms: i64,
) -> PlannedFile {
    let mtime_ms = file_mtime_ms(&file.metadata);
    let (freshness_ms, is_cacheable) = if is_sqlite_path(&file.path) {
        match live_wal_mtime_ms(&file.path) {
            Ok(None) => (
                mtime_ms,
                now_ms.saturating_sub(mtime_ms).saturating_abs() >= SQLITE_SETTLE_MS,
            ),
            Ok(Some(wal_mtime_ms)) => (mtime_ms.max(wal_mtime_ms), false),
            Err(_) => (mtime_ms, false),
        }
    } else {
        (mtime_ms, true)
    };
    PlannedFile {
        agent_slot,
        path: file.path,
        key,
        size,
        mtime_ns,
        freshness_ms,
        is_cacheable: is_cacheable && key.is_some(),
        parse: source.parse,
    }
}

fn sanitize(mut parsed: ParsedFile) -> ParsedFile {
    let before = parsed.records.len();
    parsed.records.retain(|rec| rec.tokens.is_plausible());
    let implausible = (before - parsed.records.len()) as u64;
    parsed
        .skipped
        .add(SkipReason::ImplausibleTokenCount, implausible);

    for rec in &mut parsed.records {
        rec.session_id = opaque_id("session", &rec.session_id);
        rec.dedup_key = opaque_id("event", &rec.dedup_key);
        rec.codex_mirror_turn = rec.codex_mirror_turn.take().map(|(thread, turn)| {
            (
                opaque_id("codex-thread", &thread),
                opaque_id("codex-turn", &turn),
            )
        });
        rec.model = dated_model_id(&rec.model);
    }
    parsed
}

pub fn collect_budgeted(
    config: &ScanConfig,
    store: &mut dyn ScanStore,
    budget: ScanBudget,
) -> Result<BudgetedCollection, ScanError> {
    let now_ms = config.now_unix_ms.unwrap_or_else(unix_now_ms);
    remove_stale_scratch_dirs(&std::env::temp_dir(), SystemTime::now());
    let mut diagnostics = ScanDiagnostics::default();
    let mut agents: Vec<AgentDiagnostics> = Vec::new();
    let mut claimed_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut planned: Vec<PlannedFile> = Vec::new();

    for source in sources(config) {
        if source.roots.is_empty() || !config.allows(source.agent) {
            continue;
        }
        let discovery = crate::util::discover_files(
            &source.roots,
            WalkLimits {
                max_files: config.max_files_per_agent,
                max_file_bytes: config.max_file_bytes,
                max_sqlite_bytes: config.max_sqlite_bytes,
            },
            source.is_candidate,
        );
        let agent_slot = agents.len();
        agents.push(AgentDiagnostics {
            agent: source.agent,
            files_scanned: 0,
            files_cached: 0,
            skipped: discovery.skipped,
            agent_reported_value_micros: 0,
        });
        for file in discovery.files {
            let (key, size, mtime_ns) = file_identity(source.agent, &file.path, &file.metadata);
            if let Some(key) = key {
                if key.dev != 0 && key.ino != 0 && !claimed_inodes.insert((key.dev, key.ino)) {
                    diagnostics.duplicates_dropped =
                        diagnostics.duplicates_dropped.saturating_add(1);
                    continue;
                }
            }
            planned.push(plan_file(
                agent_slot, &source, file, key, size, mtime_ns, now_ms,
            ));
        }
    }

    let mut outcomes: Vec<Outcome> = planned
        .iter()
        .map(|file| {
            file.key
                .filter(|_| file.is_cacheable)
                .and_then(|key| store.lookup(key, file.size, file.mtime_ns))
                .map_or(Outcome::Pending, Outcome::Cached)
        })
        .collect();

    let mut newest_first: Vec<usize> = (0..planned.len())
        .filter(|&seq| matches!(outcomes[seq], Outcome::Pending))
        .collect();
    newest_first.sort_by_key(|&seq| (std::cmp::Reverse(planned[seq].freshness_ms), seq));

    let mut read = |seq: usize, outcomes: &mut Vec<Outcome>| -> bool {
        let file = &planned[seq];
        let parsed = sanitize((file.parse)(&file.path, config));
        let stored = match file.key.filter(|_| file.is_cacheable) {
            Some(key) if parsed.skipped.whole_files() == 0 => {
                store.store(
                    key,
                    &CachedFileEntry {
                        schema: PARSER_CACHE_SCHEMA,
                        size: file.size,
                        mtime_ns: file.mtime_ns,
                        records: parsed.records.clone(),
                        skipped: parsed.skipped,
                    },
                );
                true
            }
            _ => false,
        };
        outcomes[seq] = Outcome::Parsed(parsed);
        stored
    };
    let is_past_deadline = || {
        budget
            .parse_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    };

    let mut stored_any = false;
    let mut reread_every_scan_and_deferred: Vec<usize> = Vec::new();
    for &seq in &newest_first {
        if is_past_deadline() {
            if stored_any {
                break;
            }
            if !planned[seq].is_cacheable {
                reread_every_scan_and_deferred.push(seq);
                continue;
            }
        }
        stored_any |= read(seq, &mut outcomes);
    }
    if !stored_any {
        for seq in reread_every_scan_and_deferred {
            read(seq, &mut outcomes);
        }
    }

    let mut records: Vec<UsageRecord> = Vec::new();
    let mut files_done = 0u64;
    let mut newest_pending_mtime_ms: Option<i64> = None;
    for (file, outcome) in planned.iter().zip(outcomes) {
        let agent = &mut agents[file.agent_slot];
        match outcome {
            Outcome::Pending => {
                newest_pending_mtime_ms = Some(
                    newest_pending_mtime_ms
                        .map_or(file.freshness_ms, |newest| newest.max(file.freshness_ms)),
                );
                continue;
            }
            Outcome::Cached(cached) => {
                agent.files_cached = agent.files_cached.saturating_add(1);
                agent.skipped.merge(&cached.skipped);
                records.extend(cached.records);
            }
            Outcome::Parsed(parsed) => {
                if parsed.skipped.whole_files() == 0 {
                    agent.files_scanned = agent.files_scanned.saturating_add(1);
                }
                agent.skipped.merge(&parsed.skipped);
                records.extend(parsed.records);
            }
        }
        files_done += 1;
    }

    for agent in agents {
        diagnostics.files_scanned = diagnostics
            .files_scanned
            .saturating_add(agent.files_scanned);
        diagnostics.files_cached = diagnostics.files_cached.saturating_add(agent.files_cached);
        diagnostics.files_skipped = diagnostics
            .files_skipped
            .saturating_add(agent.skipped.whole_files());
        diagnostics.skipped.merge(&agent.skipped);
        diagnostics.agents.push(agent);
    }

    Ok(BudgetedCollection {
        records,
        diagnostics,
        files_total: planned.len() as u64,
        files_done,
        newest_pending_mtime_ms,
        live: planned.iter().filter_map(|file| file.key).collect(),
    })
}

pub(crate) fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn is_jsonl_or_zst(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".jsonl") || lower.ends_with(".jsonl.zst") || lower.ends_with(".jsonl.zstd")
}
