mod agy;
mod claude;
mod codex;
mod dsh;
mod hermes;
mod openclaw;
mod opencode_family;
mod pi_family;

use frog_token_usage_core::{AgentId, ScanConfig};
use rusqlite::Connection;
use std::fs;
use std::path::Path;

/// One per agent in the registry. The tests in `tests/every_agent.rs` and the
/// golden scan run every entry; none of them names an agent.
const FIXTURES: &[&Fixture] = &[
    &claude::FIXTURE,
    &codex::FIXTURE,
    &agy::FIXTURE,
    &pi_family::PI,
    &pi_family::OMP,
    &opencode_family::OPENCODE,
    &hermes::FIXTURE,
    &dsh::FIXTURE,
    &opencode_family::KILO,
    &openclaw::FIXTURE,
];

/// Synthetic stores of one agent. Every builder writes below `root` and adds
/// the roots it wrote to `cfg`.
pub struct Fixture {
    pub agent: AgentId,
    /// A small store in the agent's real layout. Together the stores of all
    /// fixtures are the tree behind `tests/fixtures/golden-scan.json`.
    pub store: fn(root: &Path, cfg: &mut ScanConfig),
    /// What a scan of that tree reports for this agent.
    pub expected: Expected,
    /// A store with `planted.text` in every free-text field the format has
    /// (prompts, titles, paths, tool arguments), `planted.model` in its model
    /// fields and `planted.id(n)` as its identifiers. A format without free
    /// text plants the model and the identifiers only. Returns the number of
    /// usage events written.
    pub planted: fn(root: &Path, planted: &Planted, cfg: &mut ScanConfig) -> u64,
    /// A store whose usage lines or rows cannot be decoded, next to a line
    /// that is not usage and must not be counted. `None` for a store that
    /// holds no text a parser has to decode.
    pub undecodable: Option<fn(root: &Path, cfg: &mut ScanConfig) -> Undecodable>,
    /// A store with a usage event that carries no timestamp of its own. With
    /// `anchored` the file or session gives a time before it; without, nothing
    /// in the store does. `None` where another test covers it.
    pub untimestamped: Option<fn(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored>,
}

pub struct Expected {
    /// Files read, after files found a second time were dropped.
    pub files: u64,
    /// Events counted, after deduplication.
    pub events: u64,
    pub tokens: u64,
    /// Events and files this store adds to `duplicates_dropped`.
    pub duplicates: u64,
}

pub struct Undecodable {
    pub invalid_json: u64,
    pub invalid_utf8: u64,
}

/// The one row the anchored store produces.
pub struct Anchored {
    pub hour_utc: i64,
    pub tokens: u64,
}

pub struct Planted {
    pub model: String,
    pub id_seed: String,
    pub text: String,
    pub name: &'static str,
}

impl Planted {
    pub fn id(&self, n: u32) -> String {
        format!("{}-{n}", self.id_seed)
    }

    /// Prose that mentions the markers parsers look for before they decode
    /// a line.
    pub fn prose_naming_usage_markers(&self) -> String {
        format!(
            "{} \"usage\" \"token_count\" \"session\" \"world_state\" \"thread_settings_applied\"",
            self.text
        )
    }
}

pub const NOT_A_USAGE_LINE: &str = r#"{"type":"note","text":"cut short"#;

pub fn all() -> Vec<&'static Fixture> {
    let fixtures: Vec<&'static Fixture> = AgentId::ALL
        .iter()
        .map(|&agent| {
            let fixture = FIXTURES.iter().copied().find(|f| f.agent == agent);
            assert!(
                fixture.is_some(),
                "agent `{}` is in the registry but has no fixture: write tests/support/fixtures/<module>.rs for it and list it in FIXTURES in tests/support/fixtures/mod.rs",
                agent.slug()
            );
            fixture.unwrap()
        })
        .collect();
    assert_eq!(
        FIXTURES.len(),
        fixtures.len(),
        "FIXTURES in tests/support/fixtures/mod.rs lists a fixture twice, or two fixtures name the same agent"
    );
    fixtures
}

pub fn message_table_sql(id: &str, model: &str, created_ms: u64) -> String {
    format!(
        r#"
        CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
        INSERT INTO message VALUES ('{id}', 's-{id}', '{{"id":"{id}","role":"assistant","modelID":"{model}","tokens":{{"input":1200,"output":350,"reasoning":50,"cache":{{"read":6000,"write":200}}}},"time":{{"created":{created_ms}}}}}');
        "#
    )
}

pub fn planted_message_db(path: &Path, planted: &Planted, first_id: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL)",
        [],
    )
    .unwrap();
    let data = serde_json::json!({
        "id": planted.id(first_id),
        "sessionID": planted.id(first_id + 1),
        "role": "assistant",
        "modelID": planted.model,
        "providerID": planted.text,
        "system": planted.text,
        "path": {"cwd": planted.text, "root": planted.text},
        "tokens": {"input": 70, "output": 7},
        "time": {"created": 1_796_216_400_000u64},
    });
    conn.execute(
        "INSERT INTO message VALUES (?1, ?2, ?3)",
        (
            planted.id(first_id),
            planted.id(first_id + 1),
            data.to_string(),
        ),
    )
    .unwrap();
}
