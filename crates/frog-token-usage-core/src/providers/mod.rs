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
    AgentDiagnostics, AgentId, ScanConfig, ScanDiagnostics, ScanError, UsageRecord,
};
use crate::util::{is_sqlite_path, DiscoveredFile, WalkLimits};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub struct RawCollection {
    pub records: Vec<UsageRecord>,
    pub diagnostics: ScanDiagnostics,
}

pub fn collect_all(config: &ScanConfig, cache: &mut ScanCache) -> Result<RawCollection, ScanError> {
    let mut collector = Collector {
        config,
        cache,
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
        codex::parse_file(&f.path, &f.metadata, cfg)
    });

    collector.collect(
        AgentId::Agy,
        &config.agy_roots,
        |p| has_ext(p, "db") || has_ext(p, "json"),
        |f, _cfg| agy::parse_file(&f.path, &f.metadata),
    );
    collector.collect(
        AgentId::Pi,
        &config.pi_roots,
        |p| has_ext(p, "jsonl"),
        |f, cfg| pi_family::parse_file(AgentId::Pi, &f.path, &f.metadata, cfg),
    );
    collector.collect(
        AgentId::Omp,
        &config.omp_roots,
        |p| has_ext(p, "jsonl"),
        |f, cfg| pi_family::parse_file(AgentId::Omp, &f.path, &f.metadata, cfg),
    );
    collector.collect(
        AgentId::OpenCode,
        &config.opencode_roots,
        opencode_family::is_opencode_candidate,
        |f, _cfg| opencode_family::parse_opencode_file(&f.path, &f.metadata),
    );
    collector.collect(
        AgentId::Hermes,
        &config.hermes_roots,
        hermes::is_hermes_db,
        |f, _cfg| hermes::parse_db(&f.path, &f.metadata),
    );
    collector.collect(
        AgentId::Dsh,
        &config.dsh_roots,
        dsh::is_dsh_session_file,
        |f, cfg| dsh::parse_file(&f.path, &f.metadata, cfg),
    );
    collector.collect(
        AgentId::Kilo,
        &config.kilo_roots,
        opencode_family::is_kilo_candidate,
        |f, _cfg| opencode_family::parse_kilo_file(&f.path, &f.metadata),
    );
    collector.collect(
        AgentId::OpenClaw,
        &config.openclaw_roots,
        openclaw::is_openclaw_candidate,
        |f, cfg| openclaw::parse_file(&f.path, &f.metadata, cfg),
    );

    Ok(RawCollection {
        records: collector.records,
        diagnostics: collector.diagnostics,
    })
}

struct Collector<'a> {
    config: &'a ScanConfig,
    cache: &'a mut ScanCache,
    claimed_inodes: HashSet<(u64, u64)>,
    diagnostics: ScanDiagnostics,
    records: Vec<UsageRecord>,
}

impl Collector<'_> {
    fn collect<P, F>(&mut self, agent: AgentId, roots: &[PathBuf], predicate: P, parser: F)
    where
        P: Fn(&Path) -> bool,
        F: Fn(&DiscoveredFile, &ScanConfig) -> Vec<UsageRecord>,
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
            if let Some(cached) = cacheable.and_then(|key| self.cache.lookup(key, size, mtime_ns)) {
                agent_diag.files_cached = agent_diag.files_cached.saturating_add(1);
                self.records.extend_from_slice(cached);
                continue;
            }
            let parsed = parser(&file, self.config);
            agent_diag.files_scanned = agent_diag.files_scanned.saturating_add(1);
            if let Some(key) = cacheable {
                self.cache.store(key, size, mtime_ns, parsed.clone());
            }
            self.records.extend(parsed);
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
