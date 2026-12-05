//! One parser per agent, registered in one table.
//!
//! An agent is a module in this directory that defines an `AgentSpec`: its
//! id and names, where its store is by default, which files belong to it and
//! the parser that reads one of them. The module is listed once, in the
//! `registry!` call below. Nothing else in the crate names an agent's module.
//!
//! A parser is a function `fn(&Path, &ScanConfig) -> ParsedFile` that reads
//! one file and returns its usage events. `claude.rs` is the smallest JSONL
//! parser and `hermes.rs` the smallest SQLite parser.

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
    AgentDiagnostics, ScanConfig, ScanDiagnostics, ScanError, SkipCounts, SkipReason, UsageRecord,
};
use crate::model_id::dated_model_id;
use crate::store::{ScanBudget, ScanStore};
use crate::util::{
    file_mtime_ms, is_sqlite_path, live_wal_mtime_ms, opaque_id, remove_stale_scratch_dirs,
    scan_jsonl_lines, unix_now_ms, DiscoveredFile, WalkLimits,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

macro_rules! registry {
    ($($(#[$doc:meta])* $variant:ident => $spec:path,)+) => {
        /// The agents whose stores are read.
        ///
        /// It serializes as [`AgentId::slug`]. Nothing that is stored depends
        /// on the order of the variants.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[non_exhaustive]
        pub enum AgentId {
            $($(#[$doc])* $variant,)+
        }

        impl AgentId {
            /// Every agent, in the order a scan reads them.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            pub(crate) const fn spec(self) -> &'static AgentSpec {
                match self {
                    $(Self::$variant => &$spec,)+
                }
            }
        }
    };
}

registry! {
    /// Claude Code.
    Claude => claude::SPEC,
    /// Codex.
    Codex => codex::SPEC,
    /// Antigravity.
    Agy => agy::SPEC,
    /// Pi.
    Pi => pi_family::PI,
    /// Oh My Pi.
    Omp => pi_family::OMP,
    /// OpenCode.
    OpenCode => opencode_family::OPENCODE,
    /// Hermes Agent.
    Hermes => hermes::SPEC,
    /// DeepSeek Harness.
    Dsh => dsh::SPEC,
    /// Kilo Code.
    Kilo => opencode_family::KILO,
    /// OpenClaw.
    OpenClaw => openclaw::SPEC,
}

/// Everything the crate knows about one agent.
pub(crate) struct AgentSpec {
    pub(crate) id: AgentId,
    /// The id in rows, in the scan cache and on the command line: lower-case
    /// ASCII, never changed once released.
    pub(crate) slug: &'static str,
    /// Other spellings [`AgentId::parse_slug`] accepts.
    pub(crate) aliases: &'static [&'static str],
    pub(crate) title: &'static str,
    /// The environment variables `default_roots` may read besides `HOME`.
    pub(crate) env: &'static [&'static str],
    /// The directories and files the agent's store is in by default.
    pub(crate) default_roots: fn(&Env) -> Vec<PathBuf>,
    /// Roots that depend on the rest of the configuration.
    pub(crate) extra_roots: Option<fn(&ScanConfig) -> Vec<PathBuf>>,
    /// The files read below a root, in the words of the README table. Only
    /// the test that compares the README with this table reads it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) files: &'static str,
    pub(crate) is_candidate: fn(&Path) -> bool,
    pub(crate) parse: fn(&Path, &ScanConfig) -> ParsedFile,
}

/// The environment one agent's default roots are built from: `HOME` and the
/// variables its [`AgentSpec::env`] names. Any other variable reads as unset.
pub(crate) struct Env<'a> {
    lookup: &'a dyn Fn(&str) -> Option<OsString>,
    named: &'static [&'static str],
}

const HOME: &str = "HOME";

impl<'a> Env<'a> {
    pub(crate) fn new(
        lookup: &'a dyn Fn(&str) -> Option<OsString>,
        named: &'static [&'static str],
    ) -> Self {
        Self { lookup, named }
    }

    pub(crate) fn dir(&self, variable: &str) -> Option<PathBuf> {
        let is_named = variable == HOME || self.named.contains(&variable);
        debug_assert!(
            is_named,
            "`{variable}` is read but not listed in the agent's `env`"
        );
        if !is_named {
            return None;
        }
        (self.lookup)(variable).map(PathBuf::from)
    }

    pub(crate) fn home(&self) -> Option<PathBuf> {
        self.dir(HOME)
    }

    pub(crate) fn dir_or_home(&self, variable: &str, below_home: &str) -> Option<PathBuf> {
        self.dir(variable)
            .or_else(|| self.home().map(|home| home.join(below_home)))
    }

    pub(crate) fn xdg_data(&self) -> Option<PathBuf> {
        self.dir_or_home("XDG_DATA_HOME", ".local/share")
    }

    pub(crate) fn xdg_config(&self) -> Option<PathBuf> {
        self.dir_or_home("XDG_CONFIG_HOME", ".config")
    }
}

impl AgentId {
    /// The id used in rows, in `--agent` and in the scan cache, for example
    /// `claude`.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        self.spec().slug
    }

    /// The name shown to people, for example `Claude Code`.
    #[must_use]
    pub const fn title(self) -> &'static str {
        self.spec().title
    }

    /// The agent with this slug or one of its other spellings, ignoring case
    /// and surrounding white space.
    #[must_use]
    pub fn parse_slug(raw: &str) -> Option<Self> {
        let wanted = raw.trim().to_ascii_lowercase();
        Self::ALL.iter().copied().find(|agent| {
            let spec = agent.spec();
            spec.slug == wanted || spec.aliases.contains(&wanted.as_str())
        })
    }

    pub(crate) fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|agent| agent.spec().slug == slug)
    }
}

impl Serialize for AgentId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.slug())
    }
}

impl<'de> Deserialize<'de> for AgentId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let slug = String::deserialize(deserializer)?;
        Self::from_slug(&slug)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown agent `{slug}`")))
    }
}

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

pub(crate) fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

pub(crate) fn is_jsonl(path: &Path) -> bool {
    has_ext(path, "jsonl")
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

fn scan_roots(spec: &AgentSpec, config: &ScanConfig) -> Vec<PathBuf> {
    let mut roots = config.roots(spec.id).to_vec();
    if let Some(extra_roots) = spec.extra_roots {
        roots.extend(extra_roots(config));
    }
    roots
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
    spec: &AgentSpec,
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
        parse: spec.parse,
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

    for &agent in AgentId::ALL {
        if !config.allows(agent) {
            continue;
        }
        let spec = agent.spec();
        let roots = scan_roots(spec, config);
        if roots.is_empty() {
            continue;
        }
        let discovery = crate::util::discover_files(
            &roots,
            WalkLimits {
                max_files: config.max_files_per_agent,
                max_file_bytes: config.max_file_bytes,
                max_sqlite_bytes: config.max_sqlite_bytes,
            },
            spec.is_candidate,
        );
        let agent_slot = agents.len();
        agents.push(AgentDiagnostics {
            agent,
            files_scanned: 0,
            files_cached: 0,
            skipped: discovery.skipped,
            agent_reported_value_micros: 0,
        });
        for file in discovery.files {
            let (key, size, mtime_ns) = file_identity(agent, &file.path, &file.metadata);
            if let Some(key) = key {
                if key.dev != 0 && key.ino != 0 && !claimed_inodes.insert((key.dev, key.ino)) {
                    diagnostics.duplicates_dropped =
                        diagnostics.duplicates_dropped.saturating_add(1);
                    continue;
                }
            }
            planned.push(plan_file(
                agent_slot, spec, file, key, size, mtime_ns, now_ms,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn every_registry_entry_is_filed_under_its_own_id_and_no_name_is_taken_twice() {
        let mut names: BTreeSet<&str> = BTreeSet::new();
        for &agent in AgentId::ALL {
            let spec = agent.spec();
            assert_eq!(
                spec.id, agent,
                "`{}` is registered under another variant",
                spec.slug
            );
            assert!(
                !spec.slug.is_empty()
                    && spec
                        .slug
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                "`{}`: a slug is lower-case letters and digits",
                spec.slug
            );
            assert!(!spec.title.is_empty(), "{}", spec.slug);
            for name in std::iter::once(spec.slug).chain(spec.aliases.iter().copied()) {
                assert_eq!(name, name.to_ascii_lowercase(), "{name}");
                assert!(names.insert(name), "`{name}` names two agents");
                assert_eq!(AgentId::parse_slug(name), Some(agent), "{name}");
            }
            assert_eq!(AgentId::from_slug(spec.slug), Some(agent));
            assert_eq!(
                AgentId::parse_slug(&format!("  {}  ", spec.slug.to_ascii_uppercase())),
                Some(agent)
            );
            let json = format!("\"{}\"", spec.slug);
            assert_eq!(serde_json::to_string(&agent).ok(), Some(json.clone()));
            assert_eq!(serde_json::from_str::<AgentId>(&json).ok(), Some(agent));
        }
        assert_eq!(AgentId::parse_slug("no-such-agent"), None);
        assert!(serde_json::from_str::<AgentId>("\"no-such-agent\"").is_err());
    }

    fn roots_under(variables: &[(&str, &str)]) -> BTreeMap<&'static str, Vec<String>> {
        let lookup = |name: &str| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| OsString::from(value))
        };
        let config = ScanConfig::from_lookup(&lookup);
        AgentId::ALL
            .iter()
            .map(|&agent| {
                let roots = config
                    .roots(agent)
                    .iter()
                    .map(|root| root.to_string_lossy().into_owned())
                    .collect();
                (agent.slug(), roots)
            })
            .collect()
    }

    #[test]
    fn default_roots_read_every_variable_the_registry_names_and_no_other() {
        for &agent in AgentId::ALL {
            let spec = agent.spec();
            let read: RefCell<BTreeSet<String>> = RefCell::new(BTreeSet::new());
            let everything_set = |name: &str| {
                read.borrow_mut().insert(name.to_string());
                Some(OsString::from(format!("/set/{name}")))
            };
            assert!(
                !(spec.default_roots)(&Env::new(&everything_set, spec.env)).is_empty(),
                "{}",
                spec.slug
            );
            let nothing_set = |name: &str| {
                read.borrow_mut().insert(name.to_string());
                None
            };
            assert!(
                (spec.default_roots)(&Env::new(&nothing_set, spec.env)).is_empty(),
                "{}: without HOME and its variables there is no default location",
                spec.slug
            );

            let mut read = read.into_inner();
            read.remove(HOME);
            let named: BTreeSet<String> = spec.env.iter().map(|name| name.to_string()).collect();
            assert_eq!(
                read, named,
                "{}: `env` lists a variable `default_roots` never reads",
                spec.slug
            );
        }
    }

    #[test]
    fn default_roots_follow_home_and_each_override() {
        let home_only = roots_under(&[("HOME", "/h")]);
        let expected: &[(&str, &[&str])] = &[
            ("claude", &["/h/.claude/projects"]),
            ("codex", &["/h/.codex/sessions", "/h/.codex/archived_sessions"]),
            (
                "agy",
                &[
                    "/h/.gemini/antigravity-cli/conversations",
                    "/h/.gemini/antigravity/conversations",
                ],
            ),
            ("pi", &["/h/.pi/agent/sessions"]),
            ("omp", &["/h/.omp/agent/sessions"]),
            (
                "opencode",
                &[
                    "/h/.local/share/opencode/opencode.db",
                    "/h/.local/share/opencode/storage/message",
                ],
            ),
            ("hermes", &["/h/.hermes/state.db"]),
            ("dsh", &["/h/.dsh/sessions"]),
            (
                "kilo",
                &[
                    "/h/.local/share/kilo/kilo.db",
                    "/h/.config/Code/User/globalStorage/kilocode.kilo-code/tasks",
                    "/h/.config/Cursor/User/globalStorage/kilocode.kilo-code/tasks",
                    "/h/Library/Application Support/Code/User/globalStorage/kilocode.kilo-code/tasks",
                    "/h/Library/Application Support/Cursor/User/globalStorage/kilocode.kilo-code/tasks",
                ],
            ),
            ("openclaw", &["/h/.openclaw/agents"]),
        ];
        for &(slug, roots) in expected {
            assert_eq!(home_only[slug], roots, "{slug}");
        }

        let moved = roots_under(&[
            ("HOME", "/h"),
            ("CLAUDE_CONFIG_DIR", "/c"),
            ("CODEX_HOME", "/x"),
            ("PI_CODING_AGENT_DIR", "/p/agent"),
            ("OPENCODE_DATA_DIR", "/o"),
            ("HERMES_HOME", "/m"),
            ("DSH_HOME", "/d"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_CONFIG_HOME", "/config"),
        ]);
        let expected: &[(&str, &[&str])] = &[
            ("claude", &["/c/projects"]),
            ("codex", &["/x/sessions", "/x/archived_sessions"]),
            ("pi", &["/h/.pi/agent/sessions", "/p/agent/sessions"]),
            ("omp", &["/h/.omp/agent/sessions"]),
            ("opencode", &["/o/opencode.db", "/o/storage/message"]),
            ("hermes", &["/m/state.db"]),
            ("dsh", &["/d/sessions"]),
            (
                "kilo",
                &[
                    "/data/kilo/kilo.db",
                    "/config/Code/User/globalStorage/kilocode.kilo-code/tasks",
                    "/config/Cursor/User/globalStorage/kilocode.kilo-code/tasks",
                    "/h/Library/Application Support/Code/User/globalStorage/kilocode.kilo-code/tasks",
                    "/h/Library/Application Support/Cursor/User/globalStorage/kilocode.kilo-code/tasks",
                ],
            ),
        ];
        for &(slug, roots) in expected {
            assert_eq!(moved[slug], roots, "{slug}");
        }

        let omp_override = roots_under(&[("HOME", "/h"), ("PI_CODING_AGENT_DIR", "/h/.omp/agent")]);
        assert_eq!(omp_override["pi"], ["/h/.pi/agent/sessions"]);
        assert_eq!(
            omp_override["omp"],
            ["/h/.omp/agent/sessions"],
            "a directory that is already a root is not added twice"
        );
        let other_omp = roots_under(&[("HOME", "/h"), ("PI_CODING_AGENT_DIR", "/w/.omp/agent")]);
        assert_eq!(
            other_omp["omp"],
            ["/h/.omp/agent/sessions", "/w/.omp/agent/sessions"]
        );
        let data_home = roots_under(&[("HOME", "/h"), ("XDG_DATA_HOME", "/data")]);
        assert_eq!(
            data_home["opencode"],
            [
                "/data/opencode/opencode.db",
                "/data/opencode/storage/message"
            ]
        );
    }

    const README_HEADING: &str = "## What it reads";
    const BLESS_ENV: &str = "FROG_TOKEN_USAGE_BLESS";

    fn readme_table() -> String {
        let home_is_tilde = |name: &str| (name == HOME).then(|| OsString::from("~"));
        let mut table = String::from(
            "| Id | Agent | Default location | Override |\n| --- | --- | --- | --- |\n",
        );
        for &agent in AgentId::ALL {
            let spec = agent.spec();
            let roots: Vec<String> = (spec.default_roots)(&Env::new(&home_is_tilde, spec.env))
                .iter()
                .map(|root| format!("`{}`", root.display()))
                .collect();
            let mut location = roots.join(", ");
            if !spec.files.is_empty() {
                location.push_str(&format!(" ({})", spec.files));
            }
            let overrides: Vec<String> = spec.env.iter().map(|name| format!("`{name}`")).collect();
            let overrides = if overrides.is_empty() {
                "none".to_string()
            } else {
                overrides.join(", ")
            };
            table.push_str(&format!(
                "| `{}` | {} | {location} | {overrides} |\n",
                spec.slug, spec.title
            ));
        }
        table
    }

    #[test]
    fn readme_table_of_what_is_read_is_the_registry() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
        let readme = std::fs::read_to_string(&path).unwrap_or_default();
        let section = readme.find(README_HEADING);
        assert!(section.is_some(), "README.md has no `{README_HEADING}`");
        let section = section.unwrap_or_default();
        let table_start = readme[section..].find("\n|").map(|at| section + at + 1);
        assert!(table_start.is_some(), "no table under `{README_HEADING}`");
        let table_start = table_start.unwrap_or_default();
        let table_len: usize = readme[table_start..]
            .split_inclusive('\n')
            .take_while(|line| line.starts_with('|'))
            .map(str::len)
            .sum();
        let table_end = table_start + table_len;

        let expected = readme_table();
        if std::env::var_os(BLESS_ENV).is_some() {
            let blessed = format!(
                "{}{expected}{}",
                &readme[..table_start],
                &readme[table_end..]
            );
            assert!(std::fs::write(&path, blessed).is_ok());
            return;
        }
        assert!(
            readme[table_start..table_end] == expected,
            "the table under `{README_HEADING}` in README.md is not what the registry says; rerun with {BLESS_ENV}=1 or replace it with:\n{expected}"
        );
    }
}
