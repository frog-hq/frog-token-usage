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
//!   on disk) and read only new or changed files. [`scan_budgeted`] also
//!   returns the [`ScanProgress`].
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
//!    a router's `auto` keeps its prefix (`openrouter/auto`); anything that
//!    is not a model id is `unknown`.
//!
//! A release that changes either raises `SCHEMA_VERSION`. Rows written under
//! different versions must not be merged or summed: the same usage can sit
//! under different keys. When the version a consumer stored differs from
//! [`SCHEMA_VERSION`], it discards its stored rows and scans the stores again.
//! Usage whose files an agent has deleted cannot be rebuilt; a consumer that
//! keeps such rows keeps them apart, labelled with their version.
//!
//! `SCHEMA_VERSION` does not cover values. A parser fix or a new price
//! snapshot changes token counts or `api_value_micros` without raising it.
//! New counters in [`ScanDiagnostics`], new [`SkipReason`]s and new agents
//! are additions and do not raise it either.
//!
//! # Values: `COUNTING_REVISION` and the price snapshot
//!
//! [`COUNTING_REVISION`] is raised by every release that can make different
//! rows of the same stored files: a parser, the deduplication or the fold
//! changed, and the changelog names the fix. A consumer that keeps rows, for
//! example to keep usage whose files an agent has deleted, and merges later
//! scans into them never receives a fix that lowers a count. When the
//! revision differs from the one its rows were made with, it discards them
//! and scans again, as for another `SCHEMA_VERSION`, or replaces only what
//! the scan holds completely (below). The revision is the version of the
//! scan cache as well, so it can rise without a row changing.
//!
//! # Recounting stored rows
//!
//! A consumer that keeps rows because an agent deletes its files loses the
//! usage of those files when it discards every row. After a complete scan,
//! [`AgentDiagnostics::recountable_from_hour`] is the first hour from which
//! the scan holds that agent's usage completely. The agent's stored rows of
//! that hour and later can be replaced by the rows of the scan. Its stored
//! rows of earlier hours cannot be rebuilt completely and stay; an agent
//! without the hour keeps every stored row.
//!
//! The hour is not the agent's earliest row. A resumed or forked session
//! copies older events into a newer file, so a scan has rows for hours whose
//! other files are gone. Those rows are a part of what the stored rows of
//! the same hours count, under the same key only if the key rule did not
//! change.
//!
//! A new price snapshot changes `api_value_micros` and nothing else, and does
//! not raise the revision: [`PRICING_SNAPSHOT_DATE`] names the prices. A
//! consumer that wants every stored value at the current prices rebuilds
//! when that date changes too.
//!
//! Version 3 is the shape and the key rule of release 0.6.0: those of 0.5.0,
//! except that a router's `auto` keeps its prefix. Version 2 was used from
//! 0.2.0 to 0.5.0 while the key rule changed three times under it: 0.3.0 made
//! `model` the model's own id instead of a family name, 0.4.0 kept `.` and
//! `-` as written instead of re-spelling them like the price table, and 0.5.0
//! kept the date of dated ids that are priced apart. A row labelled 2 can
//! follow any of those rules.
//!
//! # Everything else
//!
//! The public items are the ones re-exported here. Parsers, file reading and
//! the cache encoding are private and change in any release.

#![deny(missing_docs)]

mod cursor;
mod model;
mod model_id;
mod pricing;
#[path = "pricing_table.generated.rs"]
mod pricing_table;
mod providers;
mod store;
mod util;

pub use cursor::ScanCache;
pub use model::{
    AgentDiagnostics, AgentSplit, DailyPoint, HourlyRollup, LedgerProjection, LedgerSummary,
    ModelSplit, ProjectionOptions, ScanConfig, ScanDiagnostics, ScanError, ScanOutput, SkipCounts,
    SkipReason, TokenCounts, COUNTING_REVISION, MAX_FUTURE_EVENT_SKEW_MS, MAX_PLAUSIBLE_TOKENS,
    SCHEMA_VERSION,
};
pub use pricing::{price_tokens, ModelRate, PricingCatalog, LITELLM_COMMIT, PRICING_SNAPSHOT_DATE};
pub use providers::AgentId;
pub use store::{
    BudgetedScan, NoStore, ScanBudget, ScanProgress, ScanStore, ScanStoreOpenError, SqliteScanStore,
};
pub use util::format_day_index;

use model::UsageRecord;
use pricing::PricingResolution;
use store::PARTIAL_SEAL_MARGIN_HOURS;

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
    scan_budgeted(config, &mut NoStore, ScanBudget::UNLIMITED).map(|scan| scan.output)
}

/// [`scan`] with a cache: a file whose identity, size and modification time
/// are unchanged is served from `cache` instead of being read again.
/// After a complete scan of every agent, entries of files that no longer
/// exist are dropped from `cache`.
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
    let collected = providers::collect(config, store, budget);
    let after_unread_files = collected
        .newest_pending_mtime_ms
        .map(|newest| newest.div_euclid(3_600_000) + 1 + PARTIAL_SEAL_MARGIN_HOURS);
    let Folded {
        mut output,
        last_hour_awaiting_its_parent,
    } = fold_records(collected.records, collected.diagnostics, &pricing, now_ms);
    let sealed_from_hour = after_unread_files.map(|hour| {
        last_hour_awaiting_its_parent.map_or(hour, |awaiting| hour.max(awaiting.saturating_add(1)))
    });
    let progress = ScanProgress {
        complete: sealed_from_hour.is_none(),
        files_total: collected.files_total,
        files_done: collected.files_done,
        sealed_from_hour,
    };
    if let Some(from_hour) = sealed_from_hour {
        output.hourly.retain(|row| row.hour_utc >= from_hour);
        output.genesis_fingerprint = None;
    } else {
        for (agent, history_read) in collected.history_read {
            let earliest_counted_hour = output
                .hourly
                .iter()
                .find(|row| row.agent == agent)
                .map(|row| row.hour_utc);
            output.diagnostics.agent_mut(agent).recountable_from_hour =
                history_read.recountable_from_hour(earliest_counted_hour);
        }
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

struct Folded {
    output: ScanOutput,
    /// The latest hour holding a counted record whose file was forked from a
    /// session no record of which was read.
    last_hour_awaiting_its_parent: Option<i64>,
}

impl UsageRecord {
    fn is_the_original_rather_than(&self, kept: &Self) -> bool {
        let is_unknown = |rec: &Self| rec.model == model_id::UNKNOWN_MODEL;
        self.restamped_copies.is_some()
            && kept.restamped_copies.is_some()
            && (self.timestamp_ms, is_unknown(self)) < (kept.timestamp_ms, is_unknown(kept))
    }

    fn is_an_event_of_its_own_beside(&self, kept: &Self) -> bool {
        self.timestamp_ms != kept.timestamp_ms
            && self
                .restamped_copies
                .as_ref()
                .is_some_and(|copies| copies.only_at_its_own_time)
    }
}

fn last_hour_awaiting_its_parent(records: &[UsageRecord], counted: &[&UsageRecord]) -> Option<i64> {
    fn forked_from(rec: &UsageRecord) -> Option<(AgentId, &str)> {
        let parent = rec.restamped_copies.as_ref()?.forked_from.as_deref()?;
        Some((rec.agent, parent))
    }
    let mut unread: HashSet<(AgentId, &str)> =
        counted.iter().filter_map(|rec| forked_from(rec)).collect();
    for rec in records {
        if unread.is_empty() {
            return None;
        }
        unread.remove(&(rec.agent, rec.session_id.as_str()));
    }
    counted
        .iter()
        .filter(|rec| forked_from(rec).is_some_and(|parent| unread.contains(&parent)))
        .map(|rec| rec.timestamp_ms.div_euclid(3_600_000))
        .max()
}

fn fold_records(
    records: Vec<UsageRecord>,
    mut diagnostics: ScanDiagnostics,
    pricing: &PricingCatalog,
    now_ms: i64,
) -> Folded {
    let latest_credible_ms = now_ms.saturating_add(MAX_FUTURE_EVENT_SKEW_MS);
    let mut codex_turns: HashSet<(&str, &str)> = HashSet::new();
    for rec in &records {
        if rec.agent == AgentId::Codex {
            if let Some((thread, turn)) = &rec.codex_mirror_turn {
                codex_turns.insert((thread, turn));
            }
        }
    }

    let mut eligible: Vec<usize> = Vec::with_capacity(records.len());
    let mut kept_by_key: HashMap<&str, usize> = HashMap::with_capacity(records.len());

    for (index, rec) in records.iter().enumerate() {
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
        eligible.push(index);
        kept_by_key
            .entry(&rec.dedup_key)
            .and_modify(|kept| {
                if rec.is_the_original_rather_than(&records[*kept]) {
                    *kept = index;
                }
            })
            .or_insert(index);
    }

    let mut accepted: Vec<&UsageRecord> = Vec::with_capacity(eligible.len());
    let mut counted_beside_the_kept: HashSet<(&str, i64)> = HashSet::new();
    for index in eligible {
        let rec = &records[index];
        let key: &str = &rec.dedup_key;
        let kept = kept_by_key.get(key).copied().unwrap_or(index);
        let is_counted = index == kept
            || (rec.is_an_event_of_its_own_beside(&records[kept])
                && counted_beside_the_kept.insert((key, rec.timestamp_ms)));
        if is_counted {
            accepted.push(rec);
        } else {
            diagnostics.duplicates_dropped = diagnostics.duplicates_dropped.saturating_add(1);
        }
    }

    diagnostics.events_counted = accepted.len() as u64;

    let genesis_fingerprint = compute_genesis_fingerprint(&accepted);
    let last_hour_awaiting_its_parent = last_hour_awaiting_its_parent(&records, &accepted);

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

    Folded {
        output: ScanOutput {
            schema_version: SCHEMA_VERSION,
            pricing_snapshot_date: PRICING_SNAPSHOT_DATE.to_string(),
            hourly,
            genesis_fingerprint,
            diagnostics,
        },
        last_hour_awaiting_its_parent,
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
    use model::RestampedCopies;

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
            restamped_copies: None,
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
                base,
            )
            .output;
            assert_eq!(folded.genesis_fingerprint, expected);
            assert_eq!(folded.diagnostics.events_counted, records.len() as u64);
        }
        assert_eq!(compute_genesis_fingerprint(&[]), None);
    }

    const HOUR_MS: i64 = 3_600_000;
    const NOON_MS: i64 = 1_796_126_400_000;

    fn copy(key: &str, session: &str, model: &str, timestamp_ms: i64) -> UsageRecord {
        UsageRecord {
            agent: AgentId::Codex,
            session_id: session.to_string(),
            dedup_key: key.to_string(),
            model: model.to_string(),
            restamped_copies: Some(RestampedCopies::default()),
            ..record(0, timestamp_ms)
        }
    }

    fn first_response(key: &str, session: &str, timestamp_ms: i64) -> UsageRecord {
        UsageRecord {
            restamped_copies: Some(RestampedCopies {
                only_at_its_own_time: true,
                forked_from: None,
            }),
            ..copy(key, session, "zzfrog-model", timestamp_ms)
        }
    }

    fn forked_from(parent: &str, rec: UsageRecord) -> UsageRecord {
        UsageRecord {
            restamped_copies: Some(RestampedCopies {
                only_at_its_own_time: false,
                forked_from: Some(parent.to_string()),
            }),
            ..rec
        }
    }

    fn fold(records: &[UsageRecord]) -> Folded {
        fold_records(
            records.to_vec(),
            ScanDiagnostics::default(),
            &PricingCatalog::builtin(),
            NOON_MS + 48 * HOUR_MS,
        )
    }

    fn rows(folded: &Folded) -> Vec<(i64, &str, u32)> {
        folded
            .output
            .hourly
            .iter()
            .map(|row| {
                (
                    (row.hour_utc * HOUR_MS - NOON_MS) / HOUR_MS,
                    row.model.as_str(),
                    row.turn_count,
                )
            })
            .collect()
    }

    #[test]
    fn of_records_with_one_key_the_first_in_scan_order_is_kept_unless_copies_are_restamped() {
        let plain = |timestamp_ms: i64| UsageRecord {
            dedup_key: "k".to_string(),
            ..record(0, timestamp_ms)
        };
        let folded = fold(&[plain(NOON_MS + 5 * HOUR_MS), plain(NOON_MS)]);
        assert_eq!(rows(&folded), [(5, "zzfrog-model", 1)]);
        assert_eq!(folded.output.diagnostics.duplicates_dropped, 1);

        let later = copy("k", "fork", "unknown", NOON_MS + 5 * HOUR_MS);
        let original = copy("k", "parent", "zzfrog-model", NOON_MS);
        for records in [
            [later.clone(), original.clone()],
            [original.clone(), later.clone()],
        ] {
            let folded = fold(&records);
            assert_eq!(
                rows(&folded),
                [(0, "zzfrog-model", 1)],
                "the earliest record is the original, wherever its file is read"
            );
            assert_eq!(folded.output.diagnostics.duplicates_dropped, 1);
        }

        let unnamed = copy("k", "one", "unknown", NOON_MS);
        let named = copy("k", "two", "zzfrog-model", NOON_MS);
        let other = copy("k", "three", "zzfrog-other", NOON_MS);
        assert_eq!(
            rows(&fold(&[unnamed.clone(), named.clone(), other.clone()])),
            [(0, "zzfrog-model", 1)],
            "at the same millisecond a known model wins, then scan order"
        );
        assert_eq!(
            rows(&fold(&[other, unnamed, named])),
            [(0, "zzfrog-other", 1)]
        );
    }

    #[test]
    fn record_that_is_a_copy_only_at_its_own_time_counts_beside_the_kept_one() {
        let earlier = first_response("k", "one", NOON_MS);
        let unrelated = first_response("k", "two", NOON_MS + 3 * HOUR_MS);
        let twin_of_the_unrelated = first_response("k", "three", NOON_MS + 3 * HOUR_MS);
        let twin_of_the_earlier = first_response("k", "four", NOON_MS);
        let copy_in_a_fork = copy("k", "five", "unknown", NOON_MS + 7 * HOUR_MS);

        let folded = fold(&[
            copy_in_a_fork.clone(),
            unrelated.clone(),
            twin_of_the_earlier,
            twin_of_the_unrelated,
            earlier.clone(),
        ]);
        assert_eq!(
            rows(&folded),
            [(0, "zzfrog-model", 1), (3, "zzfrog-model", 1)],
            "another millisecond is another event; the same millisecond and a later copy are not"
        );
        assert_eq!(folded.output.diagnostics.duplicates_dropped, 3);
        assert_eq!(folded.output.diagnostics.events_counted, 2);

        let folded = fold(&[unrelated, copy_in_a_fork]);
        assert_eq!(
            rows(&folded),
            [(3, "zzfrog-model", 1)],
            "a record that is not marked is a copy at any time"
        );
    }

    #[test]
    fn hour_of_a_record_from_a_fork_awaits_a_record_of_the_session_it_was_forked_from() {
        let in_parent = copy("k1", "parent", "zzfrog-model", NOON_MS);
        let copied = forked_from(
            "parent",
            copy("k1", "fork", "unknown", NOON_MS + 5 * HOUR_MS),
        );
        let own = forked_from(
            "parent",
            copy("k2", "fork", "zzfrog-model", NOON_MS + 6 * HOUR_MS),
        );
        let noon_hour = NOON_MS / HOUR_MS;

        let fork_alone = fold(&[copied.clone(), own.clone()]);
        assert_eq!(
            fork_alone.last_hour_awaiting_its_parent,
            Some(noon_hour + 6)
        );
        assert_eq!(
            rows(&fork_alone),
            [(5, "unknown", 1), (6, "zzfrog-model", 1)],
            "without its parent a fork is all there is: its copies count where it dates them"
        );

        let with_parent = fold(&[copied.clone(), own.clone(), in_parent]);
        assert_eq!(with_parent.last_hour_awaiting_its_parent, None);
        assert_eq!(
            rows(&with_parent),
            [(0, "zzfrog-model", 1), (6, "zzfrog-model", 1)]
        );

        let other_agent_has_the_session = UsageRecord {
            agent: AgentId::Claude,
            session_id: "parent".to_string(),
            ..record(1, NOON_MS)
        };
        assert_eq!(
            fold(&[copied, own, other_agent_has_the_session]).last_hour_awaiting_its_parent,
            Some(noon_hour + 6)
        );
        assert_eq!(
            fold(&[record(2, NOON_MS)]).last_hour_awaiting_its_parent,
            None
        );
    }
}
