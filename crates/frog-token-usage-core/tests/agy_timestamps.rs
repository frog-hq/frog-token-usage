#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::{scan, AgentId, HourlyRollup, ScanConfig};
use rusqlite::Connection;
use std::path::Path;
use tempfile::TempDir;

const SESSION_CREATED_S: u64 = 1_796_205_600;
const HOUR_S: u64 = 3_600;

fn varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        buf.push(b);
        if v == 0 {
            break;
        }
    }
}

fn bytes_field(buf: &mut Vec<u8>, field_no: u64, payload: &[u8]) {
    varint(buf, (field_no << 3) | 2);
    varint(buf, payload.len() as u64);
    buf.extend_from_slice(payload);
}

fn varint_field(buf: &mut Vec<u8>, field_no: u64, val: u64) {
    varint(buf, field_no << 3);
    varint(buf, val);
}

fn timestamp(secs: u64) -> Vec<u8> {
    let mut ts = Vec::new();
    varint_field(&mut ts, 1, secs);
    varint_field(&mut ts, 2, 969_126_679);
    ts
}

fn usage(input: u64, output: u64, response_id: Option<&str>) -> Vec<u8> {
    let mut usage = Vec::new();
    varint_field(&mut usage, 1, 1_427);
    varint_field(&mut usage, 2, input);
    varint_field(&mut usage, 3, output);
    if let Some(rid) = response_id {
        bytes_field(&mut usage, 11, rid.as_bytes());
    }
    usage
}

fn current_layout_generation(input: u64, output: u64, response_id: Option<&str>) -> Vec<u8> {
    let mut limits = Vec::new();
    varint_field(&mut limits, 1, 21_211);
    varint_field(&mut limits, 4, 512_000);
    let mut field9 = Vec::new();
    varint_field(&mut field9, 2, u64::MAX);
    bytes_field(&mut field9, 10, &limits);

    let mut chat_model = Vec::new();
    varint_field(&mut chat_model, 3, 1_427);
    bytes_field(&mut chat_model, 4, &usage(input, output, response_id));
    bytes_field(&mut chat_model, 9, &field9);
    bytes_field(&mut chat_model, 19, b"gemini-3-pro");

    let mut root = Vec::new();
    bytes_field(&mut root, 1, &chat_model);
    root
}

fn old_layout_generation(input: u64, output: u64, response_id: &str, secs: u64) -> Vec<u8> {
    let mut field9 = Vec::new();
    bytes_field(&mut field9, 4, &timestamp(secs));

    let mut chat_model = Vec::new();
    bytes_field(&mut chat_model, 4, &usage(input, output, Some(response_id)));
    bytes_field(&mut chat_model, 9, &field9);
    bytes_field(&mut chat_model, 19, b"gemini-3-pro");

    let mut root = Vec::new();
    bytes_field(&mut root, 1, &chat_model);
    root
}

fn planner_step_metadata(
    created_s: u64,
    response_id: Option<&str>,
    generation_index: Option<u64>,
) -> Vec<u8> {
    let mut meta = Vec::new();
    bytes_field(&mut meta, 1, &timestamp(created_s));
    varint_field(&mut meta, 3, 2);
    bytes_field(&mut meta, 6, &timestamp(created_s + 6));
    if let Some(rid) = response_id {
        bytes_field(&mut meta, 9, &usage(1, 1, Some(rid)));
    }
    if let Some(index) = generation_index {
        let mut reference = Vec::new();
        bytes_field(&mut reference, 1, b"00000000-0000-4000-8000-000000000000");
        varint_field(&mut reference, 2, index * 2);
        varint_field(&mut reference, 3, index);
        bytes_field(&mut meta, 20, &reference);
    }
    meta
}

fn create_current_layout_db(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "
        CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0, status integer NOT NULL DEFAULT 0, metadata blob, step_payload blob, PRIMARY KEY (idx));
        CREATE TABLE gen_metadata (idx integer, data blob, size integer NOT NULL DEFAULT 0, PRIMARY KEY (idx));
        CREATE TABLE trajectory_metadata_blob (id text DEFAULT 'main', data blob, PRIMARY KEY (id));
        ",
    )
    .unwrap();
    let mut trajectory = Vec::new();
    bytes_field(&mut trajectory, 2, &timestamp(SESSION_CREATED_S));
    db.execute(
        "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
        [trajectory],
    )
    .unwrap();
    db
}

fn insert_generation(db: &Connection, idx: i64, blob: Vec<u8>) {
    db.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
        (idx, blob),
    )
    .unwrap();
}

fn insert_step(db: &Connection, idx: i64, step_type: i64, metadata: Vec<u8>) {
    db.execute(
        "INSERT INTO steps (idx, step_type, metadata) VALUES (?1, ?2, ?3)",
        (idx, step_type, metadata),
    )
    .unwrap();
}

fn agy_rows(root: &Path) -> Vec<HourlyRollup> {
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Agy, root.to_path_buf());
    scan(&cfg)
        .unwrap()
        .hourly
        .into_iter()
        .filter(|r| r.agent == AgentId::Agy)
        .collect()
}

fn hour_of(secs: u64) -> i64 {
    i64::try_from(secs / HOUR_S).unwrap()
}

#[test]
fn current_layout_generations_land_on_their_own_hours() {
    let tmp = TempDir::new().unwrap();
    let db = create_current_layout_db(&tmp.path().join("session.db"));

    insert_generation(&db, 0, current_layout_generation(0, 0, None));
    insert_generation(&db, 1, current_layout_generation(100, 10, Some("resp-a")));
    insert_generation(&db, 2, current_layout_generation(200, 20, Some("resp-b")));
    insert_generation(&db, 3, current_layout_generation(400, 40, None));
    insert_generation(
        &db,
        4,
        current_layout_generation(800, 80, Some("resp-unmatched")),
    );

    insert_step(
        &db,
        0,
        14,
        planner_step_metadata(SESSION_CREATED_S, None, None),
    );
    insert_step(
        &db,
        2,
        15,
        planner_step_metadata(SESSION_CREATED_S + 2 * HOUR_S, Some("resp-a"), Some(1)),
    );
    insert_step(
        &db,
        3,
        132,
        planner_step_metadata(SESSION_CREATED_S + 9 * HOUR_S, Some("resp-b"), Some(2)),
    );
    insert_step(
        &db,
        4,
        15,
        planner_step_metadata(SESSION_CREATED_S + 5 * HOUR_S, Some("resp-b"), Some(2)),
    );
    insert_step(
        &db,
        6,
        15,
        planner_step_metadata(SESSION_CREATED_S + 7 * HOUR_S, None, Some(3)),
    );
    drop(db);

    let rows = agy_rows(tmp.path());
    let by_hour: Vec<(i64, u64)> = rows
        .iter()
        .map(|r| (r.hour_utc, r.tokens.total()))
        .collect();
    assert_eq!(
        by_hour,
        vec![
            (hour_of(SESSION_CREATED_S), 880),
            (hour_of(SESSION_CREATED_S + 2 * HOUR_S), 110),
            (hour_of(SESSION_CREATED_S + 5 * HOUR_S), 220),
            (hour_of(SESSION_CREATED_S + 7 * HOUR_S), 440),
        ],
        "matched by response id, then by generation index, then the session start"
    );
}

#[test]
fn old_layout_generation_timestamp_still_applies() {
    let tmp = TempDir::new().unwrap();
    let db = create_current_layout_db(&tmp.path().join("old.db"));
    insert_generation(
        &db,
        1,
        old_layout_generation(100, 10, "resp-old", SESSION_CREATED_S + 3 * HOUR_S),
    );
    drop(db);

    let rows = agy_rows(tmp.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].hour_utc, hour_of(SESSION_CREATED_S + 3 * HOUR_S));
}

#[test]
fn database_without_steps_table_falls_back_to_session_start() {
    let tmp = TempDir::new().unwrap();
    let db = create_current_layout_db(&tmp.path().join("nosteps.db"));
    db.execute_batch("DROP TABLE steps").unwrap();
    insert_generation(&db, 1, current_layout_generation(100, 10, Some("resp-a")));
    drop(db);

    let rows = agy_rows(tmp.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].hour_utc, hour_of(SESSION_CREATED_S));
}
