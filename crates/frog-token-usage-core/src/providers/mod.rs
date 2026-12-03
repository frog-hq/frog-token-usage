pub mod agy;
pub mod claude;
pub mod codex;
pub mod dsh;
pub mod hermes;
pub mod openclaw;
pub mod opencode_family;
pub mod pi_family;

use crate::cursor::{file_identity, ScanCache};
use crate::model::{
    AgentDiagnostics, AgentId, ScanConfig, ScanDiagnostics, ScanError, SkipCounts, SkipReason,
    UsageRecord,
};
use crate::pricing::PricingCatalog;
use crate::util::{is_sqlite_path, opaque_id, scan_jsonl_lines, DiscoveredFile, WalkLimits};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub struct RawCollection {
    pub records: Vec<UsageRecord>,
    pub diagnostics: ScanDiagnostics,
}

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
            if stats.zstd_truncated {
                skipped.add(SkipReason::TruncatedZstd, 1);
            }
        }
        Err(_) => skipped.add(SkipReason::Unreadable, 1),
    }
    skipped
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

pub fn collect_all(config: &ScanConfig, cache: &mut ScanCache) -> Result<RawCollection, ScanError> {
    let mut collector = Collector {
        config,
        cache,
        pricing: PricingCatalog::builtin(),
        claimed_inodes: HashSet::new(),
        diagnostics: ScanDiagnostics::default(),
        records: Vec::new(),
    };

    collector.collect(
        AgentId::Claude,
        &config.claude_roots,
        |p| has_ext(p, "jsonl"),
        |f, cfg| claude::parse_file(&f.path, cfg),
    );

    let mut codex_roots = config.codex_roots.clone();
    if config.allows(AgentId::Codex) {
        for oc_root in &config.openclaw_roots {
            if let Ok(entries) = std::fs::read_dir(oc_root) {
                for entry in entries.flatten() {
                    let codex_home = entry.path().join("agent/codex-home/sessions");
                    if codex_home.is_dir() {
                        codex_roots.push(codex_home);
                    }
                }
            }
        }
    }
    collector.collect(AgentId::Codex, &codex_roots, is_jsonl_or_zst, |f, cfg| {
        codex::parse_file(&f.path, cfg)
    });

    collector.collect(
        AgentId::Agy,
        &config.agy_roots,
        |p| has_ext(p, "db") || has_ext(p, "json"),
        |f, cfg| agy::parse_file(&f.path, cfg),
    );
    collector.collect(
        AgentId::Pi,
        &config.pi_roots,
        |p| has_ext(p, "jsonl"),
        |f, cfg| pi_family::parse_file(AgentId::Pi, &f.path, cfg),
    );
    collector.collect(
        AgentId::Omp,
        &config.omp_roots,
        |p| has_ext(p, "jsonl"),
        |f, cfg| pi_family::parse_file(AgentId::Omp, &f.path, cfg),
    );
    collector.collect(
        AgentId::OpenCode,
        &config.opencode_roots,
        opencode_family::is_opencode_candidate,
        |f, cfg| opencode_family::parse_opencode_file(&f.path, cfg),
    );
    collector.collect(
        AgentId::Hermes,
        &config.hermes_roots,
        hermes::is_hermes_db,
        |f, cfg| hermes::parse_db(&f.path, cfg),
    );
    collector.collect(
        AgentId::Dsh,
        &config.dsh_roots,
        dsh::is_dsh_session_file,
        |f, cfg| dsh::parse_file(&f.path, cfg),
    );
    collector.collect(
        AgentId::Kilo,
        &config.kilo_roots,
        opencode_family::is_kilo_candidate,
        |f, cfg| opencode_family::parse_kilo_file(&f.path, cfg),
    );
    collector.collect(
        AgentId::OpenClaw,
        &config.openclaw_roots,
        openclaw::is_openclaw_candidate,
        |f, cfg| openclaw::parse_file(&f.path, cfg),
    );

    Ok(RawCollection {
        records: collector.records,
        diagnostics: collector.diagnostics,
    })
}

struct Collector<'a> {
    config: &'a ScanConfig,
    cache: &'a mut ScanCache,
    pricing: PricingCatalog,
    claimed_inodes: HashSet<(u64, u64)>,
    diagnostics: ScanDiagnostics,
    records: Vec<UsageRecord>,
}

impl Collector<'_> {
    fn finish(&self, mut parsed: ParsedFile) -> ParsedFile {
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
            rec.model = self.pricing.canonical_model(&rec.model);
        }
        parsed
    }

    fn collect<P, F>(&mut self, agent: AgentId, roots: &[PathBuf], predicate: P, parser: F)
    where
        P: Fn(&Path) -> bool,
        F: Fn(&DiscoveredFile, &ScanConfig) -> ParsedFile,
    {
        if roots.is_empty() || !self.config.allows(agent) {
            return;
        }
        let discovery = crate::util::discover_files(
            roots,
            WalkLimits {
                max_files: self.config.max_files_per_agent,
                max_file_bytes: self.config.max_file_bytes,
                max_sqlite_bytes: self.config.max_sqlite_bytes,
            },
            predicate,
        );
        let mut agent_diag = AgentDiagnostics {
            agent,
            files_scanned: 0,
            files_cached: 0,
            skipped: discovery.skipped,
            agent_reported_value_micros: 0,
        };

        for file in discovery.files {
            let (cache_key, size, mtime_ns) = file_identity(agent, &file.path, &file.metadata);
            if let Some(key) = cache_key {
                if key.dev != 0 && key.ino != 0 && !self.claimed_inodes.insert((key.dev, key.ino)) {
                    self.diagnostics.duplicates_dropped =
                        self.diagnostics.duplicates_dropped.saturating_add(1);
                    continue;
                }
            }
            let cacheable = cache_key.filter(|_| !is_sqlite_path(&file.path));
            if let Some(cached) =
                cacheable.and_then(|key| self.cache.lookup_entry(key, size, mtime_ns))
            {
                agent_diag.files_cached = agent_diag.files_cached.saturating_add(1);
                agent_diag.skipped.merge(&cached.skipped);
                self.records.extend_from_slice(&cached.records);
                continue;
            }
            let parsed = self.finish(parser(&file, self.config));
            if parsed.skipped.whole_files() == 0 {
                agent_diag.files_scanned = agent_diag.files_scanned.saturating_add(1);
                if let Some(key) = cacheable {
                    self.cache.store_entry(
                        key,
                        size,
                        mtime_ns,
                        parsed.records.clone(),
                        parsed.skipped,
                    );
                }
            }
            agent_diag.skipped.merge(&parsed.skipped);
            self.records.extend(parsed.records);
        }

        let totals = &mut self.diagnostics;
        totals.files_scanned = totals
            .files_scanned
            .saturating_add(agent_diag.files_scanned);
        totals.files_cached = totals.files_cached.saturating_add(agent_diag.files_cached);
        totals.files_skipped = totals
            .files_skipped
            .saturating_add(agent_diag.skipped.whole_files());
        totals.skipped.merge(&agent_diag.skipped);
        totals.agents.push(agent_diag);
    }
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
