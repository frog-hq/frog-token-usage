use crate::cursor::PARSER_CACHE_SCHEMA;
use crate::pricing::PRICING_SNAPSHOT_DATE;
use crate::providers::{AgentId, Env};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use thiserror::Error;

/// Version of the rows a scan returns: the serialized shape of
/// [`HourlyRollup`] and [`TokenCounts`], and the rule that makes a row's key
/// `(hour_utc, agent, model)`.
///
/// Rows of different versions must not be merged. A consumer whose stored
/// rows carry another version discards them and scans the stores again. The
/// crate documentation states the key rule and what changed between versions.
pub const SCHEMA_VERSION: u32 = 3;
/// Revision of the counting: raised by every release that can make
/// different rows of the same stored files, because a parser, the
/// deduplication or the fold changed.
///
/// A consumer that stores rows and merges later scans into them never
/// receives a fix that lowers a count. When this differs from the revision
/// its rows were made with, it discards them and scans the stores again, as
/// it does for another [`SCHEMA_VERSION`].
///
/// It is the version of the scan cache as well, so it can also rise when no
/// row changes. It does not cover prices: [`crate::PRICING_SNAPSHOT_DATE`]
/// names the price table.
pub const COUNTING_REVISION: u32 = PARSER_CACHE_SCHEMA;
const DEFAULT_MAX_FILES_PER_AGENT: usize = 25_000;
const DEFAULT_MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_MAX_ZSTD_DECODED_BYTES: usize = 128 * 1024 * 1024;
const DEFAULT_MAX_SQLITE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// An event with a token count above this is dropped as
/// [`SkipReason::ImplausibleTokenCount`].
pub const MAX_PLAUSIBLE_TOKENS: u64 = 100_000_000_000;
/// An event stamped more than this after the scan's clock is dropped as
/// [`SkipReason::FutureTimestamp`].
pub const MAX_FUTURE_EVENT_SKEW_MS: i64 = 48 * 3_600_000;

/// Why a scan failed as a whole.
///
/// No scan fails today: a file, line or event that cannot be read is counted
/// in [`ScanDiagnostics`] and the scan goes on. The type keeps the signature
/// of the entry points stable.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ScanError {
    /// The operating system refused something the scan cannot go on without.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Five token counts that do not overlap: their sum is every token of the
/// event, each counted once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    /// Input tokens that were neither read from nor written to a cache.
    pub input: u64,
    /// Input tokens written to a prompt cache, whatever their lifetime.
    pub cache_write: u64,
    /// Input tokens read from a prompt cache.
    pub cache_read: u64,
    /// Output tokens without reasoning tokens.
    pub output: u64,
    /// Reasoning ("thinking") tokens. They are billed at the output price.
    pub reasoning: u64,
}

impl TokenCounts {
    /// The sum of the five counts.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.input
            .saturating_add(self.cache_write)
            .saturating_add(self.cache_read)
            .saturating_add(self.output)
            .saturating_add(self.reasoning)
    }

    /// Everything sent to the model: `input + cache_write + cache_read`.
    #[must_use]
    pub const fn context_input_total(self) -> u64 {
        self.input
            .saturating_add(self.cache_write)
            .saturating_add(self.cache_read)
    }

    /// Everything billed at the output price: `output + reasoning`.
    #[must_use]
    pub const fn billed_output_total(self) -> u64 {
        self.output.saturating_add(self.reasoning)
    }

    #[must_use]
    pub(crate) const fn is_plausible(self) -> bool {
        self.input <= MAX_PLAUSIBLE_TOKENS
            && self.cache_write <= MAX_PLAUSIBLE_TOKENS
            && self.cache_read <= MAX_PLAUSIBLE_TOKENS
            && self.output <= MAX_PLAUSIBLE_TOKENS
            && self.reasoning <= MAX_PLAUSIBLE_TOKENS
    }

    /// `cache_read` as a share of [`TokenCounts::context_input_total`], in
    /// hundredths of a percent.
    #[must_use]
    pub fn cache_hit_bps(self) -> u32 {
        let denom = u128::from(self.context_input_total());
        if denom == 0 {
            return 0;
        }
        let num = u128::from(self.cache_read).saturating_mul(10_000);
        let bps = (num + denom / 2) / denom;
        u32::try_from(bps.min(10_000)).unwrap_or(10_000)
    }

    /// The sum of two counts, field by field.
    #[must_use]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self {
            input: self.input.saturating_add(rhs.input),
            cache_write: self.cache_write.saturating_add(rhs.cache_write),
            cache_read: self.cache_read.saturating_add(rhs.cache_read),
            output: self.output.saturating_add(rhs.output),
            reasoning: self.reasoning.saturating_add(rhs.reasoning),
        }
    }
}

/// One usage event as a parser returns it.
///
/// A parser fills `session_id`, `dedup_key` and `codex_mirror_turn` with the
/// identifiers it found; the scan replaces them with SHA-256 digests and
/// validates `model` before a record is cached or folded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UsageRecord {
    pub(crate) agent: AgentId,
    pub(crate) session_id: String,
    /// Two records with the same key are the same event and count once, in
    /// whichever file or agent store they are found. Build it from what
    /// identifies the event (message or response id, its own timestamp, its
    /// usage), never from the path of the file.
    pub(crate) dedup_key: String,
    /// Codex thread and turn id. An OpenClaw record that names a turn a Codex
    /// record also names is the mirror of that turn and is dropped.
    pub(crate) codex_mirror_turn: Option<(String, String)>,
    /// The agent's structured model field, or `unknown`.
    pub(crate) model: String,
    /// Unix milliseconds: the event's own time, else the previous timestamp
    /// in the same file or session. Never a file's modification time.
    pub(crate) timestamp_ms: i64,
    pub(crate) tokens: TokenCounts,
    /// The part of `tokens.cache_write` written with a one-hour lifetime.
    #[serde(default)]
    pub(crate) cache_write_1h: u64,
    /// A cost the agent recorded for this event, in millionths of a US
    /// dollar. Used only when the model has no rate in the table.
    pub(crate) reported_cost_micros: Option<u64>,
    /// Set by a store that writes a copied event under a new timestamp.
    /// `None` where copies keep the event's timestamp: of the records that
    /// share a `dedup_key`, the first in scan order is kept.
    #[serde(default)]
    pub(crate) restamped_copies: Option<RestampedCopies>,
}

/// How a record ranks among the records that share its `dedup_key` when a
/// copy is stamped later than its original: the record with the earliest
/// timestamp is kept and, of two at the same millisecond, the one whose
/// model is known; scan order decides what is left.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RestampedCopies {
    /// The key alone does not tell this event from another: a record with
    /// the same key at another millisecond than the kept one is an event of
    /// its own and is counted too.
    pub(crate) only_at_its_own_time: bool,
    /// The session the file says it was forked from. Until a record of that
    /// session has been read, this record may be a copy of an event dated
    /// earlier, and an incomplete scan does not seal its hour.
    pub(crate) forked_from: Option<String>,
}

/// One row of the result: the usage of one model by one agent in one UTC hour.
///
/// The fields of this row and of [`TokenCounts`] are the consumer contract
/// versioned by [`SCHEMA_VERSION`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HourlyRollup {
    /// Hours since the Unix epoch.
    pub hour_utc: i64,
    /// The agent whose store the events were read from.
    pub agent: AgentId,
    /// The normalized model id in the spelling the agent wrote, or `unknown`.
    pub model: String,
    /// The sum of the token counts of the events in this row.
    pub tokens: TokenCounts,
    /// Tokens of events that have neither a table rate nor an agent-recorded
    /// cost. They add nothing to `api_value_micros`.
    pub unpriced_tokens: u64,
    /// Value at API list prices, in millionths of a US dollar.
    pub api_value_micros: u64,
    /// Events counted in this row.
    pub turn_count: u32,
    /// Sessions with at least one event in this row.
    pub session_count: u32,
    /// An estimate from the gaps between events, at most 3600.
    pub active_seconds: u32,
}

/// Why a file, a line or an event was left out of the result.
///
/// The first seven reasons skip a whole file ([`SkipReason::skips_whole_file`]);
/// the others drop one line, row or event of a file that was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SkipReason {
    /// A file that is loaded whole (a JSON document) larger than
    /// `max_file_bytes`, or a database larger than `max_sqlite_bytes`. JSONL
    /// is read line by line and has no limit of its own.
    FileTooLarge,
    /// Not among the newest `max_files_per_agent` files of its agent.
    OverFileCap,
    /// The file, directory or database could not be read.
    Unreadable,
    /// A symlink below a data directory.
    SymlinkNotFollowed,
    /// A data directory that is a symlink to nothing.
    SymlinkRootUnresolved,
    /// A database with a pending rollback journal, or whose write-ahead log
    /// could not be copied consistently or within the size limit.
    SqliteBusy,
    /// A database with a non-empty write-ahead log whose private copy could
    /// not be written under the system temporary directory.
    TempCopyFailed,
    /// A JSONL line longer than `max_line_bytes`.
    OversizeLine,
    /// A zstd stream that is cut short, damaged or over
    /// `max_zstd_decoded_bytes`. The lines decoded before that point count.
    TruncatedZstd,
    /// A usage event with no timestamp of its own and none before it in the
    /// same file or session.
    UntimestampedEvent,
    /// A usage event with a token count above [`MAX_PLAUSIBLE_TOKENS`].
    ImplausibleTokenCount,
    /// Text a parser tried to decode as JSON and could not: a JSONL line that
    /// carries one of the parser's usage markers, or the JSON column of a
    /// database row. Lines without a marker are never decoded and never
    /// counted.
    InvalidJson,
    /// A JSONL line or a compressed event that is not valid UTF-8.
    InvalidUtf8,
    /// A usage event stamped at or before 1970-01-01T00:00:00Z.
    PreEpochTimestamp,
    /// A usage event stamped more than [`MAX_FUTURE_EVENT_SKEW_MS`] after the
    /// scan's clock.
    FutureTimestamp,
}

impl SkipReason {
    /// Every reason, whole-file reasons first.
    pub const ALL: &'static [Self] = &[
        Self::FileTooLarge,
        Self::OverFileCap,
        Self::Unreadable,
        Self::SymlinkNotFollowed,
        Self::SymlinkRootUnresolved,
        Self::SqliteBusy,
        Self::TempCopyFailed,
        Self::OversizeLine,
        Self::TruncatedZstd,
        Self::UntimestampedEvent,
        Self::ImplausibleTokenCount,
        Self::InvalidJson,
        Self::InvalidUtf8,
        Self::PreEpochTimestamp,
        Self::FutureTimestamp,
    ];

    /// The name of the reason in the serialized diagnostics.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::FileTooLarge => "file_too_large",
            Self::OverFileCap => "over_file_cap",
            Self::Unreadable => "unreadable",
            Self::SymlinkNotFollowed => "symlink_not_followed",
            Self::SymlinkRootUnresolved => "symlink_root_unresolved",
            Self::SqliteBusy => "sqlite_busy",
            Self::TempCopyFailed => "temp_copy_failed",
            Self::OversizeLine => "oversize_line",
            Self::TruncatedZstd => "truncated_zstd",
            Self::UntimestampedEvent => "untimestamped_event",
            Self::ImplausibleTokenCount => "implausible_token_count",
            Self::InvalidJson => "invalid_json",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::PreEpochTimestamp => "pre_epoch_timestamp",
            Self::FutureTimestamp => "future_timestamp",
        }
    }

    /// Whether the reason leaves out a whole file rather than one line, row
    /// or event of a file that was read.
    #[must_use]
    pub const fn skips_whole_file(self) -> bool {
        matches!(
            self,
            Self::FileTooLarge
                | Self::OverFileCap
                | Self::Unreadable
                | Self::SymlinkNotFollowed
                | Self::SymlinkRootUnresolved
                | Self::SqliteBusy
                | Self::TempCopyFailed
        )
    }
}

/// How often each [`SkipReason`] occurred.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct SkipCounts {
    /// [`SkipReason::FileTooLarge`].
    pub file_too_large: u64,
    /// [`SkipReason::OverFileCap`].
    pub over_file_cap: u64,
    /// [`SkipReason::Unreadable`].
    pub unreadable: u64,
    /// [`SkipReason::SymlinkNotFollowed`].
    pub symlink_not_followed: u64,
    /// [`SkipReason::SymlinkRootUnresolved`].
    pub symlink_root_unresolved: u64,
    /// [`SkipReason::SqliteBusy`].
    pub sqlite_busy: u64,
    /// [`SkipReason::TempCopyFailed`].
    pub temp_copy_failed: u64,
    /// [`SkipReason::OversizeLine`].
    pub oversize_line: u64,
    /// [`SkipReason::TruncatedZstd`].
    pub truncated_zstd: u64,
    /// [`SkipReason::UntimestampedEvent`].
    pub untimestamped_event: u64,
    /// [`SkipReason::ImplausibleTokenCount`].
    pub implausible_token_count: u64,
    /// [`SkipReason::InvalidJson`].
    pub invalid_json: u64,
    /// [`SkipReason::InvalidUtf8`].
    pub invalid_utf8: u64,
    /// [`SkipReason::PreEpochTimestamp`].
    pub pre_epoch_timestamp: u64,
    /// [`SkipReason::FutureTimestamp`].
    pub future_timestamp: u64,
}

impl SkipCounts {
    fn slot(&mut self, reason: SkipReason) -> &mut u64 {
        match reason {
            SkipReason::FileTooLarge => &mut self.file_too_large,
            SkipReason::OverFileCap => &mut self.over_file_cap,
            SkipReason::Unreadable => &mut self.unreadable,
            SkipReason::SymlinkNotFollowed => &mut self.symlink_not_followed,
            SkipReason::SymlinkRootUnresolved => &mut self.symlink_root_unresolved,
            SkipReason::SqliteBusy => &mut self.sqlite_busy,
            SkipReason::TempCopyFailed => &mut self.temp_copy_failed,
            SkipReason::OversizeLine => &mut self.oversize_line,
            SkipReason::TruncatedZstd => &mut self.truncated_zstd,
            SkipReason::UntimestampedEvent => &mut self.untimestamped_event,
            SkipReason::ImplausibleTokenCount => &mut self.implausible_token_count,
            SkipReason::InvalidJson => &mut self.invalid_json,
            SkipReason::InvalidUtf8 => &mut self.invalid_utf8,
            SkipReason::PreEpochTimestamp => &mut self.pre_epoch_timestamp,
            SkipReason::FutureTimestamp => &mut self.future_timestamp,
        }
    }

    /// How often `reason` occurred.
    #[must_use]
    pub const fn get(&self, reason: SkipReason) -> u64 {
        match reason {
            SkipReason::FileTooLarge => self.file_too_large,
            SkipReason::OverFileCap => self.over_file_cap,
            SkipReason::Unreadable => self.unreadable,
            SkipReason::SymlinkNotFollowed => self.symlink_not_followed,
            SkipReason::SymlinkRootUnresolved => self.symlink_root_unresolved,
            SkipReason::SqliteBusy => self.sqlite_busy,
            SkipReason::TempCopyFailed => self.temp_copy_failed,
            SkipReason::OversizeLine => self.oversize_line,
            SkipReason::TruncatedZstd => self.truncated_zstd,
            SkipReason::UntimestampedEvent => self.untimestamped_event,
            SkipReason::ImplausibleTokenCount => self.implausible_token_count,
            SkipReason::InvalidJson => self.invalid_json,
            SkipReason::InvalidUtf8 => self.invalid_utf8,
            SkipReason::PreEpochTimestamp => self.pre_epoch_timestamp,
            SkipReason::FutureTimestamp => self.future_timestamp,
        }
    }

    pub(crate) fn add(&mut self, reason: SkipReason, count: u64) {
        let slot = self.slot(reason);
        *slot = slot.saturating_add(count);
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        for &reason in SkipReason::ALL {
            self.add(reason, other.get(reason));
        }
    }

    /// Everything that was left out, whatever the reason.
    #[must_use]
    pub fn total(&self) -> u64 {
        SkipReason::ALL
            .iter()
            .fold(0u64, |sum, &reason| sum.saturating_add(self.get(reason)))
    }

    /// Files left out whole.
    #[must_use]
    pub fn whole_files(&self) -> u64 {
        SkipReason::ALL
            .iter()
            .filter(|reason| reason.skips_whole_file())
            .fold(0u64, |sum, &reason| sum.saturating_add(self.get(reason)))
    }

    /// Whether nothing was left out.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// The reasons that occurred, with their counts.
    pub fn nonzero(&self) -> impl Iterator<Item = (SkipReason, u64)> + '_ {
        SkipReason::ALL
            .iter()
            .map(move |&reason| (reason, self.get(reason)))
            .filter(|&(_, count)| count > 0)
    }
}

/// The part of [`ScanDiagnostics`] that belongs to one agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentDiagnostics {
    /// The agent these counts belong to.
    pub agent: AgentId,
    /// Files of this agent parsed in this call.
    pub files_scanned: u64,
    /// Files of this agent served from the scan cache.
    pub files_cached: u64,
    /// What was left out of this agent's store, by reason.
    #[serde(default)]
    pub skipped: SkipCounts,
    /// The part of this agent's value that is a cost the agent recorded for
    /// a model without a table rate.
    #[serde(default)]
    pub agent_reported_value_micros: u64,
    /// The first hour, in the unit of [`HourlyRollup::hour_utc`], from which
    /// this scan holds the agent's usage completely. A consumer that stores
    /// rows can replace the agent's stored rows of that hour and later with
    /// the rows of this scan; the stored rows of earlier hours cannot be
    /// rebuilt completely and stay.
    ///
    /// For an agent that writes one file per session it is the first hour
    /// that begins at or after the oldest modification time among the files
    /// that gave an event: an event is only in files modified at or after its
    /// time, and a file the agent deleted for its age was modified before
    /// every file that is left. Earlier hours hold only what a resumed or
    /// forked session copied into a later file. Where the files that gave an
    /// event are stores of the whole history (Hermes `state.db`, OpenCode
    /// `opencode.db`, Kilo `kilo.db`), it is the hour of the agent's earliest
    /// row.
    ///
    /// `None` when no file of the agent gave an event, and for every agent
    /// while [`ScanProgress::complete`](crate::ScanProgress::complete) is
    /// `false`.
    #[serde(default)]
    pub recountable_from_hour: Option<i64>,
}

impl AgentDiagnostics {
    /// The diagnostics of an agent none of whose files was read: every count
    /// zero and no hour. A consumer that builds diagnostics itself, in a test
    /// for example, starts here and sets fields; a scan fills them in.
    #[must_use]
    pub fn new(agent: AgentId) -> Self {
        Self {
            agent,
            files_scanned: 0,
            files_cached: 0,
            skipped: SkipCounts::default(),
            agent_reported_value_micros: 0,
            recountable_from_hour: None,
        }
    }
}

/// What a scan read, what it left out and why. Counts only: no paths, no
/// error text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ScanDiagnostics {
    /// Files parsed in this call.
    pub files_scanned: u64,
    /// Files served from the scan cache.
    pub files_cached: u64,
    /// Files skipped whole, for the reasons in `skipped`.
    pub files_skipped: u64,
    /// Events in the hourly rows after deduplication.
    pub events_counted: u64,
    /// Events and hard-linked files found a second time.
    pub duplicates_dropped: u64,
    /// The sum of the per-agent counts.
    #[serde(default)]
    pub skipped: SkipCounts,
    /// One entry per agent that has roots and is enabled, in scan order.
    #[serde(default)]
    pub agents: Vec<AgentDiagnostics>,
    /// The part of the total value that is a cost recorded by an agent for a
    /// model without a table rate.
    #[serde(default)]
    pub agent_reported_value_micros: u64,
}

impl ScanDiagnostics {
    pub(crate) fn agent_mut(&mut self, agent: AgentId) -> &mut AgentDiagnostics {
        let index = match self.agents.iter().position(|a| a.agent == agent) {
            Some(index) => index,
            None => {
                self.agents.push(AgentDiagnostics::new(agent));
                self.agents.len() - 1
            }
        };
        &mut self.agents[index]
    }
}

/// The result of a scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ScanOutput {
    /// [`SCHEMA_VERSION`] of the release that produced the rows.
    pub schema_version: u32,
    /// UTC date of the LiteLLM commit the rates were generated from.
    pub pricing_snapshot_date: String,
    /// Sorted by hour, agent and model.
    pub hourly: Vec<HourlyRollup>,
    /// A digest of the 32 earliest events. Once a history holds 32 events it
    /// does not change when later events are added, so a consumer can tell
    /// "the same stores, later" from "other stores". `None` for an empty or
    /// incomplete scan.
    pub genesis_fingerprint: Option<String>,
    /// What the scan read, what it left out and why.
    pub diagnostics: ScanDiagnostics,
}

impl ScanOutput {
    /// An output holding `hourly`, labelled with this release's
    /// [`SCHEMA_VERSION`] and [`PRICING_SNAPSHOT_DATE`], without a fingerprint
    /// and with empty diagnostics. For a consumer that rebuilds an output
    /// from rows it stored; a scan fills in the other fields.
    #[must_use]
    pub fn new(hourly: Vec<HourlyRollup>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            pricing_snapshot_date: PRICING_SNAPSHOT_DATE.to_string(),
            hourly,
            genesis_fingerprint: None,
            diagnostics: ScanDiagnostics::default(),
        }
    }
}

/// Where a scan looks and how much it reads.
///
/// [`ScanConfig::from_environment`] fills in the default locations and
/// limits. [`ScanConfig::empty`] reads nothing until roots are added, which is
/// what tests use. A root is a directory to walk or a single file;
/// [`ScanConfig::add_home`] adds the roots of a second home of an agent.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ScanConfig {
    roots: BTreeMap<AgentId, Vec<PathBuf>>,
    /// The agents to read. `None` reads every agent.
    pub enabled_agents: Option<Vec<AgentId>>,
    /// Only the newest files of an agent are read, up to this many.
    pub max_files_per_agent: usize,
    /// A larger JSON document is skipped, and a database with a non-empty
    /// write-ahead log when the two together are larger. JSONL files, which
    /// are read line by line, are not limited.
    pub max_file_bytes: u64,
    /// A longer JSONL line is skipped.
    pub max_line_bytes: usize,
    /// A zstd stream is read up to this many decoded bytes.
    pub max_zstd_decoded_bytes: usize,
    /// A larger SQLite database is skipped.
    pub max_sqlite_bytes: u64,
    /// The scan's clock in Unix milliseconds. `None` reads the system clock.
    pub now_unix_ms: Option<i64>,
}

impl ScanConfig {
    /// The default locations of every agent, as `HOME` and the agents'
    /// override variables place them, and the default limits.
    #[must_use]
    pub fn from_environment() -> Self {
        Self::from_lookup(&|variable| std::env::var_os(variable))
    }

    pub(crate) fn from_lookup(lookup: &dyn Fn(&str) -> Option<OsString>) -> Self {
        let mut config = Self::empty();
        for &agent in AgentId::ALL {
            let spec = agent.spec();
            config.set_roots(agent, (spec.default_roots)(&Env::new(lookup, spec.env)));
        }
        config
    }

    /// No roots, every agent enabled, the default limits.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            roots: BTreeMap::new(),
            enabled_agents: None,
            max_files_per_agent: DEFAULT_MAX_FILES_PER_AGENT,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_zstd_decoded_bytes: DEFAULT_MAX_ZSTD_DECODED_BYTES,
            max_sqlite_bytes: DEFAULT_MAX_SQLITE_BYTES,
            now_unix_ms: None,
        }
    }

    /// The roots read for `agent`, in the order they are walked.
    #[must_use]
    pub fn roots(&self, agent: AgentId) -> &[PathBuf] {
        self.roots.get(&agent).map_or(&[], Vec::as_slice)
    }

    /// Replaces the roots read for `agent`.
    pub fn set_roots(&mut self, agent: AgentId, roots: Vec<PathBuf>) {
        self.roots.insert(agent, roots);
    }

    /// Adds one more root for `agent`, after the ones it has.
    pub fn add_root(&mut self, agent: AgentId, root: impl Into<PathBuf>) {
        self.roots.entry(agent).or_default().push(root.into());
    }

    /// Adds the store `agent` keeps under a further home.
    ///
    /// `dir` is what the agent's override variable, the first one the table
    /// in `README.md` lists for it, would be set to, and the roots added are
    /// the default locations below it: `add_home(AgentId::Codex, "/w/.codex")`
    /// adds `/w/.codex/sessions` and `/w/.codex/archived_sessions`. If none
    /// of those locations exists, or the agent has no override variable,
    /// `dir` is added as a root itself, as [`ScanConfig::add_root`] does.
    pub fn add_home(&mut self, agent: AgentId, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        let spec = agent.spec();
        let below_dir = spec.env.first().map_or_else(Vec::new, |&variable| {
            let only_the_override =
                |name: &str| (name == variable).then(|| dir.clone().into_os_string());
            (spec.default_roots)(&Env::new(&only_the_override, spec.env))
        });
        if below_dir.iter().any(|root| root.exists()) {
            for root in below_dir {
                self.add_root(agent, root);
            }
        } else {
            self.add_root(agent, dir);
        }
    }

    /// Whether a scan reads `agent`: `enabled_agents` is `None` or names it.
    #[must_use]
    pub fn allows(&self, agent: AgentId) -> bool {
        match &self.enabled_agents {
            Some(list) => list.contains(&agent),
            None => true,
        }
    }
}

impl Default for ScanConfig {
    /// [`ScanConfig::from_environment`].
    fn default() -> Self {
        Self::from_environment()
    }
}

/// Which rows a [`LedgerProjection`] sums and how it cuts them into days.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProjectionOptions {
    /// The present, in Unix milliseconds. "Today" and the window end here.
    pub now_ms: i64,
    /// The offset of local time from UTC, in minutes. Days are local days.
    pub tz_offset_minutes: i32,
    /// The number of local days summed, ending today. `None` sums all rows.
    pub window_days: Option<u32>,
    /// Sum only the rows of this agent.
    pub agent_filter: Option<AgentId>,
}

impl ProjectionOptions {
    /// Every agent, all time, days in UTC, with `now_ms` as the present.
    #[must_use]
    pub const fn new(now_ms: i64) -> Self {
        Self {
            now_ms,
            tz_offset_minutes: 0,
            window_days: None,
            agent_filter: None,
        }
    }

    /// The same options with days cut at this offset from UTC.
    #[must_use]
    pub const fn with_tz_offset_minutes(mut self, tz_offset_minutes: i32) -> Self {
        self.tz_offset_minutes = tz_offset_minutes;
        self
    }

    /// The same options with this window.
    #[must_use]
    pub const fn with_window_days(mut self, window_days: Option<u32>) -> Self {
        self.window_days = window_days;
        self
    }

    /// The same options with this agent filter.
    #[must_use]
    pub const fn with_agent_filter(mut self, agent_filter: Option<AgentId>) -> Self {
        self.agent_filter = agent_filter;
        self
    }
}

/// One local day of a [`LedgerProjection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DailyPoint {
    /// The local date, `YYYY-MM-DD`.
    pub date: String,
    /// The local date in days since 1970-01-01.
    pub day_index: i64,
    /// The token counts of the day.
    pub tokens: TokenCounts,
    /// The part of `tokens` that has no price.
    pub unpriced_tokens: u64,
    /// The value of the day in millionths of a US dollar.
    pub api_value_micros: u64,
    /// Events counted on the day.
    pub turn_count: u32,
    /// The sum of the rows' `active_seconds`, at most 86400.
    pub active_seconds: u32,
    /// The day's value relative to the busiest day of the projection: 0 for
    /// none, then 1 to 4. A day without value is ranked by its tokens.
    pub intensity: u8,
}

/// The share of one agent in a [`LedgerProjection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AgentSplit {
    /// The agent.
    pub agent: AgentId,
    /// [`AgentId::title`].
    pub title: String,
    /// The agent's token counts in the window.
    pub tokens: TokenCounts,
    /// The part of `tokens` that has no price.
    pub unpriced_tokens: u64,
    /// The agent's value in millionths of a US dollar.
    pub api_value_micros: u64,
    /// [`TokenCounts::cache_hit_bps`] of `tokens`.
    pub cache_hit_bps: u32,
    /// Events counted for the agent.
    pub turn_count: u32,
    /// The agent's share of the window's value, in hundredths of a percent;
    /// its share of the tokens when the window has no value.
    pub share_bps: u32,
}

/// The share of one model in a [`LedgerProjection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ModelSplit {
    /// The model id, as in [`HourlyRollup::model`].
    pub model: String,
    /// The agent that used the model for the most tokens.
    pub primary_agent: AgentId,
    /// The model's token counts in the window.
    pub tokens: TokenCounts,
    /// The part of `tokens` that has no price.
    pub unpriced_tokens: u64,
    /// The model's value in millionths of a US dollar.
    pub api_value_micros: u64,
    /// [`TokenCounts::cache_hit_bps`] of `tokens`.
    pub cache_hit_bps: u32,
    /// Events counted for the model.
    pub turn_count: u32,
    /// The model's share of the window's value, in hundredths of a percent;
    /// its share of the tokens when the window has no value.
    pub share_bps: u32,
}

/// The totals of a [`LedgerProjection`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LedgerSummary {
    /// The value of the window in millionths of a US dollar.
    pub api_value_micros: u64,
    /// The token counts of the window.
    pub tokens: TokenCounts,
    /// The part of `tokens` that has no price.
    pub unpriced_tokens: u64,
    /// [`TokenCounts::cache_hit_bps`] of `tokens`.
    pub cache_hit_bps: u32,
    /// Events counted in the window.
    pub turn_count: u64,
    /// Days of the window with usage.
    pub active_days: u32,
    /// Days in the window. Without `window_days`, the days from the first
    /// day with usage to today.
    pub window_days: u32,
    /// Consecutive days with usage ending today or yesterday.
    pub current_streak_days: u32,
    /// The longest run of consecutive days with usage.
    pub longest_streak_days: u32,
    /// The sum of the days' `active_seconds`.
    pub active_seconds: u64,
    /// The date of the day with the highest value.
    pub peak_day_date: Option<String>,
    /// The value of that day in millionths of a US dollar.
    pub peak_day_micros: u64,
}

/// Hourly rows summed into days, agents and models for one time zone and
/// window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LedgerProjection {
    /// The totals of the window.
    pub summary: LedgerSummary,
    /// One point per local day, oldest first. Days without usage are
    /// included when the range is at most 400 days.
    pub daily: Vec<DailyPoint>,
    /// 24 rows, one per local hour of the day, of 30 columns, one per day
    /// with today last: the value of that hour on that day on the scale of
    /// [`DailyPoint::intensity`]. It always covers the last 30 days, whatever
    /// the window.
    pub voiceprint_24x30: Vec<Vec<u8>>,
    /// One entry per agent with usage, highest value first.
    pub agents: Vec<AgentSplit>,
    /// One entry per model with usage, highest value first.
    pub models: Vec<ModelSplit>,
}

impl LedgerProjection {
    /// Sums `rollups` as `opts` says. Rows dated more than a day after
    /// `opts.now_ms` are left out.
    #[must_use]
    pub fn from_rollups(rollups: &[HourlyRollup], opts: ProjectionOptions) -> Self {
        let offset_ms = i64::from(opts.tz_offset_minutes).saturating_mul(60_000);
        let today_index = (opts.now_ms.saturating_add(offset_ms)).div_euclid(86_400_000);
        let min_day_index = opts
            .window_days
            .filter(|&d| d > 0)
            .map(|d| today_index.saturating_sub(i64::from(d) - 1));

        #[derive(Default)]
        struct AgentAcc {
            tokens: TokenCounts,
            unpriced_tokens: u64,
            api_value_micros: u64,
            turn_count: u32,
        }

        #[derive(Default)]
        struct ModelAcc {
            tokens: TokenCounts,
            unpriced_tokens: u64,
            api_value_micros: u64,
            turn_count: u32,
            by_agent: BTreeMap<AgentId, u64>,
        }

        let mut day_map: BTreeMap<i64, DailyPoint> = BTreeMap::new();
        let mut agent_map: BTreeMap<AgentId, AgentAcc> = BTreeMap::new();
        let mut model_map: BTreeMap<String, ModelAcc> = BTreeMap::new();
        let mut matrix_raw = [[0u64; 30]; 24];

        let mut earliest_seen: Option<i64> = None;

        for row in rollups {
            if let Some(filter) = opts.agent_filter {
                if row.agent != filter {
                    continue;
                }
            }
            let local_ms = row
                .hour_utc
                .saturating_mul(3_600_000)
                .saturating_add(offset_ms);
            let day_idx = local_ms.div_euclid(86_400_000);
            if day_idx > today_index + 1 {
                continue;
            }
            let local_hour = usize::try_from(local_ms.rem_euclid(86_400_000) / 3_600_000)
                .unwrap_or(0)
                .min(23);

            let delta_from_today = today_index - day_idx;
            if (0..30).contains(&delta_from_today) {
                let col = 29 - usize::try_from(delta_from_today).unwrap_or(0);
                let signal = if row.api_value_micros > 0 {
                    row.api_value_micros
                } else {
                    row.tokens.total() / 1_000
                };
                matrix_raw[local_hour][col] = matrix_raw[local_hour][col].saturating_add(signal);
            }

            if let Some(min_day) = min_day_index {
                if day_idx < min_day || day_idx > today_index {
                    continue;
                }
            }

            earliest_seen = Some(earliest_seen.map_or(day_idx, |prev| prev.min(day_idx)));

            let entry = day_map.entry(day_idx).or_insert_with(|| DailyPoint {
                date: crate::util::format_day_index(day_idx),
                day_index: day_idx,
                tokens: TokenCounts::default(),
                unpriced_tokens: 0,
                api_value_micros: 0,
                turn_count: 0,
                active_seconds: 0,
                intensity: 0,
            });
            entry.tokens = entry.tokens.saturating_add(row.tokens);
            entry.unpriced_tokens = entry.unpriced_tokens.saturating_add(row.unpriced_tokens);
            entry.api_value_micros = entry.api_value_micros.saturating_add(row.api_value_micros);
            entry.turn_count = entry.turn_count.saturating_add(row.turn_count);
            entry.active_seconds = entry
                .active_seconds
                .saturating_add(row.active_seconds)
                .min(86_400);

            let ag = agent_map.entry(row.agent).or_default();
            ag.tokens = ag.tokens.saturating_add(row.tokens);
            ag.unpriced_tokens = ag.unpriced_tokens.saturating_add(row.unpriced_tokens);
            ag.api_value_micros = ag.api_value_micros.saturating_add(row.api_value_micros);
            ag.turn_count = ag.turn_count.saturating_add(row.turn_count);

            let md = model_map.entry(row.model.clone()).or_default();
            md.tokens = md.tokens.saturating_add(row.tokens);
            md.unpriced_tokens = md.unpriced_tokens.saturating_add(row.unpriced_tokens);
            md.api_value_micros = md.api_value_micros.saturating_add(row.api_value_micros);
            md.turn_count = md.turn_count.saturating_add(row.turn_count);
            let by_agent = md.by_agent.entry(row.agent).or_insert(0);
            *by_agent = by_agent.saturating_add(row.tokens.total());
        }

        let range_start = min_day_index.or(earliest_seen).unwrap_or(today_index);
        let range_end = today_index.max(range_start);
        let span_days = u32::try_from((range_end - range_start + 1).clamp(1, 3_650)).unwrap_or(30);

        let mut daily = Vec::with_capacity(span_days as usize);
        if span_days <= 400 {
            for d in range_start..=range_end {
                if let Some(pt) = day_map.remove(&d) {
                    daily.push(pt);
                } else {
                    daily.push(DailyPoint {
                        date: crate::util::format_day_index(d),
                        day_index: d,
                        tokens: TokenCounts::default(),
                        unpriced_tokens: 0,
                        api_value_micros: 0,
                        turn_count: 0,
                        active_seconds: 0,
                        intensity: 0,
                    });
                }
            }
        } else {
            daily.extend(day_map.into_values());
        }

        let max_day_signal = daily
            .iter()
            .map(|d| {
                if d.api_value_micros > 0 {
                    d.api_value_micros
                } else {
                    d.tokens.total() / 1_000
                }
            })
            .max()
            .unwrap_or(0);

        let mut total_tokens = TokenCounts::default();
        let mut total_unpriced = 0u64;
        let mut total_micros = 0u64;
        let mut total_turns = 0u64;
        let mut total_active_secs = 0u64;
        let mut active_days = 0u32;
        let mut peak_date: Option<String> = None;
        let mut peak_micros = 0u64;

        let mut active_day_set = std::collections::HashSet::new();
        for pt in &mut daily {
            let signal = if pt.api_value_micros > 0 {
                pt.api_value_micros
            } else {
                pt.tokens.total() / 1_000
            };
            pt.intensity = quantize_intensity(signal, max_day_signal);
            if pt.tokens.total() > 0 || pt.turn_count > 0 {
                active_days = active_days.saturating_add(1);
                active_day_set.insert(pt.day_index);
                if pt.api_value_micros > peak_micros || peak_date.is_none() {
                    peak_micros = pt.api_value_micros;
                    peak_date = Some(pt.date.clone());
                }
            }
            total_tokens = total_tokens.saturating_add(pt.tokens);
            total_unpriced = total_unpriced.saturating_add(pt.unpriced_tokens);
            total_micros = total_micros.saturating_add(pt.api_value_micros);
            total_turns = total_turns.saturating_add(u64::from(pt.turn_count));
            total_active_secs = total_active_secs.saturating_add(u64::from(pt.active_seconds));
        }

        let (current_streak_days, longest_streak_days) =
            compute_streaks(&active_day_set, today_index);

        let max_cell = matrix_raw
            .iter()
            .flat_map(|r| r.iter().copied())
            .max()
            .unwrap_or(0);
        let voiceprint_24x30 = matrix_raw
            .iter()
            .map(|row| {
                row.iter()
                    .map(|&v| quantize_intensity(v, max_cell))
                    .collect::<Vec<u8>>()
            })
            .collect();

        let share_denom_micros = total_micros;
        let share_denom_tokens = total_tokens.total();

        let mut agents: Vec<AgentSplit> = agent_map
            .into_iter()
            .map(|(agent, acc)| AgentSplit {
                agent,
                title: agent.title().to_string(),
                cache_hit_bps: acc.tokens.cache_hit_bps(),
                share_bps: compute_share_bps(
                    acc.api_value_micros,
                    acc.tokens.total(),
                    share_denom_micros,
                    share_denom_tokens,
                ),
                tokens: acc.tokens,
                unpriced_tokens: acc.unpriced_tokens,
                api_value_micros: acc.api_value_micros,
                turn_count: acc.turn_count,
            })
            .collect();
        agents.sort_by(|a, b| {
            b.api_value_micros
                .cmp(&a.api_value_micros)
                .then_with(|| b.tokens.total().cmp(&a.tokens.total()))
                .then_with(|| a.agent.cmp(&b.agent))
        });

        let mut models: Vec<ModelSplit> = model_map
            .into_iter()
            .map(|(model, acc)| {
                let primary_agent = acc
                    .by_agent
                    .into_iter()
                    .max_by_key(|&(_, count)| count)
                    .map_or(AgentId::Claude, |(ag, _)| ag);
                ModelSplit {
                    model,
                    primary_agent,
                    cache_hit_bps: acc.tokens.cache_hit_bps(),
                    share_bps: compute_share_bps(
                        acc.api_value_micros,
                        acc.tokens.total(),
                        share_denom_micros,
                        share_denom_tokens,
                    ),
                    tokens: acc.tokens,
                    unpriced_tokens: acc.unpriced_tokens,
                    api_value_micros: acc.api_value_micros,
                    turn_count: acc.turn_count,
                }
            })
            .collect();
        models.sort_by(|a, b| {
            b.api_value_micros
                .cmp(&a.api_value_micros)
                .then_with(|| b.tokens.total().cmp(&a.tokens.total()))
                .then_with(|| a.model.cmp(&b.model))
        });

        LedgerProjection {
            summary: LedgerSummary {
                api_value_micros: total_micros,
                tokens: total_tokens,
                unpriced_tokens: total_unpriced,
                cache_hit_bps: total_tokens.cache_hit_bps(),
                turn_count: total_turns,
                active_days,
                window_days: span_days,
                current_streak_days,
                longest_streak_days,
                active_seconds: total_active_secs,
                peak_day_date: peak_date,
                peak_day_micros: peak_micros,
            },
            daily,
            voiceprint_24x30,
            agents,
            models,
        }
    }
}

fn quantize_intensity(val: u64, max_val: u64) -> u8 {
    if val == 0 || max_val == 0 {
        return 0;
    }
    let ratio_bps = (u128::from(val) * 10_000) / u128::from(max_val);
    if ratio_bps >= 7_500 {
        4
    } else if ratio_bps >= 4_500 {
        3
    } else if ratio_bps >= 1_800 {
        2
    } else {
        1
    }
}

fn compute_share_bps(micros: u64, tokens: u64, total_micros: u64, total_tokens: u64) -> u32 {
    let (num, den) = if total_micros > 0 {
        (u128::from(micros), u128::from(total_micros))
    } else if total_tokens > 0 {
        (u128::from(tokens), u128::from(total_tokens))
    } else {
        return 0;
    };
    let bps = (num * 10_000 + den / 2) / den;
    u32::try_from(bps.min(10_000)).unwrap_or(10_000)
}

fn compute_streaks(days: &std::collections::HashSet<i64>, today_index: i64) -> (u32, u32) {
    if days.is_empty() {
        return (0, 0);
    }
    let mut sorted: Vec<i64> = days.iter().copied().collect();
    sorted.sort_unstable();
    let mut longest = 1u32;
    let mut run = 1u32;
    for pair in sorted.windows(2) {
        if pair[1] == pair[0] + 1 {
            run = run.saturating_add(1);
            if run > longest {
                longest = run;
            }
        } else if pair[1] > pair[0] + 1 {
            run = 1;
        }
    }

    let anchor = if days.contains(&today_index) {
        Some(today_index)
    } else if days.contains(&(today_index - 1)) {
        Some(today_index - 1)
    } else {
        None
    };

    let mut current = 0u32;
    if let Some(mut cursor) = anchor {
        while days.contains(&cursor) {
            current = current.saturating_add(1);
            cursor -= 1;
        }
    }
    (current, longest)
}
