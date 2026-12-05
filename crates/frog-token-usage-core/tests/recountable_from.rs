#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{
    scan, scan_budgeted, scan_with_cache, AgentId, ScanBudget, ScanCache, ScanConfig, ScanOutput,
    SqliteScanStore,
};
use std::path::Path;
use std::time::Instant;
use support::{claude_event, hour_utc, lines, set_mtime, write_db, write_file, DAY_1_NOON_SECS};
use tempfile::TempDir;

const DAY_SECS: u64 = 86_400;
const MODEL: &str = "claude-sonnet-4-6";
const COPIED_FROM_A_DELETED_SESSION: &str = "2026-10-20T08:15:00Z";

fn recountable_from(out: &ScanOutput, agent: AgentId) -> Option<i64> {
    let read = out.diagnostics.agents.iter().find(|a| a.agent == agent);
    assert!(read.is_some(), "{}: not scanned", agent.slug());
    read.unwrap().recountable_from_hour
}

fn earliest_row(out: &ScanOutput, agent: AgentId) -> Option<i64> {
    out.hourly
        .iter()
        .filter(|row| row.agent == agent)
        .map(|row| row.hour_utc)
        .min()
}

fn every_agent(out: &ScanOutput) -> Vec<(AgentId, Option<i64>)> {
    out.diagnostics
        .agents
        .iter()
        .map(|a| (a.agent, a.recountable_from_hour))
        .collect()
}

/// A session resumed on 1 December that copied a response of 20 October, whose
/// own file is gone, and a session of 3 December.
fn claude_sessions(root: &Path) -> ScanConfig {
    write_file(
        &root.join("projects/p/resumed.jsonl"),
        &lines(&[
            claude_event("s1", "r1", COPIED_FROM_A_DELETED_SESSION, MODEL, 100, 10),
            claude_event("s1", "r2", "2026-12-01T12:10:00Z", MODEL, 100, 10),
        ]),
        DAY_1_NOON_SECS + 20 * 60,
    );
    write_file(
        &root.join("projects/p/new.jsonl"),
        &lines(&[claude_event(
            "s2",
            "r3",
            "2026-12-03T11:30:00Z",
            MODEL,
            100,
            10,
        )]),
        DAY_1_NOON_SECS + 2 * DAY_SECS,
    );
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, root.join("projects"));
    cfg
}

fn message_db_sql(id: &str, created: &str) -> String {
    let created_ms = hour_utc(created) * 3_600_000;
    format!(
        r#"CREATE TABLE IF NOT EXISTS message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
           INSERT INTO message VALUES ('{id}', 's-{id}', '{{"id":"{id}","role":"assistant","modelID":"gpt-5","tokens":{{"input":1000,"output":250}},"time":{{"created":{created_ms}}}}}');"#
    )
}

#[test]
fn session_files_are_recountable_from_the_oldest_file_not_from_the_history_it_copied() {
    let tmp = TempDir::new().unwrap();
    let cfg = claude_sessions(tmp.path());
    let out = scan(&cfg).unwrap();
    assert_eq!(
        earliest_row(&out, AgentId::Claude),
        Some(hour_utc(COPIED_FROM_A_DELETED_SESSION)),
        "the copied response is counted in its own hour"
    );
    assert_eq!(
        recountable_from(&out, AgentId::Claude),
        Some(hour_utc("2026-12-01T13:00:00Z")),
        "the oldest file was last written at 12:20: files deleted before it may hold events of every earlier hour, 12:00 included"
    );

    set_mtime(
        &tmp.path().join("projects/p/resumed.jsonl"),
        DAY_1_NOON_SECS,
    );
    assert_eq!(
        recountable_from(&scan(&cfg).unwrap(), AgentId::Claude),
        Some(hour_utc("2026-12-01T12:00:00Z")),
        "a file last written on the hour: that hour begins at its modification time"
    );
}

#[test]
fn file_without_an_event_does_not_set_the_hour_and_an_agent_without_events_has_none() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = claude_sessions(tmp.path());
    let before = recountable_from(&scan(&cfg).unwrap(), AgentId::Claude);
    write_file(
        &tmp.path().join("projects/p/notes.jsonl"),
        "{\"type\":\"summary\",\"summary\":\"nothing counted\"}\n",
        DAY_1_NOON_SECS - 400 * DAY_SECS,
    );
    let out = scan(&cfg).unwrap();
    assert_eq!(out.diagnostics.files_scanned, 3);
    assert_eq!(
        recountable_from(&out, AgentId::Claude),
        before,
        "a file that is not a session's usage says nothing about which sessions were deleted"
    );

    write_file(
        &tmp.path().join("pi/sessions/empty.jsonl"),
        "{\"type\":\"session\"}\n",
        DAY_1_NOON_SECS,
    );
    cfg.add_root(AgentId::Pi, tmp.path().join("pi/sessions"));
    std::fs::create_dir_all(tmp.path().join("dsh/sessions")).unwrap();
    cfg.add_root(AgentId::Dsh, tmp.path().join("dsh/sessions"));
    let out = scan(&cfg).unwrap();
    assert_eq!(recountable_from(&out, AgentId::Pi), None);
    assert_eq!(recountable_from(&out, AgentId::Dsh), None);
    assert_eq!(recountable_from(&out, AgentId::Claude), before);
}

#[test]
fn store_of_the_whole_history_is_recountable_from_its_earliest_event() {
    for (agent, name) in [
        (AgentId::OpenCode, "opencode.db"),
        (AgentId::Kilo, "kilo.db"),
    ] {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join(name);
        let written = DAY_1_NOON_SECS + 2 * DAY_SECS + 40 * 60;
        write_db(&db, &message_db_sql("m1", "2026-10-20T08:00:00Z"), written);
        write_db(&db, &message_db_sql("m2", "2026-12-03T12:00:00Z"), written);
        let mut cfg = ScanConfig::empty();
        cfg.add_root(agent, &db);
        let out = scan(&cfg).unwrap();
        assert_eq!(out.diagnostics.events_counted, 2, "{name}");
        assert_eq!(
            recountable_from(&out, agent),
            Some(hour_utc("2026-10-20T08:00:00Z")),
            "{name}: everything that still exists is in the one store, whenever it was last written"
        );
    }
}

#[test]
fn session_files_beside_a_whole_history_store_set_the_hour() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("opencode/opencode.db");
    write_db(
        &db,
        &message_db_sql("m1", "2026-10-20T08:00:00Z"),
        DAY_1_NOON_SECS + 2 * DAY_SECS,
    );
    write_file(
        &tmp.path().join("opencode/storage/message/ses_1/msg_1.json"),
        r#"{"id":"msg_1","sessionID":"ses_1","role":"assistant","modelID":"gpt-5","tokens":{"input":5,"output":5},"time":{"completed":1796126300000}}"#,
        DAY_1_NOON_SECS + 30,
    );
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::OpenCode, &db);
    cfg.add_root(
        AgentId::OpenCode,
        tmp.path().join("opencode/storage/message"),
    );
    let out = scan(&cfg).unwrap();
    assert_eq!(out.diagnostics.events_counted, 2);
    assert_eq!(
        recountable_from(&out, AgentId::OpenCode),
        Some(hour_utc("2026-12-01T13:00:00Z")),
        "files of one session or message may have been deleted before the oldest one left"
    );
}

#[test]
fn every_fixture_store_has_an_hour_and_hermes_has_the_hour_of_its_earliest_session() {
    let tmp = TempDir::new().unwrap();
    let out = scan(&support::golden_tree(tmp.path())).unwrap();
    for &agent in AgentId::ALL {
        assert!(
            recountable_from(&out, agent).is_some(),
            "{}: its fixture store has events",
            agent.slug()
        );
    }
    let written = (support::mtime_secs(&tmp.path().join("hermes/state.db")) / 3_600) as i64;
    let earliest = earliest_row(&out, AgentId::Hermes);
    assert!(earliest.is_some_and(|hour| hour < written));
    assert_eq!(recountable_from(&out, AgentId::Hermes), earliest);
}

#[test]
fn unfinished_scan_has_no_hour_and_a_cached_scan_has_the_hour_of_a_fresh_one() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = claude_sessions(tmp.path());
    let db = tmp.path().join("opencode.db");
    write_db(
        &db,
        &message_db_sql("m1", "2026-10-20T08:00:00Z"),
        DAY_1_NOON_SECS + DAY_SECS,
    );
    cfg.add_root(AgentId::OpenCode, &db);
    let fresh = every_agent(&scan(&cfg).unwrap());
    assert_eq!(
        fresh,
        [
            (AgentId::Claude, Some(hour_utc("2026-12-01T13:00:00Z"))),
            (AgentId::OpenCode, Some(hour_utc("2026-10-20T08:00:00Z"))),
        ]
    );

    let store_dir = TempDir::new().unwrap();
    let mut store = SqliteScanStore::open(&store_dir.path().join("scan.db")).unwrap();
    let mut calls = 0;
    let finished = loop {
        let partial = scan_budgeted(&cfg, &mut store, ScanBudget::until(Instant::now())).unwrap();
        calls += 1;
        if partial.progress.complete {
            break partial.output;
        }
        assert!(
            every_agent(&partial.output)
                .iter()
                .all(|(_, from)| from.is_none()),
            "call {calls}: files not read yet may be older than every file read"
        );
        assert!(calls < 10, "the scan does not finish");
    };
    assert!(calls > 1, "the budget was meant to interrupt the scan");
    assert_eq!(every_agent(&finished), fresh);

    let warm = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED).unwrap();
    assert_eq!(warm.output.diagnostics.files_scanned, 0);
    assert_eq!(
        every_agent(&warm.output),
        fresh,
        "every file from the store"
    );

    let mut cache = ScanCache::default();
    scan_with_cache(&cfg, &mut cache).unwrap();
    let warm_memory = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(warm_memory.diagnostics.files_cached, 3);
    assert_eq!(every_agent(&warm_memory), fresh);
}
