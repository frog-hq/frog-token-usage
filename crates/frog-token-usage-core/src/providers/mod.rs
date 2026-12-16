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

mod agy;
mod claude;
mod codex;
mod dsh;
mod hermes;
mod openclaw;
mod opencode_family;
mod pi_family;

use crate::cursor::{file_identity, CachedFileEntry, FileCacheKey, PARSER_CACHE_SCHEMA};
use crate::model::{
    AgentDiagnostics, ScanConfig, ScanDiagnostics, SkipCounts, SkipReason, UsageRecord,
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
            /// Every agent, in the order a scan reads them and sorts rows of
            /// the same hour.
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
    /// Which of the agent's files hold every session instead of one:
    /// [`no_file`] for an agent that writes one file per session. It decides
    /// [`AgentDiagnostics::recountable_from_hour`]. A file that is one of
    /// many, a database per conversation included, is not such a store.
    pub(crate) holds_whole_history: fn(&Path) -> bool,
    pub(crate) parse: fn(&Path, &ScanConfig) -> ParsedFile,
}

/// [`AgentSpec::holds_whole_history`] of an agent that writes one file per
/// session.
pub(crate) fn no_file(_: &Path) -> bool {
    false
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

/// What a parser returns for one file: the usage events it found and a count
/// of everything it dropped.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedFile {
    pub(crate) records: Vec<UsageRecord>,
    pub(crate) skipped: SkipCounts,
}

impl ParsedFile {
    pub(crate) fn skipped_for(reason: SkipReason) -> Self {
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

pub(crate) struct Collection {
    pub(crate) records: Vec<UsageRecord>,
    pub(crate) diagnostics: ScanDiagnostics,
    pub(crate) files_total: u64,
    pub(crate) files_done: u64,
    pub(crate) newest_pending_mtime_ms: Option<i64>,
    pub(crate) live: Vec<FileCacheKey>,
    /// One entry per agent in `diagnostics.agents`.
    pub(crate) history_read: Vec<(AgentId, HistoryRead)>,
}

const HOUR_MS: i64 = 3_600_000;

/// What the files that gave events say about how far back a scan holds an
/// agent's history completely.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct HistoryRead {
    oldest_session_file_ms: Option<i64>,
    has_session_file_without_a_time: bool,
    has_whole_history_store: bool,
}

impl HistoryRead {
    fn add(&mut self, file: &PlannedFile) {
        if file.holds_whole_history {
            self.has_whole_history_store = true;
        } else if file.freshness_ms <= 0 {
            self.has_session_file_without_a_time = true;
        } else {
            self.oldest_session_file_ms = Some(
                self.oldest_session_file_ms
                    .map_or(file.freshness_ms, |oldest| oldest.min(file.freshness_ms)),
            );
        }
    }

    /// [`AgentDiagnostics::recountable_from_hour`] of a complete scan whose
    /// earliest row of the agent is in `earliest_counted_hour`.
    pub(crate) fn recountable_from_hour(self, earliest_counted_hour: Option<i64>) -> Option<i64> {
        if self.has_session_file_without_a_time {
            return None;
        }
        match self.oldest_session_file_ms {
            Some(oldest) => {
                let begins_within_an_hour = oldest.rem_euclid(HOUR_MS) != 0;
                Some(oldest.div_euclid(HOUR_MS) + i64::from(begins_within_an_hour))
            }
            None if self.has_whole_history_store => earliest_counted_hour,
            None => None,
        }
    }
}

pub(crate) fn push_unique(roots: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !roots.contains(&candidate) {
        roots.push(candidate);
    }
}

/// The stores of the further profiles kept beside an agent's default home:
/// `<home>/<dir_name>-<anything>/<subdir>`, for example
/// `~/.claude-work/projects` beside `~/.claude/projects`. Only a real
/// directory holding a real `subdir` is a profile; a symbolic link is not
/// followed, so a link to someone else's store is not read.
pub(crate) fn sibling_profile_roots(home: &Path, dir_name: &str, subdirs: &[&str]) -> Vec<PathBuf> {
    let is_real_dir = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    let Ok(entries) = std::fs::read_dir(home) else {
        return Vec::new();
    };
    let prefix = format!("{dir_name}-");
    let mut profiles: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.len() > prefix.len() && name.starts_with(&prefix))
        })
        .map(|entry| entry.path())
        .filter(|path| is_real_dir(path))
        .collect();
    profiles.sort();
    let mut roots = Vec::new();
    for profile in profiles {
        for subdir in subdirs {
            let candidate = profile.join(subdir);
            if is_real_dir(&candidate) {
                push_unique(&mut roots, candidate);
            }
        }
    }
    roots
}

fn scan_roots(spec: &AgentSpec, config: &ScanConfig) -> Vec<PathBuf> {
    let mut roots = config.roots(spec.id).to_vec();
    if let Some(extra_roots) = spec.extra_roots {
        for root in extra_roots(config) {
            push_unique(&mut roots, root);
        }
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
    holds_whole_history: bool,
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
        holds_whole_history: (spec.holds_whole_history)(&file.path),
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
        if let Some(copies) = &mut rec.restamped_copies {
            copies.forked_from = copies
                .forked_from
                .take()
                .map(|session| opaque_id("session", &session));
        }
        rec.model = dated_model_id(&rec.model);
    }
    parsed
}

pub(crate) fn collect(
    config: &ScanConfig,
    store: &mut dyn ScanStore,
    budget: ScanBudget,
) -> Collection {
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
        let mut found = AgentDiagnostics::new(agent);
        found.skipped = discovery.skipped;
        agents.push(found);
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
    let mut history_read: Vec<(AgentId, HistoryRead)> = agents
        .iter()
        .map(|agent| (agent.agent, HistoryRead::default()))
        .collect();
    for (file, outcome) in planned.iter().zip(outcomes) {
        let agent = &mut agents[file.agent_slot];
        let file_records = match outcome {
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
                cached.records
            }
            Outcome::Parsed(parsed) => {
                if parsed.skipped.whole_files() == 0 {
                    agent.files_scanned = agent.files_scanned.saturating_add(1);
                }
                agent.skipped.merge(&parsed.skipped);
                parsed.records
            }
        };
        if !file_records.is_empty() {
            history_read[file.agent_slot].1.add(file);
        }
        records.extend(file_records);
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

    Collection {
        records,
        diagnostics,
        files_total: planned.len() as u64,
        files_done,
        newest_pending_mtime_ms,
        live: planned.iter().filter_map(|file| file.key).collect(),
        history_read,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeSet;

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
    fn every_override_variable_puts_a_root_below_its_directory_and_loses_none() {
        for &agent in AgentId::ALL {
            let spec = agent.spec();
            let home_only = |name: &str| (name == HOME).then(|| OsString::from("/h"));
            let defaults = (spec.default_roots)(&Env::new(&home_only, spec.env));
            assert!(
                defaults.iter().all(|root| root.starts_with("/h")),
                "{}: without overrides every default root is below HOME",
                spec.slug
            );
            for &variable in spec.env {
                let named_after_the_agent = PathBuf::from(format!("/over/.{}", spec.slug));
                let overridden = |name: &str| match name {
                    HOME => Some(OsString::from("/h")),
                    name if name == variable => Some(named_after_the_agent.clone().into()),
                    _ => None,
                };
                let roots = (spec.default_roots)(&Env::new(&overridden, spec.env));
                assert!(
                    roots
                        .iter()
                        .any(|root| root.starts_with(&named_after_the_agent)),
                    "{}: {variable} is set and no root is below it: {roots:?}",
                    spec.slug
                );
                assert!(
                    roots.len() >= defaults.len(),
                    "{}: {variable} drops a root: {roots:?} instead of {defaults:?}",
                    spec.slug
                );
                assert!(
                    roots
                        .iter()
                        .all(|root| root.starts_with("/h")
                            || root.starts_with(&named_after_the_agent)),
                    "{}: {variable} produced a root outside HOME and itself: {roots:?}",
                    spec.slug
                );
            }
        }
    }

    #[test]
    fn further_home_is_read_where_the_override_variable_would_put_the_store() {
        let tmp = tempfile::TempDir::new();
        assert!(tmp.is_ok());
        let Ok(tmp) = tmp else {
            return;
        };
        for &agent in AgentId::ALL {
            let spec = agent.spec();
            let home = tmp.path().join(format!("home/.{}", spec.slug));
            let mut config = ScanConfig::empty();
            config.add_home(agent, &home);
            assert_eq!(
                config.roots(agent),
                std::slice::from_ref(&home),
                "{}: a directory that holds no default location is a root itself",
                spec.slug
            );

            let Some(&variable) = spec.env.first() else {
                continue;
            };
            let overridden = |name: &str| (name == variable).then(|| home.clone().into());
            let below_home = (spec.default_roots)(&Env::new(&overridden, spec.env));
            if below_home.is_empty() {
                continue;
            }
            assert!(
                below_home.iter().all(|root| root.starts_with(&home)),
                "{}: {below_home:?}",
                spec.slug
            );
            let last = &below_home[below_home.len() - 1];
            assert!(std::fs::create_dir_all(last).is_ok());
            let mut config = ScanConfig::empty();
            config.add_home(agent, &home);
            assert_eq!(
                config.roots(agent),
                below_home,
                "{}: one default location exists below the home, so the home is not walked",
                spec.slug
            );
        }

        let roots_of = |agent: AgentId, home: &str, existing: &str| {
            let home = tmp.path().join(home);
            assert!(std::fs::create_dir_all(home.join(existing)).is_ok());
            let mut config = ScanConfig::empty();
            config.add_home(agent, &home);
            config
                .roots(agent)
                .iter()
                .map(|root| root.strip_prefix(&home).map(Path::to_path_buf).ok())
                .collect::<Vec<_>>()
        };
        let below = |paths: &[&str]| -> Vec<Option<PathBuf>> {
            paths.iter().map(|path| Some(PathBuf::from(path))).collect()
        };
        assert_eq!(
            roots_of(AgentId::Codex, "work/.codex", "sessions"),
            below(&["sessions", "archived_sessions"])
        );
        assert_eq!(
            roots_of(AgentId::Claude, "work/.claude", "projects"),
            below(&["projects"])
        );
        assert_eq!(
            roots_of(AgentId::Codex, "work/.codex/sessions", "2026/12"),
            below(&[""]),
            "a directory of sessions is read as it is"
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
            let staged = path.with_extension("md.blessing");
            assert!(std::fs::write(&staged, blessed).is_ok());
            assert!(std::fs::rename(&staged, &path).is_ok());
            return;
        }
        assert!(
            readme[table_start..table_end] == expected,
            "the table under `{README_HEADING}` in README.md is not what the registry says; rerun with {BLESS_ENV}=1 or replace it with:\n{expected}"
        );
    }

    #[test]
    fn sibling_profile_directories_and_overrides_union_without_double_counting() {
        let tmp = tempfile::TempDir::new();
        assert!(tmp.is_ok());
        let Ok(tmp) = tmp else {
            return;
        };
        let home = tmp.path();
        let claude_default = home.join(".claude/projects/p1");
        let claude_sub = home.join(".claude-sub2api/projects/p2");
        let claude_env = home.join("custom-claude/projects/p3");
        let codex_default = home.join(".codex/sessions/2026/08");
        let codex_sub = home.join(".codex-sub2api/sessions/2026/09");
        for dir in [
            &claude_default,
            &claude_sub,
            &claude_env,
            &codex_default,
            &codex_sub,
        ] {
            assert!(std::fs::create_dir_all(dir).is_ok());
        }
        assert!(std::fs::write(
            claude_default.join("a.jsonl"),
            r#"{"timestamp":"2026-08-10T10:00:00Z","sessionId":"s1","uuid":"u1","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":20}}}
"#,
        )
        .is_ok());
        assert!(std::fs::write(
            claude_sub.join("b.jsonl"),
            r#"{"timestamp":"2026-09-12T10:00:00Z","sessionId":"s2","uuid":"u2","message":{"id":"m2","model":"claude-sonnet-4-6","usage":{"input_tokens":300,"output_tokens":40}}}
"#,
        )
        .is_ok());
        assert!(std::fs::write(
            claude_env.join("c.jsonl"),
            r#"{"timestamp":"2026-10-14T10:00:00Z","sessionId":"s3","uuid":"u3","message":{"id":"m3","model":"claude-sonnet-4-6","usage":{"input_tokens":500,"output_tokens":60}}}
"#,
        )
        .is_ok());
        assert!(
            std::fs::hard_link(claude_sub.join("b.jsonl"), claude_env.join("b-dup.jsonl")).is_ok()
        );
        assert!(std::fs::write(
            codex_default.join("r1.jsonl"),
            r#"{"timestamp":"2026-08-11T12:00:00Z","type":"session_meta","payload":{"id":"cx1"}}
{"timestamp":"2026-08-11T12:00:01Z","type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"2026-08-11T12:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"cached_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":0}}}}
"#,
        )
        .is_ok());
        assert!(std::fs::write(
            codex_sub.join("r2.jsonl"),
            r#"{"timestamp":"2026-09-15T12:00:00Z","type":"session_meta","payload":{"id":"cx2"}}
{"timestamp":"2026-09-15T12:00:01Z","type":"turn_context","payload":{"model":"gpt-5.4"}}
{"timestamp":"2026-09-15T12:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":400,"cached_input_tokens":0,"output_tokens":80,"reasoning_output_tokens":0}}}}
"#,
        )
        .is_ok());

        let env_dir = home.join("custom-claude");
        let lookup = |name: &str| match name {
            HOME => Some(home.as_os_str().to_os_string()),
            "CLAUDE_CONFIG_DIR" => Some(env_dir.as_os_str().to_os_string()),
            _ => None,
        };
        let mut config = ScanConfig::from_lookup(&lookup);
        config.now_unix_ms = Some(1_800_000_000_000);
        let output = crate::scan(&config);
        assert!(output.is_ok());
        let Ok(output) = output else {
            return;
        };
        let claude_input: u64 = output
            .hourly
            .iter()
            .filter(|row| row.agent == AgentId::Claude)
            .map(|row| row.tokens.input)
            .sum();
        let codex_input: u64 = output
            .hourly
            .iter()
            .filter(|row| row.agent == AgentId::Codex)
            .map(|row| row.tokens.input)
            .sum();
        assert_eq!(claude_input, 900);
        assert_eq!(codex_input, 600);
        assert_eq!(output.diagnostics.duplicates_dropped, 1);
    }

    #[test]
    fn profiles_are_found_beside_the_home_directory_only_and_never_through_a_link() {
        let tmp = tempfile::TempDir::new();
        assert!(tmp.is_ok());
        let Ok(tmp) = tmp else {
            return;
        };
        let home = tmp.path().join("home");
        let elsewhere = tmp.path().join("elsewhere");
        for dir in [
            home.join(".claude/projects"),
            home.join(".claude-work/projects"),
            home.join(".claude-notes"),
            home.join(".codex-work/sessions"),
            home.join(".pi-work/agent/sessions"),
            home.join(".omp-work/agent/sessions"),
            elsewhere.join("other-user/projects"),
            elsewhere.join("other-store"),
            elsewhere.join(".codex/sessions"),
            elsewhere.join(".codex-other/sessions"),
        ] {
            assert!(std::fs::create_dir_all(dir).is_ok());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            assert!(symlink(elsewhere.join("other-user"), home.join(".claude-linked")).is_ok());
            assert!(std::fs::create_dir_all(home.join(".claude-half")).is_ok());
            assert!(symlink(
                elsewhere.join("other-store"),
                home.join(".claude-half/projects")
            )
            .is_ok());
        }

        let lookup = |name: &str| (name == HOME).then(|| home.as_os_str().to_os_string());
        let found = ScanConfig::from_lookup(&lookup);
        assert_eq!(
            found.roots(AgentId::Claude),
            [
                home.join(".claude/projects"),
                home.join(".config/claude/projects"),
                home.join(".claude-work/projects"),
            ],
            "a profile is a real directory with a real store; `.claude-notes` has none and the links are not followed"
        );
        assert_eq!(
            found.roots(AgentId::Codex),
            [
                home.join(".codex/sessions"),
                home.join(".codex/archived_sessions"),
                home.join(".codex-work/sessions"),
            ]
        );
        assert_eq!(
            found.roots(AgentId::Pi),
            [
                home.join(".pi/agent/sessions"),
                home.join(".pi-work/agent/sessions"),
            ]
        );
        assert_eq!(
            found.roots(AgentId::Omp),
            [
                home.join(".omp/agent/sessions"),
                home.join(".omp-work/agent/sessions"),
            ]
        );

        let mut named = ScanConfig::empty();
        named.add_home(AgentId::Codex, elsewhere.join(".codex"));
        assert_eq!(
            scan_roots(AgentId::Codex.spec(), &named),
            [
                elsewhere.join(".codex/sessions"),
                elsewhere.join(".codex/archived_sessions"),
            ],
            "a home named with `--root` reads that home, not the profiles beside it"
        );
    }
}
