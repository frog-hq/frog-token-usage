pub mod cursor;
pub mod model;
pub mod model_id;
pub mod pricing;
#[path = "pricing_table.generated.rs"]
mod pricing_table;
pub mod providers;
pub mod store;
pub mod util;

pub use cursor::{CachedFileEntry, FileCacheKey, ScanCache};
pub use model::{
    AgentDiagnostics, AgentId, AgentSplit, DailyPoint, HourlyRollup, LedgerProjection,
    LedgerSummary, ModelSplit, ProjectionOptions, ScanConfig, ScanDiagnostics, ScanError,
    ScanOutput, SkipCounts, SkipReason, TokenCounts, UsageRecord, MAX_PLAUSIBLE_TOKENS,
    SCHEMA_VERSION,
};
pub use pricing::{
    price_tokens, PricingCatalog, PricingResolution, LITELLM_COMMIT, PRICING_SNAPSHOT_DATE,
};
pub use store::{
    BudgetedScan, ScanBudget, ScanProgress, ScanStore, SqliteScanStore, PARTIAL_SEAL_MARGIN_HOURS,
};

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub fn scan(config: &ScanConfig) -> Result<ScanOutput, ScanError> {
    scan_budgeted(config, &mut store::NoStore, ScanBudget::UNLIMITED).map(|scan| scan.output)
}

pub fn scan_with_cache(
    config: &ScanConfig,
    cache: &mut ScanCache,
) -> Result<ScanOutput, ScanError> {
    scan_budgeted(config, cache, ScanBudget::UNLIMITED).map(|scan| scan.output)
}

pub fn scan_budgeted(
    config: &ScanConfig,
    store: &mut dyn ScanStore,
    budget: ScanBudget,
) -> Result<BudgetedScan, ScanError> {
    let pricing = PricingCatalog::builtin();
    let collected = providers::collect_budgeted(config, store, budget)?;
    let sealed_from_hour = collected
        .newest_pending_mtime_ms
        .map(|newest| newest.div_euclid(3_600_000) + 1 + PARTIAL_SEAL_MARGIN_HOURS);
    let progress = ScanProgress {
        complete: sealed_from_hour.is_none(),
        files_total: collected.files_total,
        files_done: collected.files_done,
        sealed_from_hour,
    };
    let mut output = fold_records(collected.records, collected.diagnostics, &pricing);
    if let Some(from_hour) = sealed_from_hour {
        output.hourly.retain(|row| row.hour_utc >= from_hour);
        output.genesis_fingerprint = None;
    }
    let covers_every_agent = config.enabled_agents.is_none();
    store.finish(progress.complete && covers_every_agent, &collected.live);
    Ok(BudgetedScan { output, progress })
}

pub fn fold_records(
    records: Vec<UsageRecord>,
    mut diagnostics: ScanDiagnostics,
    pricing: &PricingCatalog,
) -> ScanOutput {
    let mut codex_turns: HashSet<(String, String)> = HashSet::new();
    for rec in &records {
        if rec.agent == AgentId::Codex {
            if let Some(pair) = &rec.codex_mirror_turn {
                codex_turns.insert(pair.clone());
            }
        }
    }

    let mut seen_dedup: HashSet<String> = HashSet::with_capacity(records.len());
    let mut accepted: Vec<UsageRecord> = Vec::with_capacity(records.len());

    for rec in records {
        if rec.tokens.total() == 0 || rec.timestamp_ms <= 0 {
            continue;
        }
        if rec.agent == AgentId::OpenClaw {
            if let Some(pair) = &rec.codex_mirror_turn {
                if codex_turns.contains(pair) {
                    diagnostics.duplicates_dropped =
                        diagnostics.duplicates_dropped.saturating_add(1);
                    continue;
                }
            }
        }
        if !seen_dedup.insert(rec.dedup_key.clone()) {
            diagnostics.duplicates_dropped = diagnostics.duplicates_dropped.saturating_add(1);
            continue;
        }
        accepted.push(rec);
    }

    diagnostics.events_counted = accepted.len() as u64;

    let genesis_fingerprint = compute_genesis_fingerprint(&accepted);

    let mut session_timestamps: HashMap<(AgentId, String), Vec<i64>> = HashMap::new();
    for rec in &accepted {
        session_timestamps
            .entry((rec.agent, rec.session_id.clone()))
            .or_default()
            .push(rec.timestamp_ms);
    }

    let mut hour_active_secs: HashMap<(i64, AgentId, String), u64> = HashMap::new();
    let mut session_primary_model: HashMap<(AgentId, String, i64), String> = HashMap::new();
    for rec in &accepted {
        let hour = rec.timestamp_ms.div_euclid(3_600_000);
        session_primary_model
            .entry((rec.agent, rec.session_id.clone(), hour))
            .or_insert_with(|| pricing.canonical_model(&rec.model));
    }

    for ((agent, session_id), mut ts_list) in session_timestamps {
        ts_list.sort_unstable();
        let mut prev_ms: Option<i64> = None;
        for ts_ms in ts_list {
            let delta_secs: u64 = match prev_ms {
                Some(p) if ts_ms >= p => {
                    let gap_s = ((ts_ms - p) / 1_000) as u64;
                    if gap_s <= 900 {
                        gap_s.max(5)
                    } else {
                        45
                    }
                }
                _ => 45,
            };
            prev_ms = Some(ts_ms);
            let hour = ts_ms.div_euclid(3_600_000);
            if let Some(model) = session_primary_model.get(&(agent, session_id.clone(), hour)) {
                let entry = hour_active_secs
                    .entry((hour, agent, model.clone()))
                    .or_insert(0);
                *entry = entry.saturating_add(delta_secs).min(3_600);
            }
        }
    }

    #[derive(Default)]
    struct BucketAcc {
        tokens: TokenCounts,
        unpriced_tokens: u64,
        api_value_micros: u64,
        turn_count: u32,
        sessions: BTreeSet<String>,
    }

    let mut buckets: BTreeMap<(i64, AgentId, String), BucketAcc> = BTreeMap::new();
    for rec in accepted {
        let hour_utc = rec.timestamp_ms.div_euclid(3_600_000);
        let canonical = pricing.canonical_model(&rec.model);
        let resolution = pricing.resolve(&canonical, rec.tokens, rec.reported_cost_micros);
        let has_table_rate = pricing.rate(&canonical).is_some();
        let acc = buckets.entry((hour_utc, rec.agent, canonical)).or_default();
        acc.tokens = acc.tokens.saturating_add(rec.tokens);
        match resolution {
            PricingResolution::Priced { micros } => {
                acc.api_value_micros = acc.api_value_micros.saturating_add(micros);
                if !has_table_rate {
                    let reported =
                        &mut diagnostics.agent_mut(rec.agent).agent_reported_value_micros;
                    *reported = reported.saturating_add(micros);
                    diagnostics.agent_reported_value_micros = diagnostics
                        .agent_reported_value_micros
                        .saturating_add(micros);
                }
            }
            PricingResolution::KnownFree => {}
            PricingResolution::Unpriced => {
                acc.unpriced_tokens = acc.unpriced_tokens.saturating_add(rec.tokens.total());
            }
        }
        acc.turn_count = acc.turn_count.saturating_add(1);
        acc.sessions.insert(rec.session_id);
    }

    let hourly = buckets
        .into_iter()
        .map(|((hour_utc, agent, model), acc)| {
            let active = hour_active_secs
                .get(&(hour_utc, agent, model.clone()))
                .copied()
                .unwrap_or(0)
                .min(3_600) as u32;
            HourlyRollup {
                hour_utc,
                agent,
                model,
                tokens: acc.tokens,
                unpriced_tokens: acc.unpriced_tokens,
                api_value_micros: acc.api_value_micros,
                turn_count: acc.turn_count,
                session_count: u32::try_from(acc.sessions.len()).unwrap_or(u32::MAX),
                active_seconds: active,
            }
        })
        .collect();

    ScanOutput {
        schema_version: SCHEMA_VERSION,
        pricing_snapshot_date: PRICING_SNAPSHOT_DATE.to_string(),
        hourly,
        genesis_fingerprint,
        diagnostics,
    }
}

fn compute_genesis_fingerprint(records: &[UsageRecord]) -> Option<String> {
    if records.is_empty() {
        return None;
    }
    let mut stamps: Vec<(i64, String)> = records
        .iter()
        .map(|r| {
            let mut h = Sha256::new();
            h.update(r.agent.slug().as_bytes());
            h.update(b":");
            h.update(r.dedup_key.as_bytes());
            h.update(b":");
            h.update(r.timestamp_ms.to_le_bytes());
            (r.timestamp_ms, util::hex_encode(&h.finalize()))
        })
        .collect();
    stamps.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut root = Sha256::new();
    root.update(b"frog-usage-genesis-v1:");
    for (_, digest) in stamps.into_iter().take(32) {
        root.update(digest.as_bytes());
        root.update(b";");
    }
    Some(util::hex_encode(&root.finalize()))
}
