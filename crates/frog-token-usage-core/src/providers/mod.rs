pub mod agy;
pub mod claude;
pub mod codex;
pub mod dsh;
pub mod hermes;
pub mod openclaw;
pub mod opencode_family;
pub mod pi_family;

use crate::cursor::{file_identity, ScanCache};
use crate::model::{AgentId, ScanConfig, ScanDiagnostics, ScanError, UsageRecord};
use crate::util::DiscoveredFile;
use std::collections::HashSet;
use std::path::Path;

pub struct RawCollection {
    pub records: Vec<UsageRecord>,
    pub diagnostics: ScanDiagnostics,
}

pub fn collect_all(config: &ScanConfig, cache: &mut ScanCache) -> Result<RawCollection, ScanError> {
    let mut records = Vec::new();
    let mut diagnostics = ScanDiagnostics::default();
    let mut claimed_inodes: HashSet<(u64, u64)> = HashSet::new();

    if config.allows(AgentId::Claude) {
        collect_files_cached(
            AgentId::Claude,
            &config.claude_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            |p| has_ext(p, "jsonl"),
            |f, cfg| claude::parse_file(&f.path, cfg),
        );
    }

    if config.allows(AgentId::Codex) {
        let mut extra_codex_roots = config.codex_roots.clone();
        for oc_root in &config.openclaw_roots {
            if let Ok(entries) = std::fs::read_dir(oc_root) {
                for entry in entries.flatten() {
                    let codex_home = entry.path().join("agent/codex-home/sessions");
                    if codex_home.is_dir() {
                        extra_codex_roots.push(codex_home);
                    }
                }
            }
        }
        collect_files_cached(
            AgentId::Codex,
            &extra_codex_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            is_jsonl_or_zst,
            |f, cfg| codex::parse_file(&f.path, &f.metadata, cfg),
        );
    }

    if config.allows(AgentId::Agy) {
        collect_files_cached(
            AgentId::Agy,
            &config.agy_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            |p| has_ext(p, "db") || has_ext(p, "json"),
            |f, _cfg| agy::parse_file(&f.path, &f.metadata),
        );
    }

    if config.allows(AgentId::Pi) {
        collect_files_cached(
            AgentId::Pi,
            &config.pi_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            |p| has_ext(p, "jsonl"),
            |f, cfg| pi_family::parse_file(AgentId::Pi, &f.path, &f.metadata, cfg),
        );
    }

    if config.allows(AgentId::Omp) {
        collect_files_cached(
            AgentId::Omp,
            &config.omp_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            |p| has_ext(p, "jsonl"),
            |f, cfg| pi_family::parse_file(AgentId::Omp, &f.path, &f.metadata, cfg),
        );
    }

    if config.allows(AgentId::OpenCode) {
        collect_files_cached(
            AgentId::OpenCode,
            &config.opencode_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            opencode_family::is_opencode_candidate,
            |f, _cfg| opencode_family::parse_opencode_file(&f.path, &f.metadata),
        );
    }

    if config.allows(AgentId::Hermes) {
        collect_files_cached(
            AgentId::Hermes,
            &config.hermes_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            hermes::is_hermes_db,
            |f, _cfg| hermes::parse_db(&f.path, &f.metadata),
        );
    }

    if config.allows(AgentId::Dsh) {
        collect_files_cached(
            AgentId::Dsh,
            &config.dsh_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            dsh::is_dsh_session_file,
            |f, cfg| dsh::parse_file(&f.path, &f.metadata, cfg),
        );
    }

    if config.allows(AgentId::Kilo) {
        collect_files_cached(
            AgentId::Kilo,
            &config.kilo_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            opencode_family::is_kilo_candidate,
            |f, _cfg| opencode_family::parse_kilo_file(&f.path, &f.metadata),
        );
    }

    if config.allows(AgentId::OpenClaw) {
        collect_files_cached(
            AgentId::OpenClaw,
            &config.openclaw_roots,
            config,
            cache,
            &mut claimed_inodes,
            &mut diagnostics,
            &mut records,
            openclaw::is_openclaw_candidate,
            |f, cfg| openclaw::parse_file(&f.path, &f.metadata, cfg),
        );
    }

    Ok(RawCollection {
        records,
        diagnostics,
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_files_cached<P, F>(
    agent: AgentId,
    roots: &[std::path::PathBuf],
    config: &ScanConfig,
    cache: &mut ScanCache,
    claimed_inodes: &mut HashSet<(u64, u64)>,
    diagnostics: &mut ScanDiagnostics,
    out: &mut Vec<UsageRecord>,
    predicate: P,
    parser: F,
) where
    P: Fn(&Path) -> bool,
    F: Fn(&DiscoveredFile, &ScanConfig) -> Vec<UsageRecord>,
{
    if roots.is_empty() {
        return;
    }
    let (files, skipped) = crate::util::walk_regular_files(
        roots,
        config.max_files_per_agent,
        config.max_file_bytes,
        predicate,
    );
    diagnostics.files_skipped = diagnostics.files_skipped.saturating_add(skipped);

    for file in files {
        let (cache_key, size, mtime_ns) = file_identity(agent, &file.path, &file.metadata);
        if let Some(key) = cache_key {
            if key.dev != 0 && key.ino != 0 && !claimed_inodes.insert((key.dev, key.ino)) {
                diagnostics.duplicates_dropped = diagnostics.duplicates_dropped.saturating_add(1);
                continue;
            }
            let sqlite_wal_may_change = has_ext(&file.path, "db") || has_ext(&file.path, "sqlite");
            if !sqlite_wal_may_change {
                if let Some(cached) = cache.lookup(key, size, mtime_ns) {
                    diagnostics.files_cached = diagnostics.files_cached.saturating_add(1);
                    out.extend_from_slice(cached);
                    continue;
                }
            }
            let parsed = parser(&file, config);
            diagnostics.files_scanned = diagnostics.files_scanned.saturating_add(1);
            if !sqlite_wal_may_change {
                cache.store(key, size, mtime_ns, parsed.clone());
            }
            out.extend(parsed);
        } else {
            let parsed = parser(&file, config);
            diagnostics.files_scanned = diagnostics.files_scanned.saturating_add(1);
            out.extend(parsed);
        }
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
