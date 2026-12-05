//! Reads the session files that AI coding agents keep on this machine and
//! folds them into one row per UTC hour, agent and model: five token counts
//! that do not overlap, and their value at public API list prices.
//!
//! Nothing is sent anywhere, and the agents' files are opened read-only.
//!
//! ```no_run
//! use frog_token_usage_core::{scan, ScanConfig};
//!
//! let output = scan(&ScanConfig::from_environment())?;
//! for row in &output.hourly {
//!     println!("{} {} {}", row.hour_utc, row.agent.slug(), row.tokens.total());
//! }
//! # Ok::<(), frog_token_usage_core::ScanError>(())
//! ```
//!
//! # Entry points
//!
//! - [`scan`] reads every file on every call and keeps nothing.
//! - [`scan_with_cache`] and [`scan_budgeted`] remember what was parsed from
//!   each file in a [`ScanStore`] ([`ScanCache`] in memory, [`SqliteScanStore`]
//!   on disk) and read only new or changed files.
//! - [`LedgerProjection::from_rollups`] sums hourly rows into days, agents and
//!   models for a time zone and a window.
//!
//! # The contract: rows and `SCHEMA_VERSION`
//!
//! A consumer stores [`HourlyRollup`] rows. [`SCHEMA_VERSION`] names two
//! things about them:
//!
//! 1. **The shape of a row**: the serialized fields of [`HourlyRollup`] and
//!    [`TokenCounts`] and what each of them counts.
//! 2. **The rule that makes its key** `(hour_utc, agent, model)`. `hour_utc`
//!    is the event's own time in whole hours since the Unix epoch. `agent` is
//!    [`AgentId::slug`]. `model` is the agent's model field, lower-cased,
//!    without its provider prefix (everything up to the last `/`), without an
//!    `@version` pin, without the suffixes `thinking`, `low`, `medium`, `high`
//!    and `xhigh`, and without a trailing date unless the price table prices
//!    the dated id apart from the undated one; `.` and `-` stay as written;
//!    anything that is not a model id is `unknown`.
//!
//! A release that changes either raises `SCHEMA_VERSION`. Rows written under
//! different versions must not be merged or summed: the same usage can sit
//! under different keys. When the version a consumer stored differs from
//! [`SCHEMA_VERSION`], it discards its stored rows and scans the stores again.
//! Usage whose files an agent has deleted cannot be rebuilt; a consumer that
//! keeps such rows keeps them apart, labelled with their version.
//!
//! `SCHEMA_VERSION` does not cover values. A parser fix or a new price
//! snapshot changes token counts or `api_value_micros` without raising it;
//! [`PRICING_SNAPSHOT_DATE`] names the prices and the changelog names the
//! fixes. New counters in [`ScanDiagnostics`], new [`SkipReason`]s and new
//! agents are additions and do not raise it either.
//!
//! Version 3 is the shape and the key rule of release 0.5.0. Version 2 was
//! used from 0.2.0 to 0.5.0 while the key rule changed three times under it:
//! 0.3.0 made `model` the model's own id instead of a family name, 0.4.0 kept
//! `.` and `-` as written instead of re-spelling them like the price table,
//! and 0.5.0 kept the date of dated ids that are priced apart. A row labelled
//! 2 can follow any of those rules.
//!
//! Most other public items (`providers`, `util`, `cursor`, `model_id`, and
//! [`fold_records`]) are public because the tests and the price generator use
//! them. They can change in any release.
//!
//! # Where things are
//!
//! - [`providers`]: one parser per agent, registered in one list.
//! - [`model`]: the records parsers emit, the rollup rows, the diagnostics
//!   and [`ScanConfig`].
//! - [`pricing`] and [`model_id`]: the generated rate table and the
//!   normalization of model ids.
//! - [`store`] and [`cursor`]: the scan cache.
//! - [`util`]: file discovery, bounded line reading, read-only SQLite
//!   snapshots and timestamp parsing.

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
    AgentDiagnostics, AgentSplit, DailyPoint, HourlyRollup, LedgerProjection, LedgerSummary,
    ModelSplit, ProjectionOptions, ScanConfig, ScanDiagnostics, ScanError, ScanOutput, SkipCounts,
    SkipReason, TokenCounts, UsageRecord, MAX_FUTURE_EVENT_SKEW_MS, MAX_PLAUSIBLE_TOKENS,
    SCHEMA_VERSION,
};
pub use pricing::{
    price_event, price_tokens, PricingCatalog, PricingResolution, LITELLM_COMMIT,
    PRICING_SNAPSHOT_DATE,
};
pub use providers::AgentId;
pub use store::{
    BudgetedScan, ScanBudget, ScanProgress, ScanStore, ScanStoreOpenError, SqliteScanStore,
    PARTIAL_SEAL_MARGIN_HOURS,
};

use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct ReadmeExamples;

/// Reads every agent store named in `config` and returns the hourly rows.
///
/// Every file is read on every call. Nothing is written, except that a SQLite
/// database with a non-empty write-ahead log is copied into a private
/// directory under the system temporary directory, read there and removed.
pub fn scan(config: &ScanConfig) -> Result<ScanOutput, ScanError> {
    scan_budgeted(config, &mut store::NoStore, ScanBudget::UNLIMITED).map(|scan| scan.output)
}

/// [`scan`] with a cache: a file whose identity, size and modification time
/// are unchanged is served from `cache` instead of being read again.
///
/// The result equals what [`scan`] returns, apart from the split between
/// `files_scanned` and `files_cached` in the diagnostics.
pub fn scan_with_cache(
    config: &ScanConfig,
    cache: &mut ScanCache,
) -> Result<ScanOutput, ScanError> {
    scan_budgeted(config, cache, ScanBudget::UNLIMITED).map(|scan| scan.output)
}

/// [`scan_with_cache`] over any [`ScanStore`], stopping at a deadline.
///
/// No new file is started after `budget.parse_deadline`; a file that was
/// started is finished, and at least one more cacheable file is read per call,
/// so repeated calls always make progress. Files are read newest first.
///
/// While [`ScanProgress::complete`] is `false`, `output.hourly` holds only
/// rows from [`ScanProgress::sealed_from_hour`] onward and
/// `output.genesis_fingerprint` is `None`. Call again to continue.
pub fn scan_budgeted(
    config: &ScanConfig,
    store: &mut dyn ScanStore,
    budget: ScanBudget,
) -> Result<BudgetedScan, ScanError> {
    let pricing = PricingCatalog::builtin();
    let now_ms = config.now_unix_ms.unwrap_or_else(util::unix_now_ms);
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
    let mut output = fold_records_at(collected.records, collected.diagnostics, &pricing, now_ms);
    if let Some(from_hour) = sealed_from_hour {
        output.hourly.retain(|row| row.hour_utc >= from_hour);
        output.genesis_fingerprint = None;
    }
    let covers_every_agent = config.enabled_agents.is_none();
    store.finish(progress.complete && covers_every_agent, &collected.live);
    Ok(BudgetedScan { output, progress })
}

#[derive(Default)]
struct FoldedModels<'a> {
    slot_by_raw: HashMap<&'a str, usize>,
    slot_by_canonical: HashMap<String, usize>,
    facts: Vec<ModelFacts>,
}

struct ModelFacts {
    canonical: String,
    rate: Option<pricing::ModelRate>,
    is_free: bool,
}

impl<'a> FoldedModels<'a> {
    fn slot(&mut self, pricing: &PricingCatalog, raw: &'a str) -> usize {
        if let Some(&slot) = self.slot_by_raw.get(raw) {
            return slot;
        }
        let canonical = pricing.canonical_model(raw);
        let slot = match self.slot_by_canonical.get(&canonical) {
            Some(&slot) => slot,
            None => {
                let slot = self.facts.len();
                self.facts.push(ModelFacts {
                    rate: pricing.rate(&canonical),
                    is_free: model_id::is_free_or_local(&canonical),
                    canonical: canonical.clone(),
                });
                self.slot_by_canonical.insert(canonical, slot);
                slot
            }
        };
        self.slot_by_raw.insert(raw, slot);
        slot
    }
}

/// Deduplicates parsed records, prices them and sums them into hourly rows.
///
/// This is the second half of a scan. It is public for tests; use [`scan`].
pub fn fold_records(
    records: Vec<UsageRecord>,
    diagnostics: ScanDiagnostics,
    pricing: &PricingCatalog,
) -> ScanOutput {
    fold_records_at(records, diagnostics, pricing, util::unix_now_ms())
}

fn fold_records_at(
    records: Vec<UsageRecord>,
    mut diagnostics: ScanDiagnostics,
    pricing: &PricingCatalog,
    now_ms: i64,
) -> ScanOutput {
    let latest_credible_ms = now_ms.saturating_add(MAX_FUTURE_EVENT_SKEW_MS);
    let mut codex_turns: HashSet<(&str, &str)> = HashSet::new();
    for rec in &records {
        if rec.agent == AgentId::Codex {
            if let Some((thread, turn)) = &rec.codex_mirror_turn {
                codex_turns.insert((thread, turn));
            }
        }
    }

    let mut seen_dedup: HashSet<&str> = HashSet::with_capacity(records.len());
    let mut accepted: Vec<&UsageRecord> = Vec::with_capacity(records.len());

    for rec in &records {
        if rec.tokens.total() == 0 {
            continue;
        }
        let out_of_range = if rec.timestamp_ms <= 0 {
            Some(SkipReason::PreEpochTimestamp)
        } else if rec.timestamp_ms > latest_credible_ms {
            Some(SkipReason::FutureTimestamp)
        } else {
            None
        };
        if let Some(reason) = out_of_range {
            diagnostics.skipped.add(reason, 1);
            diagnostics.agent_mut(rec.agent).skipped.add(reason, 1);
            continue;
        }
        if rec.agent == AgentId::OpenClaw {
            if let Some((thread, turn)) = &rec.codex_mirror_turn {
                if codex_turns.contains(&(thread.as_str(), turn.as_str())) {
                    diagnostics.duplicates_dropped =
                        diagnostics.duplicates_dropped.saturating_add(1);
                    continue;
                }
            }
        }
        if !seen_dedup.insert(&rec.dedup_key) {
            diagnostics.duplicates_dropped = diagnostics.duplicates_dropped.saturating_add(1);
            continue;
        }
        accepted.push(rec);
    }

    diagnostics.events_counted = accepted.len() as u64;

    let genesis_fingerprint = compute_genesis_fingerprint(&accepted);

    let mut models = FoldedModels::default();
    let model_slots: Vec<usize> = accepted
        .iter()
        .map(|rec| models.slot(pricing, &rec.model))
        .collect();

    let mut session_timestamps: HashMap<(AgentId, &str), Vec<i64>> = HashMap::new();
    let mut session_primary_model: HashMap<(AgentId, &str, i64), usize> = HashMap::new();
    for (rec, &model) in accepted.iter().zip(&model_slots) {
        let session: &str = &rec.session_id;
        session_timestamps
            .entry((rec.agent, session))
            .or_default()
            .push(rec.timestamp_ms);
        let hour = rec.timestamp_ms.div_euclid(3_600_000);
        session_primary_model
            .entry((rec.agent, session, hour))
            .or_insert(model);
    }

    let mut hour_active_secs: HashMap<(i64, AgentId, usize), u64> = HashMap::new();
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
            if let Some(&model) = session_primary_model.get(&(agent, session_id, hour)) {
                let entry = hour_active_secs.entry((hour, agent, model)).or_insert(0);
                *entry = entry.saturating_add(delta_secs).min(3_600);
            }
        }
    }

    #[derive(Default)]
    struct BucketAcc<'a> {
        tokens: TokenCounts,
        unpriced_tokens: u64,
        api_value_micros: u64,
        turn_count: u32,
        sessions: HashSet<&'a str>,
    }

    let mut buckets: HashMap<(i64, AgentId, usize), BucketAcc> = HashMap::new();
    for (rec, &model) in accepted.iter().zip(&model_slots) {
        let hour_utc = rec.timestamp_ms.div_euclid(3_600_000);
        let facts = &models.facts[model];
        let resolution = pricing::resolve_with(
            facts.is_free,
            facts.rate,
            rec.tokens,
            rec.cache_write_1h,
            rec.reported_cost_micros,
        );
        let acc = buckets.entry((hour_utc, rec.agent, model)).or_default();
        acc.tokens = acc.tokens.saturating_add(rec.tokens);
        match resolution {
            PricingResolution::Priced { micros } => {
                acc.api_value_micros = acc.api_value_micros.saturating_add(micros);
                if facts.rate.is_none() {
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
        acc.sessions.insert(&rec.session_id);
    }

    let mut hourly: Vec<HourlyRollup> = buckets
        .into_iter()
        .map(|((hour_utc, agent, model), acc)| {
            let active = hour_active_secs
                .get(&(hour_utc, agent, model))
                .copied()
                .unwrap_or(0)
                .min(3_600) as u32;
            HourlyRollup {
                hour_utc,
                agent,
                model: models.facts[model].canonical.clone(),
                tokens: acc.tokens,
                unpriced_tokens: acc.unpriced_tokens,
                api_value_micros: acc.api_value_micros,
                turn_count: acc.turn_count,
                session_count: u32::try_from(acc.sessions.len()).unwrap_or(u32::MAX),
                active_seconds: active,
            }
        })
        .collect();
    hourly.sort_by(|a, b| (a.hour_utc, a.agent, &a.model).cmp(&(b.hour_utc, b.agent, &b.model)));

    ScanOutput {
        schema_version: SCHEMA_VERSION,
        pricing_snapshot_date: PRICING_SNAPSHOT_DATE.to_string(),
        hourly,
        genesis_fingerprint,
        diagnostics,
    }
}

const GENESIS_EVENTS: usize = 32;

fn compute_genesis_fingerprint(records: &[&UsageRecord]) -> Option<String> {
    if records.is_empty() {
        return None;
    }
    let newest_candidate_ms = if records.len() > GENESIS_EVENTS {
        let mut timestamps: Vec<i64> = records.iter().map(|r| r.timestamp_ms).collect();
        *timestamps.select_nth_unstable(GENESIS_EVENTS - 1).1
    } else {
        i64::MAX
    };
    let mut stamps: Vec<(i64, String)> = records
        .iter()
        .filter(|r| r.timestamp_ms <= newest_candidate_ms)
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
    for (_, digest) in stamps.into_iter().take(GENESIS_EVENTS) {
        root.update(digest.as_bytes());
        root.update(b";");
    }
    Some(util::hex_encode(&root.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(index: u64, timestamp_ms: i64) -> UsageRecord {
        UsageRecord {
            agent: AgentId::ALL[index as usize % AgentId::ALL.len()],
            session_id: format!("s{}", index % 7),
            dedup_key: format!("k{index}"),
            codex_mirror_turn: None,
            model: "zzfrog-model".to_string(),
            timestamp_ms,
            tokens: TokenCounts {
                input: 1 + index,
                ..TokenCounts::default()
            },
            cache_write_1h: 0,
            reported_cost_micros: None,
        }
    }

    fn fingerprint_hashing_every_event(records: &[UsageRecord]) -> Option<String> {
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
        stamps.sort();
        let mut root = Sha256::new();
        root.update(b"frog-usage-genesis-v1:");
        for (_, digest) in stamps.into_iter().take(32) {
            root.update(digest.as_bytes());
            root.update(b";");
        }
        Some(util::hex_encode(&root.finalize()))
    }

    #[test]
    fn genesis_fingerprint_is_the_digest_of_the_32_earliest_events_however_many_follow() {
        let base = 1_796_000_000_000i64;
        let spread = |count: u64, step: u64| -> Vec<UsageRecord> {
            (0..count)
                .map(|index| record(index, base + ((index * 7_919) % (count * step + 1)) as i64))
                .collect()
        };
        let all_tied: Vec<UsageRecord> = (0..200).map(|index| record(index, base)).collect();
        let tied_at_the_cut: Vec<UsageRecord> = (0..200)
            .map(|index| record(index, base + (index / 25) as i64))
            .collect();
        let cases = [
            spread(1, 1),
            spread(31, 1_000),
            spread(32, 1_000),
            spread(33, 1_000),
            spread(500, 1),
            spread(500, 60_000),
            all_tied,
            tied_at_the_cut,
        ];
        for records in cases {
            let expected = fingerprint_hashing_every_event(&records);
            let borrowed: Vec<&UsageRecord> = records.iter().collect();
            assert_eq!(
                compute_genesis_fingerprint(&borrowed),
                expected,
                "{} events",
                records.len()
            );
            let folded = fold_records(
                records.clone(),
                ScanDiagnostics::default(),
                &PricingCatalog::builtin(),
            );
            assert_eq!(folded.genesis_fingerprint, expected);
            assert_eq!(folded.diagnostics.events_counted, records.len() as u64);
        }
        assert_eq!(compute_genesis_fingerprint(&[]), None);
    }
}
