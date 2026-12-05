use super::{Anchored, Expected, Fixture, Planted, Undecodable};
use crate::support::{hour_utc, push_bytes_field, push_varint_field, write_db, DAY_1_NOON_SECS};
use frog_token_usage_core::{AgentId, ScanConfig};
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::path::Path;

pub const FIXTURE: Fixture = Fixture {
    agent: AgentId::Agy,
    store,
    expected: Expected {
        files: 2,
        events: 1,
        tokens: 3_600,
        duplicates: 1,
    },
    planted,
    undecodable: Some(undecodable),
    untimestamped: Some(untimestamped),
};

const CONVERSATION_SQL: &str = r#"
    CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY (idx));
    INSERT INTO gen_metadata VALUES (1, '{"responseModel":"gemini-2.5-pro","timestamp":1796212800,"usage":{"inputTokens":3000,"outputTokens":600,"responseId":"agy_shared_1"}}');
"#;

fn store(root: &Path, cfg: &mut ScanConfig) {
    let day_2_noon = DAY_1_NOON_SECS + 86_400;
    write_db(&root.join("agy-cli/conv1.db"), CONVERSATION_SQL, day_2_noon);
    write_db(
        &root.join("agy-ide/conv1.db"),
        CONVERSATION_SQL,
        day_2_noon + 5,
    );
    cfg.add_root(AgentId::Agy, root.join("agy-cli"));
    cfg.add_root(AgentId::Agy, root.join("agy-ide"));
}

fn planted_generation(p: &Planted, response_id: &str) -> Vec<u8> {
    let mut usage = Vec::new();
    push_varint_field(&mut usage, 2, 300);
    push_varint_field(&mut usage, 3, 30);
    push_bytes_field(&mut usage, 11, response_id.as_bytes());
    let mut chat_model = Vec::new();
    push_bytes_field(&mut chat_model, 4, &usage);
    push_bytes_field(&mut chat_model, 17, p.text.as_bytes());
    push_bytes_field(&mut chat_model, 19, p.model.as_bytes());
    push_bytes_field(&mut chat_model, 20, p.text.as_bytes());
    push_bytes_field(&mut chat_model, 21, p.text.as_bytes());
    let mut generation = Vec::new();
    push_bytes_field(&mut generation, 1, &chat_model);
    push_bytes_field(&mut generation, 8, p.text.as_bytes());
    generation
}

fn planted_step(response_id: &str) -> Vec<u8> {
    let mut ts = Vec::new();
    push_varint_field(&mut ts, 1, 1_796_212_800);
    let mut usage = Vec::new();
    push_bytes_field(&mut usage, 11, response_id.as_bytes());
    let mut meta = Vec::new();
    push_bytes_field(&mut meta, 1, &ts);
    push_bytes_field(&mut meta, 9, &usage);
    meta
}

fn planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    let name = p.name;
    let dir = root.join("agy");
    fs::create_dir_all(&dir).unwrap();
    let db = Connection::open(dir.join(format!("{name}.db"))).unwrap();
    db.execute_batch(
        "
        CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0, metadata blob, step_payload blob, PRIMARY KEY (idx));
        CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY (idx));
        CREATE TABLE trajectory_metadata_blob (id text DEFAULT 'main', data blob, PRIMARY KEY (id));
        ",
    )
    .unwrap();
    let mut trajectory = Vec::new();
    push_bytes_field(&mut trajectory, 1, p.text.as_bytes());
    push_bytes_field(&mut trajectory, 3, p.text.as_bytes());
    db.execute(
        "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
        [trajectory],
    )
    .unwrap();
    db.execute(
        "INSERT INTO gen_metadata VALUES (1, ?1)",
        [planted_generation(p, &p.id(8))],
    )
    .unwrap();
    db.execute(
        "INSERT INTO steps VALUES (2, 15, ?1, ?2)",
        (planted_step(&p.id(8)), p.text.as_bytes()),
    )
    .unwrap();
    fs::write(
        dir.join(format!("{name}.json")),
        json!({
            "createdAt": "2026-12-02T09:00:00Z",
            "title": p.text,
            "steps": [{"responseModel": p.model, "responseId": p.id(9), "text": p.text, "usage": {"inputTokens": 30, "outputTokens": 3}}],
        })
        .to_string(),
    )
    .unwrap();
    cfg.add_root(AgentId::Agy, dir);
    2
}

fn undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    let db = root.join("agy/conv.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            r#"
            CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY (idx));
            INSERT INTO gen_metadata VALUES (1, '{"responseModel":"gemini-3-pro","usage":{"inputTokens":3000,');
            "#,
        )
        .unwrap();
    cfg.add_root(AgentId::Agy, root.join("agy"));
    Undecodable {
        invalid_json: 1,
        invalid_utf8: 0,
    }
}

fn untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let mut export = json!({
        "steps": [{"responseModel": "gemini-2.5-pro", "responseId": "agy_r1", "usage": {"inputTokens": 30, "outputTokens": 3}}],
    });
    if anchored {
        export["createdAt"] = json!("2026-12-02T09:00:00Z");
    }
    let dir = root.join("agy");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("export.json"), export.to_string()).unwrap();
    cfg.add_root(AgentId::Agy, dir);
    Anchored {
        hour_utc: hour_utc("2026-12-02T09:00:00Z"),
        tokens: 33,
    }
}
