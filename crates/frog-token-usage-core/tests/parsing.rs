#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::{scan, AgentId, HourlyRollup, ScanConfig, ScanOutput, TokenCounts};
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

fn codex_rows(lines: &[String]) -> Vec<HourlyRollup> {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("sessions/2026/12/02");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("rollout-a.jsonl"), lines.join("\n") + "\n").unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Codex, tmp.path().join("sessions"));
    let out = scan(&cfg).unwrap();
    assert!(out.diagnostics.skipped.is_empty(), "{:?}", out.diagnostics);
    out.hourly
}

fn sum_of(rows: &[HourlyRollup]) -> (u32, TokenCounts) {
    rows.iter()
        .fold((0, TokenCounts::default()), |(events, tokens), row| {
            (events + row.turn_count, tokens.saturating_add(row.tokens))
        })
}

fn counts(
    input: u64,
    cache_write: u64,
    cache_read: u64,
    output: u64,
    reasoning: u64,
) -> TokenCounts {
    TokenCounts {
        input,
        cache_write,
        cache_read,
        output,
        reasoning,
    }
}

fn codex_usage(input: u64, cached: u64, output: u64, reasoning: u64) -> String {
    format!(
        r#"{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output},"reasoning_output_tokens":{reasoning},"total_tokens":{}}}"#,
        input + output
    )
}

fn codex_context_size(tokens: u64) -> String {
    format!(
        r#"{{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":{tokens}}}"#
    )
}

fn codex_count(minute: u32, total: &str, last: &str) -> String {
    format!(
        r#"{{"type":"event_msg","timestamp":"2026-12-02T11:{minute:02}:00Z","payload":{{"type":"token_count","info":{{"total_token_usage":{total},"last_token_usage":{last},"model_context_window":400000}}}}}}"#
    )
}

fn codex_line(entry_type: &str, minute: u32, payload: &str) -> String {
    format!(
        r#"{{"type":"{entry_type}","timestamp":"2026-12-02T11:{minute:02}:00Z","payload":{payload}}}"#
    )
}

const CODEX_FORK_META: &str = r#"{"id":"cx-child","forked_from_id":"cx-parent","source":{"subagent":{"thread_spawn":{"parent_thread_id":"cx-parent","agent_role":null}}},"cli_version":"0.146.0"}"#;

#[test]
fn codex_fork_that_starts_with_its_parents_total_counts_only_its_own_responses() {
    let rows = codex_rows(&[
        codex_line("session_meta", 0, CODEX_FORK_META),
        codex_line(
            "compacted",
            0,
            r#"{"window_id":"w2","replacement_history":[]}"#,
        ),
        codex_line("world_state", 0, r#"{"state":{"model":"gpt-5.4"}}"#),
        codex_line(
            "turn_context",
            0,
            r#"{"turn_id":"turn_c1","model":"gpt-5.4"}"#,
        ),
        codex_count(
            1,
            &codex_usage(900_000, 800_000, 9_000, 3_000),
            &codex_context_size(30_000),
        ),
        codex_count(
            2,
            &codex_usage(920_000, 815_000, 9_500, 3_200),
            &codex_usage(20_000, 15_000, 500, 200),
        ),
    ]);
    assert_eq!(
        sum_of(&rows),
        (1, counts(5_000, 0, 15_000, 300, 200)),
        "the first event holds the parent's 909000 tokens and no usage of its own"
    );

    let rows = codex_rows(&[
        codex_line("session_meta", 0, CODEX_FORK_META),
        codex_line(
            "turn_context",
            0,
            r#"{"turn_id":"turn_c1","model":"gpt-5.4"}"#,
        ),
        codex_count(
            1,
            &codex_usage(950_000, 840_000, 9_600, 3_100),
            &codex_usage(50_000, 40_000, 600, 100),
        ),
        codex_count(
            2,
            &codex_usage(970_000, 855_000, 10_100, 3_300),
            &codex_usage(20_000, 15_000, 500, 200),
        ),
    ]);
    assert_eq!(
        sum_of(&rows),
        (2, counts(15_000, 0, 55_000, 800, 300)),
        "a fork whose first event states its own usage"
    );
}

#[test]
fn codex_counts_the_usage_of_each_response_and_not_what_else_moved_the_total() {
    let meta = codex_line("session_meta", 0, r#"{"id":"cx-own","model":"gpt-5.4"}"#);
    let first = codex_count(
        1,
        &codex_usage(100_000, 90_000, 1_000, 400),
        &codex_usage(100_000, 90_000, 1_000, 400),
    );
    let second = codex_count(
        2,
        &codex_usage(300_000, 280_000, 3_000, 1_000),
        &codex_usage(200_000, 190_000, 2_000, 600),
    );

    let total_slightly_lower = codex_rows(&[
        meta.clone(),
        first.clone(),
        second.clone(),
        codex_line(
            "event_msg",
            3,
            r#"{"type":"task_complete","turn_id":"turn_1"}"#,
        ),
        codex_line(
            "response_item",
            3,
            r#"{"type":"message","role":"assistant","content":[]}"#,
        ),
        codex_count(
            4,
            &codex_usage(290_000, 272_000, 2_900, 950),
            &codex_usage(12_000, 11_000, 90, 20),
        ),
        codex_count(
            5,
            &codex_usage(5_000, 0, 100, 0),
            &codex_usage(5_000, 0, 100, 0),
        ),
    ]);
    assert_eq!(
        sum_of(&total_slightly_lower),
        (4, counts(26_000, 0, 291_000, 2_170, 1_020)),
        "a total that went down a little is not a new session; a total equal to the usage is"
    );

    let total_jumped = codex_rows(&[
        meta.clone(),
        first.clone(),
        codex_line(
            "event_msg",
            2,
            r#"{"type":"turn_aborted","turn_id":"turn_1","reason":"interrupted"}"#,
        ),
        codex_line(
            "compacted",
            2,
            r#"{"window_id":"w2","replacement_history":[]}"#,
        ),
        codex_count(
            3,
            &codex_usage(900_000, 850_000, 6_000, 2_400),
            &codex_usage(20_000, 10_000, 200, 50),
        ),
    ]);
    assert_eq!(
        sum_of(&total_jumped),
        (2, counts(20_000, 0, 100_000, 750, 450)),
        "the total grew by 805000 tokens, the response used 20200"
    );

    let context_size_after_compaction = codex_rows(&[
        meta.clone(),
        first.clone(),
        codex_line(
            "compacted",
            2,
            r#"{"window_id":"w2","replacement_history":[]}"#,
        ),
        codex_count(
            3,
            &codex_usage(100_000, 90_000, 1_000, 400),
            &codex_context_size(8_000),
        ),
        codex_count(
            4,
            &codex_usage(500_000, 470_000, 2_500, 900),
            &codex_context_size(9_000),
        ),
        codex_count(
            5,
            &codex_usage(700_000, 660_000, 4_500, 1_500),
            &codex_usage(200_000, 190_000, 2_000, 600),
        ),
    ]);
    assert_eq!(
        sum_of(&context_size_after_compaction),
        (2, counts(20_000, 0, 280_000, 2_000, 1_000)),
        "an event whose last usage is zero is the context size after a compaction"
    );

    let repeated = codex_rows(&[meta, first.clone(), first.clone(), second.clone(), second]);
    assert_eq!(
        sum_of(&repeated),
        (2, counts(20_000, 0, 280_000, 2_000, 1_000)),
        "an event with an unchanged total is a repeat"
    );
}

#[test]
fn codex_model_is_the_one_its_turn_names_and_else_the_one_in_the_settings() {
    let own_usage = |minute: u32, thousands: u64| {
        let usage = codex_usage(thousands * 1_000, 0, 0, 0);
        codex_count(minute, &usage, &codex_usage(1_000, 0, 0, 0))
    };
    let settings = |minute: u32, model: &str| {
        codex_line(
            "event_msg",
            minute,
            &format!(
                r#"{{"type":"thread_settings_applied","thread_settings":{{"model":"{model}","model_provider_id":"openai","reasoning_effort":"high","collaboration_mode":{{"settings":{{"model":"{model}","reasoning_effort":"high"}}}}}}}}"#
            ),
        )
    };
    let rows = codex_rows(&[
        codex_line(
            "session_meta",
            0,
            r#"{"id":"cx-models","model_provider":"openai"}"#,
        ),
        settings(1, "gpt-5.4"),
        own_usage(2, 1),
        codex_line(
            "world_state",
            3,
            r#"{"state":{"model":"gpt-5.2-codex","personality":{"model":"gpt-5.2-codex"}}}"#,
        ),
        own_usage(4, 2),
        codex_line(
            "world_state",
            5,
            r#"{"state":{"model":{"model":"gpt-5.4-mini","instructions":"synthetic"}}}"#,
        ),
        own_usage(6, 3),
        codex_line(
            "turn_context",
            7,
            r#"{"turn_id":"turn_4","model":"gpt-5.4"}"#,
        ),
        own_usage(8, 4),
        settings(9, "gpt-5.2-codex"),
        own_usage(10, 5),
        codex_line(
            "event_msg",
            11,
            r#"{"type":"task_complete","turn_id":"turn_4"}"#,
        ),
        codex_line(
            "event_msg",
            12,
            r#"{"type":"task_started","turn_id":"turn_5"}"#,
        ),
        own_usage(13, 6),
        codex_line(
            "turn_context",
            14,
            r#"{"turn_id":"turn_5","model":"gpt-5.4-mini"}"#,
        ),
        own_usage(15, 7),
    ]);
    let by_model: Vec<(&str, u64)> = rows
        .iter()
        .map(|row| (row.model.as_str(), row.tokens.total()))
        .collect();
    assert_eq!(
        by_model,
        [
            ("gpt-5.2-codex", 2_000),
            ("gpt-5.4", 3_000),
            ("gpt-5.4-mini", 2_000)
        ],
        "settings changed during a turn apply from the next turn"
    );
}

#[test]
fn codex_cache_writes_are_taken_out_of_input() {
    let with_cache_write = |input: u64, cached: u64, written: u64, output: u64, reasoning: u64| {
        format!(
            r#"{{"input_tokens":{input},"cached_input_tokens":{cached},"cache_write_input_tokens":{written},"output_tokens":{output},"reasoning_output_tokens":{reasoning},"total_tokens":{}}}"#,
            input + output
        )
    };
    let first = with_cache_write(10_000, 6_000, 3_000, 500, 100);
    let rows = codex_rows(&[
        codex_line(
            "session_meta",
            0,
            r#"{"id":"cx-cache-write","model":"gpt-5.4"}"#,
        ),
        codex_count(1, &first, &first),
        format!(
            r#"{{"type":"event_msg","timestamp":"2026-12-02T11:02:00Z","payload":{{"type":"token_count","info":{{"total_token_usage":{}}}}}}}"#,
            with_cache_write(30_000, 18_000, 9_000, 1_500, 300)
        ),
    ]);
    assert_eq!(
        sum_of(&rows),
        (2, counts(3_000, 9_000, 18_000, 1_200, 300)),
        "with a last usage and, in the second event, from the difference of the totals"
    );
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

fn pi_model_usage(id: &str, timestamp: &str) -> String {
    format!(
        r#"{{"type":"model_usage","id":"{id}","parentId":"a1b2c3d4","timestamp":"{timestamp}","model":"claude-haiku-4-5","provider":"anthropic","api":"anthropic-messages","purpose":"title","stopReason":"stop","usage":{{"input":300,"output":40,"cacheRead":2000,"cacheWrite":0,"totalTokens":2340,"reasoningTokens":10,"cost":{{"input":0.0003,"output":0.0002,"cacheRead":0.0002,"cacheWrite":0,"total":0.0007}}}},"runtime":{{"version":"14.2.0"}}}}"#
    )
}

#[test]
fn pi_model_usage_entries_are_counted_once_next_to_the_messages() {
    let background_call = pi_model_usage("9f8e7d6c", "2026-12-02T12:01:30Z");
    let original = vec![
        pi_session("pi_original"),
        pi_entry("a1b2c3d4", Some("2026-12-02T12:01:00Z"), 1_000),
        background_call.clone(),
    ];
    let fork = vec![
        pi_session("pi_fork"),
        background_call,
        pi_model_usage("5b4a3c2d", "2026-12-02T12:05:00Z"),
    ];
    let out = pi_scan(&[("original.jsonl", original), ("fork.jsonl", fork)]);
    let by_model: Vec<(&str, TokenCounts, u32)> = out
        .hourly
        .iter()
        .map(|row| (row.model.as_str(), row.tokens, row.turn_count))
        .collect();
    assert_eq!(
        by_model,
        [
            ("claude-haiku-4-5", counts(600, 0, 4_000, 60, 20), 2),
            ("claude-sonnet-4-6", counts(1_000, 0, 0, 1, 0), 1),
        ],
        "reasoning is inside `output`; the entry the fork copied counts once"
    );
    assert_eq!(out.diagnostics.duplicates_dropped, 1);
}

#[test]
fn opencode_negative_output_is_taken_out_of_reasoning() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("storage/message/ses_1");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("msg_1.json"),
        r#"{"id":"msg_1","sessionID":"ses_1","role":"assistant","providerID":"opencode-go","modelID":"kimi-k2.6","tokens":{"input":1000,"output":-50,"reasoning":180,"cache":{"read":4000,"write":0},"total":5130},"time":{"created":1796216400000}}"#,
    )
    .unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::OpenCode, tmp.path().join("storage/message"));
    let out = scan(&cfg).unwrap();
    assert_eq!(
        sum_of(&out.hourly),
        (1, counts(1_000, 0, 4_000, 0, 130)),
        "the five counts add up to the row's `total` of 5130"
    );
}
