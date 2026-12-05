#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::{scan, AgentId, ScanConfig, ScanOutput};
use std::fs;
use tempfile::TempDir;

#[test]
fn usage_lines_after_an_oversize_line_are_counted() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("projects/p");
    fs::create_dir_all(&dir).unwrap();

    let mut body = String::new();
    body.push_str(r#"{"type":"user","message":{"content":""#);
    body.push_str(&"x".repeat(5 * 1024 * 1024));
    body.push_str("\"}}\n");
    for req in ["r1", "r2", "r3"] {
        body.push_str(&format!(
            r#"{{"type":"assistant","sessionId":"s","requestId":"{req}","timestamp":"2026-12-02T10:00:00Z","message":{{"id":"m-{req}","model":"claude-sonnet-4-6","usage":{{"input_tokens":7000,"output_tokens":39}}}}}}"#
        ));
        body.push('\n');
    }
    fs::write(dir.join("s.jsonl"), &body).unwrap();

    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, tmp.path().join("projects"));
    let out = scan(&cfg).unwrap();
    assert_eq!(total_tokens(&out), 21_117);
    assert_eq!(out.diagnostics.skipped.oversize_line, 1);
    assert_eq!(out.diagnostics.skipped.total(), 1);
}

fn codex_tokens_by_session(lines: &[&str]) -> Vec<(u32, u64)> {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("sessions/2026/12/02");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("rollout-a.jsonl"), lines.join("\n") + "\n").unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Codex, tmp.path().join("sessions"));
    let out = scan(&cfg).unwrap();
    out.hourly
        .iter()
        .filter(|r| r.agent == AgentId::Codex)
        .map(|r| (r.session_count, r.tokens.total()))
        .collect()
}

fn codex_total(n: u64) -> String {
    format!(
        r#"{{"type":"event_msg","timestamp":"2026-12-02T11:00:10Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{n},"cached_input_tokens":0,"output_tokens":0}}}}}}}}"#
    )
}

#[test]
fn codex_cumulative_reset_starts_a_new_baseline() {
    let meta = r#"{"type":"session_meta","timestamp":"2026-12-02T11:00:00Z","payload":{"id":"cx-reset","model":"gpt-5.4"}}"#;
    let totals: Vec<String> = [1_000u64, 2_000, 500, 900, 900, 1_000]
        .iter()
        .map(|&n| codex_total(n))
        .collect();
    let mut lines = vec![meta];
    lines.extend(totals.iter().map(String::as_str));
    let rows = codex_tokens_by_session(&lines);
    let total: u64 = rows.iter().map(|(_, tokens)| tokens).sum();
    assert_eq!(
        total, 3_000,
        "1000 + 1000, then 500 + 400 + 100 after the reset"
    );
}

#[test]
fn codex_subagent_rollout_is_keyed_by_its_own_first_session_meta() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("sessions");
    fs::create_dir_all(&dir).unwrap();
    let parent_meta = r#"{"type":"session_meta","timestamp":"2026-12-02T11:00:00Z","payload":{"id":"cx-parent","model":"gpt-5.4"}}"#;
    let child_meta = r#"{"type":"session_meta","timestamp":"2026-12-02T11:30:00Z","payload":{"id":"cx-child","forked_from_id":"cx-parent","model":"gpt-5.4"}}"#;
    fs::write(
        dir.join("rollout-parent.jsonl"),
        format!("{parent_meta}\n{}\n", codex_total(4_000)),
    )
    .unwrap();
    fs::write(
        dir.join("rollout-child.jsonl"),
        format!("{child_meta}\n{parent_meta}\n{}\n", codex_total(4_000)),
    )
    .unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Codex, dir);
    let out = scan(&cfg).unwrap();
    let rows: Vec<_> = out
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::Codex)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].tokens.total(),
        8_000,
        "the child's identical counters must not be deduplicated against the parent's"
    );
    assert_eq!(rows[0].session_count, 2);
}

#[test]
fn hermes_reasoning_is_carved_out_of_reported_output() {
    let tmp = TempDir::new().unwrap();
    let conn = rusqlite::Connection::open(tmp.path().join("state.db")).unwrap();
    conn.execute_batch(
        "
        CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, started_at REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
        CREATE TABLE session_model_usage (session_id TEXT, model TEXT, billing_provider TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
        INSERT INTO sessions VALUES ('covered', 'kimi-k2.5', 1796205600.5, 1, 1, 0, 0, 0, 0, 0);
        INSERT INTO session_model_usage VALUES ('covered', 'kimi-k2.5', 'moonshot', 2000, 500, 8000, 0, 120, 0.0, 0.0);
        INSERT INTO sessions VALUES ('legacy', 'kimi-k2.5', 1796205600.5, 300, 90, 700, 0, 40, 0, 0);
        ",
    )
    .unwrap();
    drop(conn);
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Hermes, tmp.path().to_path_buf());
    let out = scan(&cfg).unwrap();
    let rows: Vec<_> = out
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::Hermes)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tokens.reasoning, 160);
    assert_eq!(rows[0].tokens.output, 380 + 50);
    assert_eq!(rows[0].tokens.total(), 2_000 + 500 + 8_000 + 300 + 90 + 700);
}

fn pi_session(id: &str) -> String {
    format!(r#"{{"type":"session","version":3,"id":"{id}","timestamp":"2026-12-02T12:00:00Z"}}"#)
}

fn pi_entry(id: &str, timestamp: Option<&str>, input: u64) -> String {
    let timestamp = timestamp.map_or(String::new(), |t| format!(r#""timestamp":"{t}","#));
    format!(
        r#"{{"type":"message","id":"{id}",{timestamp}"message":{{"role":"assistant","model":"claude-sonnet-4-6","usage":{{"input":{input},"output":1,"totalTokens":{total}}}}}}}"#,
        total = input + 1
    )
}

fn pi_scan(files: &[(&str, Vec<String>)]) -> ScanOutput {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("sessions/proj");
    fs::create_dir_all(&dir).unwrap();
    for (name, lines) in files {
        fs::write(dir.join(name), lines.join("\n") + "\n").unwrap();
    }
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Pi, tmp.path().join("sessions"));
    scan(&cfg).unwrap()
}

fn total_tokens(out: &ScanOutput) -> u64 {
    out.hourly.iter().map(|r| r.tokens.total()).sum()
}

#[test]
fn pi_entries_copied_into_a_forked_session_are_counted_once() {
    let shared = [
        pi_entry("a1b2c3d4", Some("2026-12-02T12:01:00Z"), 1_000),
        pi_entry("e5f6a7b8", Some("2026-12-02T12:02:00Z"), 2_000),
    ];
    let mut original = vec![pi_session("pi_original")];
    original.extend(shared.iter().cloned());
    original.push(pi_entry("0a0b0c0d", Some("2026-12-02T12:03:00Z"), 4_000));
    let mut fork = vec![pi_session("pi_fork")];
    fork.extend(shared.iter().cloned());
    fork.push(pi_entry("1a1b1c1d", Some("2026-12-02T12:04:00Z"), 8_000));

    let out = pi_scan(&[("original.jsonl", original), ("fork.jsonl", fork)]);
    assert_eq!(
        total_tokens(&out),
        1_001 + 2_001 + 4_001 + 8_001,
        "the two entries the fork copied from its parent count once"
    );
    assert_eq!(out.diagnostics.duplicates_dropped, 2);
    assert_eq!(out.diagnostics.events_counted, 4);
}

#[test]
fn pi_entries_that_only_share_an_id_are_different_events() {
    let reused_id = "a1b2c3d4";
    let out = pi_scan(&[
        (
            "one.jsonl",
            vec![
                pi_session("pi_one"),
                pi_entry(reused_id, Some("2026-12-02T12:01:00Z"), 1_000),
                pi_entry("no-time", None, 16_000),
            ],
        ),
        (
            "two.jsonl",
            vec![
                pi_session("pi_two"),
                pi_entry(reused_id, Some("2026-12-02T12:01:00.001Z"), 1_000),
                pi_entry(reused_id, Some("2026-12-02T12:01:00Z"), 2_000),
                pi_entry("no-time", None, 16_000),
            ],
        ),
    ]);
    assert_eq!(
        total_tokens(&out),
        1_001 + 16_001 + 1_001 + 2_001 + 16_001,
        "another timestamp or another usage is another event, and an entry without its own timestamp is only matched inside its session"
    );
    assert_eq!(out.diagnostics.duplicates_dropped, 0);
}
