#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::util::{
    decode_zstd_slice, format_day_index, parse_rfc3339_ms, parse_timestamp_ms, parse_timestamp_str,
    scan_jsonl_lines,
};
use frog_token_usage_core::{scan, AgentId, ScanConfig};
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use std::fs;
use tempfile::TempDir;

fn zstd(bytes: &[u8]) -> Vec<u8> {
    compress_to_vec(bytes, CompressionLevel::Fastest)
}

fn collect_lines(
    path: &std::path::Path,
    max_line: usize,
    max_decoded: usize,
) -> (Vec<String>, u64, bool) {
    let mut lines = Vec::new();
    let stats = scan_jsonl_lines(path, max_line, max_decoded, |_, line| {
        lines.push(line.to_string());
    })
    .unwrap();
    (lines, stats.oversize_lines, stats.zstd_truncated)
}

#[test]
fn oversize_line_does_not_swallow_the_lines_after_it() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("projects/p");
    fs::create_dir_all(&dir).unwrap();

    let mut body = String::new();
    body.push_str(r#"{"type":"user","message":{"content":""#);
    body.push_str(&"x".repeat(5 * 1024 * 1024));
    body.push_str("\"}}\n");
    for (req, input, output) in [
        ("r1", 7_000u64, 39u64),
        ("r2", 7_000, 39),
        ("r3", 7_000, 39),
    ] {
        body.push_str(&format!(
            r#"{{"type":"assistant","sessionId":"s","requestId":"{req}","timestamp":"2026-12-02T10:00:00Z","message":{{"id":"m-{req}","model":"claude-sonnet-4-6","usage":{{"input_tokens":{input},"output_tokens":{output}}}}}}}"#
        ));
        body.push('\n');
    }
    let file = dir.join("s.jsonl");
    fs::write(&file, &body).unwrap();

    let cfg_defaults = ScanConfig::empty();
    let (lines, oversize, truncated) = collect_lines(
        &file,
        cfg_defaults.max_line_bytes,
        cfg_defaults.max_zstd_decoded_bytes,
    );
    assert_eq!(
        lines.len(),
        3,
        "the three lines after the oversize line must be delivered"
    );
    assert_eq!(oversize, 1);
    assert!(!truncated);

    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, tmp.path().join("projects"));
    let out = scan(&cfg).unwrap();
    let total: u64 = out
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::Claude)
        .map(|r| r.tokens.total())
        .sum();
    assert_eq!(total, 21_117);
}

#[test]
fn oversize_final_line_without_newline_is_counted_and_dropped() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("a.jsonl");
    fs::write(&file, format!("{{\"a\":1}}\n{}", "y".repeat(4_096))).unwrap();
    let (lines, oversize, _) = collect_lines(&file, 1_024, 1 << 20);
    assert_eq!(lines, vec![r#"{"a":1}"#.to_string()]);
    assert_eq!(oversize, 1);
}

#[test]
fn unterminated_final_line_is_delivered_only_when_it_closes_its_object() {
    let tmp = TempDir::new().unwrap();
    let complete = tmp.path().join("complete.jsonl");
    fs::write(&complete, "{\"a\":1}\n{\"b\":2}").unwrap();
    assert_eq!(collect_lines(&complete, 1_024, 1 << 20).0.len(), 2);

    let partial = tmp.path().join("partial.jsonl");
    fs::write(&partial, "{\"a\":1}\n{\"b\":").unwrap();
    assert_eq!(collect_lines(&partial, 1_024, 1 << 20).0.len(), 1);

    let closes_an_inner_object = tmp.path().join("inner.jsonl");
    fs::write(&closes_an_inner_object, "{\"a\":1}\n{\"b\":{\"c\":2}").unwrap();
    assert_eq!(
        collect_lines(&closes_an_inner_object, 1_024, 1 << 20)
            .0
            .len(),
        1,
        "a line the agent is still writing can end in a brace"
    );
}

#[test]
fn zstd_input_reads_every_frame_and_skippable_frames() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("multi.jsonl.zst");
    let mut bytes = zstd(b"{\"n\":1}\n{\"n\":2}\n");
    bytes.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
    bytes.extend_from_slice(&5u32.to_le_bytes());
    bytes.extend_from_slice(b"SKIP!");
    bytes.extend_from_slice(&zstd(b"{\"n\":3}\n"));
    bytes.extend_from_slice(&zstd(b"{\"n\":4}"));
    fs::write(&file, &bytes).unwrap();

    let (lines, oversize, truncated) = collect_lines(&file, 1_024, 1 << 20);
    assert_eq!(
        lines,
        vec![r#"{"n":1}"#, r#"{"n":2}"#, r#"{"n":3}"#, r#"{"n":4}"#]
    );
    assert_eq!(oversize, 0);
    assert!(!truncated);

    assert_eq!(
        decode_zstd_slice(&bytes, 1 << 20).unwrap(),
        b"{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}".to_vec()
    );
}

#[test]
fn zstd_input_over_the_decoded_cap_is_reported_as_truncated() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("big.jsonl.zst");
    let line = "{\"n\":1}\n";
    let payload = line.repeat(100);
    fs::write(&file, zstd(payload.as_bytes())).unwrap();

    let cap = line.len() * 10 + 3;
    let (lines, _, truncated) = collect_lines(&file, 1_024, cap);
    assert_eq!(
        lines.len(),
        10,
        "only whole lines inside the cap are delivered"
    );
    assert!(truncated);

    let (all, _, truncated_at_exact_size) = collect_lines(&file, 1_024, payload.len());
    assert_eq!(all.len(), 100);
    assert!(!truncated_at_exact_size);

    assert!(decode_zstd_slice(&zstd(payload.as_bytes()), cap).is_none());
}

#[test]
fn corrupt_zstd_keeps_decoded_lines_and_reports_truncation() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("corrupt.jsonl.zst");
    let mut bytes = zstd(b"{\"n\":1}\n");
    bytes.extend_from_slice(b"\x28\xB5\x2F\xFD\xFF\xFF\xFF\xFF garbage");
    fs::write(&file, &bytes).unwrap();
    let (lines, _, truncated) = collect_lines(&file, 1_024, 1 << 20);
    assert_eq!(lines, vec![r#"{"n":1}"#]);
    assert!(truncated);
}

#[test]
fn malformed_timestamps_are_rejected_without_panicking() {
    let rejected = [
        "2026-12-02T10:00:00+9999999999999999:00",
        "2026-12-02T10:00:00+24:00",
        "2026-12-02T10:00:00+23:60",
        "2026-12-02T10:00:00+2:00",
        "2026-12-02T10:00:00+-1:00",
        "2026-12-02T10:00:00+0100:00",
        "2026-12-02T10:00:00+",
        "2026-12-02T10:00:00.Z",
        "2026-12-02T10:00:00 UTC",
        "2026-12-02T24:00:00Z",
        "2026-12-02T10:60:00Z",
        "2026-12-02T10:00:61Z",
        "2026-12-02T+1:00:00Z",
        "2026-13-02T10:00:00Z",
        "2026-12-32T10:00:00Z",
        "2026-00-10T10:00:00Z",
        "+026-12-02T10:00:00Z",
        "-026-12-02",
        "2026-1２-02T10:00:00Z",
        "2026-12-02X10:00:00Z",
        "2026-12-02T10:00",
        "",
        "   ",
        "not a timestamp",
        "-9223372036854775808",
        "99999999999999999999999999999999",
        "1e400",
        "NaN",
        "inf",
    ];
    for raw in rejected {
        assert_eq!(parse_timestamp_str(raw), None, "`{raw}` must be rejected");
        assert_eq!(
            parse_timestamp_ms(&serde_json::Value::String(raw.to_string())),
            None,
            "`{raw}` must be rejected"
        );
    }

    for number in ["-1", "0", "1e400", "-1e30", "1e30"] {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(number) {
            let _ = parse_timestamp_ms(&value);
        }
    }
    assert_eq!(parse_timestamp_ms(&serde_json::json!(-1)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!(0)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!(1e30)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!(null)), None);
    assert_eq!(parse_timestamp_ms(&serde_json::json!({"t": 1})), None);
}

#[test]
fn well_formed_timestamps_keep_their_meaning() {
    let base = 1_796_205_600_000i64;
    assert_eq!(parse_rfc3339_ms("2026-12-02T10:00:00Z"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02t10:00:00z"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02 10:00:00"), Some(base));
    assert_eq!(
        parse_rfc3339_ms("2026-12-02T10:00:00.123456Z"),
        Some(base + 123)
    );
    assert_eq!(parse_rfc3339_ms("2026-12-02T10:00:00.5Z"), Some(base + 500));
    assert_eq!(parse_rfc3339_ms("2026-12-02T18:00:00+08:00"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02T18:00:00+0800"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02T18:00:00+08"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02T04:30:00-05:30"), Some(base));
    assert_eq!(parse_rfc3339_ms("2026-12-02"), Some(base - 10 * 3_600_000));
    assert_eq!(parse_timestamp_str("1796205600"), Some(base));
    assert_eq!(parse_timestamp_str("1796205600000"), Some(base));
    assert_eq!(parse_timestamp_str("1796205600.25"), Some(base + 250));
    assert_eq!(
        parse_timestamp_ms(&serde_json::json!(1_796_205_600)),
        Some(base)
    );
    assert_eq!(
        parse_timestamp_ms(&serde_json::json!(1_796_205_600.5)),
        Some(base + 500)
    );
}

#[test]
fn day_formatting_never_overflows() {
    assert_eq!(format_day_index(0), "1970-01-01");
    assert_eq!(format_day_index(20_789), "2026-12-02");
    let _ = format_day_index(i64::MAX);
    let _ = format_day_index(i64::MIN);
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

fn pi_scan(files: &[(&str, Vec<String>)]) -> frog_token_usage_core::ScanOutput {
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

fn total_tokens(out: &frog_token_usage_core::ScanOutput) -> u64 {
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
