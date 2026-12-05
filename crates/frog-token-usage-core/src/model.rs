use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use thiserror::Error;

/// Version of the serialized [`ScanOutput`] and [`HourlyRollup`] shape.
///
/// Raised when a field of a row is removed or renamed, or when a field starts
/// to count something else. Consumers that store rows compare it before
/// merging rows from two releases.
pub const SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_MAX_FILES_PER_AGENT: usize = 25_000;
pub const DEFAULT_MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_MAX_ZSTD_DECODED_BYTES: usize = 128 * 1024 * 1024;
pub const DEFAULT_MAX_SQLITE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// An event with a token count above this is dropped as
/// [`SkipReason::ImplausibleTokenCount`].
pub const MAX_PLAUSIBLE_TOKENS: u64 = 100_000_000_000;
/// An event stamped more than this after the scan's clock is dropped as
/// [`SkipReason::FutureTimestamp`].
pub const MAX_FUTURE_EVENT_SKEW_MS: i64 = 48 * 3_600_000;

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// The agents whose stores are read.
///
/// The order of [`AgentId::ALL`] is stored in the scan cache: append new
/// agents at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentId {
    Claude,
    Codex,
    Agy,
    Pi,
    Omp,
    #[serde(rename = "opencode")]
    OpenCode,
    Hermes,
    Dsh,
    Kilo,
    #[serde(rename = "openclaw")]
    OpenClaw,
}

impl AgentId {
    pub const ALL: [Self; 10] = [
        Self::Claude,
        Self::Codex,
        Self::Agy,
        Self::Pi,
        Self::Omp,
        Self::OpenCode,
        Self::Hermes,
        Self::Dsh,
        Self::Kilo,
        Self::OpenClaw,
    ];

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Pi => "pi",
            Self::Omp => "omp",
            Self::OpenCode => "opencode",
            Self::Hermes => "hermes",
            Self::Dsh => "dsh",
            Self::Kilo => "kilo",
            Self::OpenClaw => "openclaw",
        }
    }

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
            Self::Pi => "Pi",
            Self::Omp => "omp",
            Self::OpenCode => "OpenCode",
            Self::Hermes => "Hermes Agent",
            Self::Dsh => "DeepSeek Harness",
            Self::Kilo => "Kilo Code",
            Self::OpenClaw => "OpenClaw",
        }
    }

    #[must_use]
    pub fn parse_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "agy" | "antigravity" | "antigravity-cli" => Some(Self::Agy),
            "pi" => Some(Self::Pi),
            "omp" | "oh-my-pi" => Some(Self::Omp),
            "opencode" | "open-code" => Some(Self::OpenCode),
            "hermes" | "hermes-agent" => Some(Self::Hermes),
            "dsh" | "deepseek-harness" => Some(Self::Dsh),
            "kilo" | "kilocode" | "kilo-code" => Some(Self::Kilo),
            "openclaw" | "open-claw" => Some(Self::OpenClaw),
            _ => None,
        }
    }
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
    #[must_use]
    pub const fn total(self) -> u64 {
        self.input
            .saturating_add(self.cache_write)
            .saturating_add(self.cache_read)
            .saturating_add(self.output)
            .saturating_add(self.reasoning)
    }

    #[must_use]
    pub const fn context_input_total(self) -> u64 {
        self.input
            .saturating_add(self.cache_write)
            .saturating_add(self.cache_read)
    }

    #[must_use]
    pub const fn billed_output_total(self) -> u64 {
        self.output.saturating_add(self.reasoning)
    }

    #[must_use]
    pub const fn is_plausible(self) -> bool {
        self.input <= MAX_PLAUSIBLE_TOKENS
            && self.cache_write <= MAX_PLAUSIBLE_TOKENS
            && self.cache_read <= MAX_PLAUSIBLE_TOKENS
            && self.output <= MAX_PLAUSIBLE_TOKENS
            && self.reasoning <= MAX_PLAUSIBLE_TOKENS
    }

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
pub struct UsageRecord {
    pub agent: AgentId,
    pub session_id: String,
    /// Two records with the same key are the same event and count once, in
    /// whichever file or agent store they are found. Build it from what
    /// identifies the event (message or response id, its own timestamp, its
    /// usage), never from the path of the file.
    pub dedup_key: String,
    /// Codex thread and turn id. An OpenClaw record that names a turn a Codex
    /// record also names is the mirror of that turn and is dropped.
    pub codex_mirror_turn: Option<(String, String)>,
    /// The agent's structured model field, or `unknown`.
    pub model: String,
    /// Unix milliseconds: the event's own time, else the previous timestamp
    /// in the same file or session. Never a file's modification time.
    pub timestamp_ms: i64,
    pub tokens: TokenCounts,
    /// The part of `tokens.cache_write` written with a one-hour lifetime.
    #[serde(default)]
    pub cache_write_1h: u64,
    /// A cost the agent recorded for this event, in millionths of a US
    /// dollar. Used only when the model has no rate in the table.
    pub reported_cost_micros: Option<u64>,
}

/// One row of the result: the usage of one model by one agent in one UTC hour.
///
/// The fields of this row and of [`TokenCounts`] are the consumer contract
/// versioned by [`SCHEMA_VERSION`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HourlyRollup {
    /// Hours since the Unix epoch.
    pub hour_utc: i64,
    pub agent: AgentId,
    /// The normalized model id in the spelling the agent wrote, or `unknown`.
    pub model: String,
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
/// The first six reasons skip a whole file ([`SkipReason::skips_whole_file`]);
/// the others drop one line, row or event of a file that was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SkipReason {
    /// Larger than `max_file_bytes`, or `max_sqlite_bytes` for a database.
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
    pub const ALL: [Self; 14] = [
        Self::FileTooLarge,
        Self::OverFileCap,
        Self::Unreadable,
        Self::SymlinkNotFollowed,
        Self::SymlinkRootUnresolved,
        Self::SqliteBusy,
        Self::OversizeLine,
        Self::TruncatedZstd,
        Self::UntimestampedEvent,
        Self::ImplausibleTokenCount,
        Self::InvalidJson,
        Self::InvalidUtf8,
        Self::PreEpochTimestamp,
        Self::FutureTimestamp,
    ];

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::FileTooLarge => "file_too_large",
            Self::OverFileCap => "over_file_cap",
            Self::Unreadable => "unreadable",
            Self::SymlinkNotFollowed => "symlink_not_followed",
            Self::SymlinkRootUnresolved => "symlink_root_unresolved",
            Self::SqliteBusy => "sqlite_busy",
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
        )
    }
}

/// How often each [`SkipReason`] occurred.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkipCounts {
    pub file_too_large: u64,
    pub over_file_cap: u64,
    pub unreadable: u64,
    pub symlink_not_followed: u64,
    pub symlink_root_unresolved: u64,
    pub sqlite_busy: u64,
    pub oversize_line: u64,
    pub truncated_zstd: u64,
    pub untimestamped_event: u64,
    pub implausible_token_count: u64,
    pub invalid_json: u64,
    pub invalid_utf8: u64,
    pub pre_epoch_timestamp: u64,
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

    #[must_use]
    pub const fn get(&self, reason: SkipReason) -> u64 {
        match reason {
            SkipReason::FileTooLarge => self.file_too_large,
            SkipReason::OverFileCap => self.over_file_cap,
            SkipReason::Unreadable => self.unreadable,
            SkipReason::SymlinkNotFollowed => self.symlink_not_followed,
            SkipReason::SymlinkRootUnresolved => self.symlink_root_unresolved,
            SkipReason::SqliteBusy => self.sqlite_busy,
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

    pub fn add(&mut self, reason: SkipReason, count: u64) {
        let slot = self.slot(reason);
        *slot = slot.saturating_add(count);
    }

    pub fn merge(&mut self, other: &Self) {
        for reason in SkipReason::ALL {
            self.add(reason, other.get(reason));
        }
    }

    #[must_use]
    pub fn total(&self) -> u64 {
        SkipReason::ALL
            .iter()
            .fold(0u64, |sum, &reason| sum.saturating_add(self.get(reason)))
    }

    #[must_use]
    pub fn whole_files(&self) -> u64 {
        SkipReason::ALL
            .iter()
            .filter(|reason| reason.skips_whole_file())
            .fold(0u64, |sum, &reason| sum.saturating_add(self.get(reason)))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    pub fn nonzero(&self) -> impl Iterator<Item = (SkipReason, u64)> + '_ {
        SkipReason::ALL
            .into_iter()
            .map(move |reason| (reason, self.get(reason)))
            .filter(|&(_, count)| count > 0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDiagnostics {
    pub agent: AgentId,
    pub files_scanned: u64,
    pub files_cached: u64,
    #[serde(default)]
    pub skipped: SkipCounts,
    #[serde(default)]
    pub agent_reported_value_micros: u64,
}

/// What a scan read, what it left out and why. Counts only: no paths, no
/// error text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default)]
    pub agents: Vec<AgentDiagnostics>,
    /// The part of the total value that is a cost recorded by an agent for a
    /// model without a table rate.
    #[serde(default)]
    pub agent_reported_value_micros: u64,
}

impl ScanDiagnostics {
    pub fn agent_mut(&mut self, agent: AgentId) -> &mut AgentDiagnostics {
        let index = match self.agents.iter().position(|a| a.agent == agent) {
            Some(index) => index,
            None => {
                self.agents.push(AgentDiagnostics {
                    agent,
                    files_scanned: 0,
                    files_cached: 0,
                    skipped: SkipCounts::default(),
                    agent_reported_value_micros: 0,
                });
                self.agents.len() - 1
            }
        };
        &mut self.agents[index]
    }
}

/// The result of a scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub diagnostics: ScanDiagnostics,
}

/// Where a scan looks and how much it reads.
///
/// [`ScanConfig::from_environment`] fills in the default locations and
/// limits. [`ScanConfig::empty`] reads nothing until roots are added, which is
/// what tests use. Each `*_roots` entry is a directory to walk or a single
/// file.
#[derive(Debug, Clone)]
pub struct ScanConfig {
    pub home_dir: Option<PathBuf>,
    pub xdg_data_dir: Option<PathBuf>,
    pub xdg_config_dir: Option<PathBuf>,
    pub claude_roots: Vec<PathBuf>,
    pub codex_roots: Vec<PathBuf>,
    pub agy_roots: Vec<PathBuf>,
    pub pi_roots: Vec<PathBuf>,
    pub omp_roots: Vec<PathBuf>,
    pub opencode_roots: Vec<PathBuf>,
    pub hermes_roots: Vec<PathBuf>,
    pub dsh_roots: Vec<PathBuf>,
    pub kilo_roots: Vec<PathBuf>,
    pub openclaw_roots: Vec<PathBuf>,
    pub enabled_agents: Option<Vec<AgentId>>,
    pub max_files_per_agent: usize,
    pub max_file_bytes: u64,
    pub max_line_bytes: usize,
    pub max_zstd_decoded_bytes: usize,
    pub max_sqlite_bytes: u64,
    /// The scan's clock in Unix milliseconds. `None` reads the system clock.
    pub now_unix_ms: Option<i64>,
}

impl ScanConfig {
    #[must_use]
    pub fn from_environment() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let xdg_data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
        let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")));

        let mut cfg = Self::empty();
        cfg.home_dir.clone_from(&home);
        cfg.xdg_data_dir.clone_from(&xdg_data);
        cfg.xdg_config_dir.clone_from(&xdg_config);

        if let Some(claude_home) = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".claude")))
        {
            cfg.claude_roots.push(claude_home.join("projects"));
        }

        if let Some(codex_home) = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".codex")))
        {
            cfg.codex_roots.push(codex_home.join("sessions"));
            cfg.codex_roots.push(codex_home.join("archived_sessions"));
        }

        if let Some(h) = &home {
            cfg.agy_roots
                .push(h.join(".gemini/antigravity-cli/conversations"));
            cfg.agy_roots
                .push(h.join(".gemini/antigravity/conversations"));
            cfg.pi_roots.push(h.join(".pi/agent/sessions"));
            cfg.omp_roots.push(h.join(".omp/agent/sessions"));
            cfg.openclaw_roots.push(h.join(".openclaw/agents"));
        }

        if let Some(pi_env) = std::env::var_os("PI_CODING_AGENT_DIR").map(PathBuf::from) {
            let sessions = pi_env.join("sessions");
            if pi_env.to_string_lossy().contains(".omp") {
                if !cfg.omp_roots.contains(&sessions) {
                    cfg.omp_roots.push(sessions);
                }
            } else if !cfg.pi_roots.contains(&sessions) {
                cfg.pi_roots.push(sessions);
            }
        }

        if let Some(oc_dir) = std::env::var_os("OPENCODE_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| xdg_data.as_ref().map(|d| d.join("opencode")))
        {
            cfg.opencode_roots.push(oc_dir.join("opencode.db"));
            cfg.opencode_roots.push(oc_dir.join("storage/message"));
        }

        if let Some(hermes_home) = std::env::var_os("HERMES_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".hermes")))
        {
            cfg.hermes_roots.push(hermes_home.join("state.db"));
        }

        if let Some(dsh_home) = std::env::var_os("DSH_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".dsh")))
        {
            cfg.dsh_roots.push(dsh_home.join("sessions"));
        }

        if let Some(d) = &xdg_data {
            cfg.kilo_roots.push(d.join("kilo/kilo.db"));
        }
        if let Some(c) = &xdg_config {
            cfg.kilo_roots
                .push(c.join("Code/User/globalStorage/kilocode.kilo-code/tasks"));
            cfg.kilo_roots
                .push(c.join("Cursor/User/globalStorage/kilocode.kilo-code/tasks"));
        }
        if let Some(h) = &home {
            let mac_app_support = h.join("Library/Application Support");
            cfg.kilo_roots
                .push(mac_app_support.join("Code/User/globalStorage/kilocode.kilo-code/tasks"));
            cfg.kilo_roots
                .push(mac_app_support.join("Cursor/User/globalStorage/kilocode.kilo-code/tasks"));
        }

        cfg
    }

    #[must_use]
    pub fn empty() -> Self {
        Self {
            home_dir: None,
            xdg_data_dir: None,
            xdg_config_dir: None,
            claude_roots: Vec::new(),
            codex_roots: Vec::new(),
            agy_roots: Vec::new(),
            pi_roots: Vec::new(),
            omp_roots: Vec::new(),
            opencode_roots: Vec::new(),
            hermes_roots: Vec::new(),
            dsh_roots: Vec::new(),
            kilo_roots: Vec::new(),
            openclaw_roots: Vec::new(),
            enabled_agents: None,
            max_files_per_agent: DEFAULT_MAX_FILES_PER_AGENT,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_zstd_decoded_bytes: DEFAULT_MAX_ZSTD_DECODED_BYTES,
            max_sqlite_bytes: DEFAULT_MAX_SQLITE_BYTES,
            now_unix_ms: None,
        }
    }

    #[must_use]
    pub fn allows(&self, agent: AgentId) -> bool {
        match &self.enabled_agents {
            Some(list) => list.contains(&agent),
            None => true,
        }
    }
}

impl Default for ScanConfig {
    fn default() -> Self {
        Self::from_environment()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionOptions {
    pub now_ms: i64,
    pub tz_offset_minutes: i32,
    pub window_days: Option<u32>,
    pub agent_filter: Option<AgentId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyPoint {
    pub date: String,
    pub day_index: i64,
    pub tokens: TokenCounts,
    pub unpriced_tokens: u64,
    pub api_value_micros: u64,
    pub turn_count: u32,
    pub active_seconds: u32,
    pub intensity: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSplit {
    pub agent: AgentId,
    pub title: String,
    pub tokens: TokenCounts,
    pub unpriced_tokens: u64,
    pub api_value_micros: u64,
    pub cache_hit_bps: u32,
    pub turn_count: u32,
    pub share_bps: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSplit {
    pub model: String,
    pub primary_agent: AgentId,
    pub tokens: TokenCounts,
    pub unpriced_tokens: u64,
    pub api_value_micros: u64,
    pub cache_hit_bps: u32,
    pub turn_count: u32,
    pub share_bps: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerSummary {
    pub api_value_micros: u64,
    pub tokens: TokenCounts,
    pub unpriced_tokens: u64,
    pub cache_hit_bps: u32,
    pub turn_count: u64,
    pub active_days: u32,
    pub window_days: u32,
    pub current_streak_days: u32,
    pub longest_streak_days: u32,
    pub active_seconds: u64,
    pub peak_day_date: Option<String>,
    pub peak_day_micros: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerProjection {
    pub summary: LedgerSummary,
    pub daily: Vec<DailyPoint>,
    pub voiceprint_24x30: Vec<Vec<u8>>,
    pub agents: Vec<AgentSplit>,
    pub models: Vec<ModelSplit>,
}

impl LedgerProjection {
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
