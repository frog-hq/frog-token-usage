use super::{Anchored, Expected, Fixture, Planted};
use crate::support::{hour_utc, write_db, DAY_1_NOON_SECS};
use frog_token_usage_core::{AgentId, ScanConfig};
use rusqlite::Connection;
use std::fs;
use std::path::Path;

pub const FIXTURE: Fixture = Fixture {
    agent: AgentId::Hermes,
    store,
    expected: Expected {
        files: 1,
        events: 2,
        tokens: 1_440,
        duplicates: 0,
    },
    planted,
    undecodable: None,
    untimestamped: Some(untimestamped),
};

const SESSIONS_TABLE: &str = "CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, started_at REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);";

fn store(root: &Path, cfg: &mut ScanConfig) {
    write_db(
        &root.join("hermes/state.db"),
        &format!(
            "{SESSIONS_TABLE}
             INSERT INTO sessions VALUES ('hm_s1', 'kimi-k2.5', 1796205600.5, 300, 90, 0, 0, 0, 0, 0);
             INSERT INTO sessions VALUES ('hm_s2', 'model-without-a-rate', 1796209200.0, 1000, 50, 0, 0, 0, 0.125, 0);"
        ),
        DAY_1_NOON_SECS + 86_400,
    );
    cfg.add_root(AgentId::Hermes, root.join("hermes/state.db"));
}

fn planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    let dir = root.join("hermes");
    fs::create_dir_all(&dir).unwrap();
    let conn = Connection::open(dir.join("state.db")).unwrap();
    conn.execute_batch(
        "
        CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, title TEXT, system_prompt TEXT, cwd TEXT, started_at REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
        CREATE TABLE session_model_usage (session_id TEXT, model TEXT, billing_provider TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
        ",
    )
    .unwrap();
    for session in [p.id(50), p.id(51)] {
        conn.execute(
            "INSERT INTO sessions VALUES (?1, ?2, ?3, ?3, ?3, 1796205600.5, 300, 90, 0, 0, 0, 0, 0.01)",
            (session, &p.model, &p.text),
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO session_model_usage VALUES (?1, ?2, ?3, 2000, 500, 8000, 0, 100, 0.0, 0.02)",
        (p.id(50), &p.model, &p.text),
    )
    .unwrap();
    cfg.add_root(AgentId::Hermes, dir);
    2
}

fn untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let started_at = if anchored { "1796205600.5" } else { "NULL" };
    let dir = root.join("hermes");
    fs::create_dir_all(&dir).unwrap();
    Connection::open(dir.join("state.db"))
        .unwrap()
        .execute_batch(&format!(
            "{SESSIONS_TABLE}
             INSERT INTO sessions VALUES ('hm_s1', 'kimi-k2.5', {started_at}, 300, 90, 0, 0, 0, 0, 0);"
        ))
        .unwrap();
    cfg.add_root(AgentId::Hermes, dir);
    Anchored {
        hour_utc: hour_utc("2026-12-02T10:00:00Z"),
        tokens: 390,
    }
}
