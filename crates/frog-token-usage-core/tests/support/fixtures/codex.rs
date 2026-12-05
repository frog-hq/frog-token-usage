use super::{Anchored, Expected, Fixture, Planted, Undecodable, NOT_A_USAGE_LINE};
use crate::support::{hour_utc, write_file, write_jsonl, write_lines, DAY_1_NOON_SECS};
use frog_token_usage_core::{AgentId, ScanConfig};
use serde_json::{json, Value};
use std::path::Path;

pub const FIXTURE: Fixture = Fixture {
    agent: AgentId::Codex,
    store,
    expected: Expected {
        files: 5,
        events: 5,
        tokens: 44_000,
        duplicates: 7,
    },
    planted,
    undecodable: Some(undecodable),
    untimestamped: Some(untimestamped),
};

type Line = (&'static str, &'static str, Value);

fn usage(input: u64, cached: u64, output: u64, reasoning: u64) -> Value {
    json!({
        "input_tokens": input, "cached_input_tokens": cached, "cache_write_input_tokens": 0,
        "output_tokens": output, "reasoning_output_tokens": reasoning, "total_tokens": input + output,
    })
}

fn token_count(at: &'static str, total: &Value, last: &Value) -> Line {
    let payload = json!({
        "type": "token_count",
        "info": {"total_token_usage": total, "last_token_usage": last, "model_context_window": 400_000},
        "rate_limits": {
            "limit_id": "codex", "limit_name": null, "plan_type": null,
            "primary": {"used_percent": 12.5, "window_minutes": 300, "resets_at": 1_796_230_000},
            "secondary": {"used_percent": 3.0, "window_minutes": 10_080, "resets_at": 1_796_700_000},
            "credits": null,
        },
    });
    (at, "event_msg", payload)
}

fn session_meta(at: &'static str, id: &str) -> Line {
    let payload = json!({
        "id": id, "session_id": id, "timestamp": at, "cli_version": "0.146.0", "source": "cli",
        "model_provider": "openai", "originator": "codex_cli_rs", "history_mode": "full",
        "thread_source": "user", "context_window": {"window_id": "w1"},
    });
    (at, "session_meta", payload)
}

fn cli_fork_meta(at: &'static str, id: &str, parent: &str) -> Line {
    let (at, kind, mut payload) = session_meta(at, id);
    payload["forked_from_id"] = json!(parent);
    (at, kind, payload)
}

fn subagent_meta(at: &'static str, id: &str, parent: &str, nickname: &str) -> Line {
    let (at, kind, mut payload) = session_meta(at, id);
    let agent_path = format!("/main/{nickname}");
    for key in ["session_id", "forked_from_id", "parent_thread_id"] {
        payload[key] = json!(parent);
    }
    payload["source"] = json!({"subagent": {"thread_spawn": {
        "parent_thread_id": parent, "depth": 1, "agent_nickname": nickname,
        "agent_path": agent_path, "agent_role": null,
    }}});
    payload["agent_nickname"] = json!(nickname);
    payload["agent_path"] = json!(agent_path);
    payload["multi_agent_version"] = json!("v2");
    payload["subagent_history_start_ordinal"] = json!(9);
    payload["thread_source"] = json!("subagent");
    (at, kind, payload)
}

fn turn(at: &'static str, turn_id: &str, model: &str) -> [Line; 2] {
    let started = json!({
        "type": "task_started", "turn_id": turn_id, "started_at": 1_796_209_200,
        "model_context_window": 400_000, "collaboration_mode_kind": "default",
    });
    let context = json!({"turn_id": turn_id, "model": model, "effort": "high"});
    [(at, "event_msg", started), (at, "turn_context", context)]
}

fn turn_end(at: &'static str, turn_id: &str) -> Line {
    let payload = json!({
        "type": "task_complete", "turn_id": turn_id, "completed_at": 1_796_209_210,
        "duration_ms": 9_000, "time_to_first_token_ms": 700, "last_agent_message": "done",
    });
    (at, "event_msg", payload)
}

fn compacted(at: &'static str) -> Line {
    let payload = json!({
        "message": "", "replacement_history": [], "window_id": "w2", "previous_window_id": "w1",
        "first_window_id": "w1", "window_number": 2, "compaction_response_id": null,
        "latest_token_usage_record": null,
    });
    (at, "compacted", payload)
}

/// What a fork adds after the history it copied: a turn of its own whose
/// response moves the copied total on by the response's usage.
fn own_turn(
    at: &'static str,
    turn_id: &str,
    model: &str,
    total: &Value,
    last: &Value,
) -> Vec<Line> {
    let mut lines = turn(at, turn_id, model).to_vec();
    lines.push((
        at,
        "inter_agent_communication_metadata",
        json!({"trigger_turn": true}),
    ));
    lines.push(token_count(at, total, last));
    lines
}

/// The lines as a fork writes them: its parent's records under one new
/// line timestamp.
fn copied(at: &'static str, lines: &[Line]) -> Vec<Line> {
    lines
        .iter()
        .map(|(_, kind, payload)| (at, *kind, payload.clone()))
        .collect()
}

fn rollout(lines: &[Line]) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(ordinal, (at, kind, payload))| {
            let line =
                json!({"timestamp": at, "type": kind, "ordinal": ordinal, "payload": payload});
            format!("{line}\n")
        })
        .collect()
}

fn store(root: &Path, cfg: &mut ScanConfig) {
    let day_2_noon = DAY_1_NOON_SECS + 86_400;
    let codex = root.join("codex");
    let sessions = codex.join("sessions/2026/12");

    let first = usage(10_000, 8_000, 1_000, 400);
    let second = usage(25_000, 20_000, 2_500, 900);
    let second_response = usage(15_000, 12_000, 1_500, 500);
    let mut history = turn("2026-12-02T11:00:05Z", "turn_1", "gpt-5.4").to_vec();
    history.push(token_count("2026-12-02T11:00:10Z", &first, &first));
    history.push(turn_end("2026-12-02T11:00:20Z", "turn_1"));
    history.extend(turn("2026-12-02T11:05:00Z", "turn_2", "gpt-5.4"));
    history.push(token_count(
        "2026-12-02T11:05:10Z",
        &second,
        &second_response,
    ));
    history.push(turn_end("2026-12-02T11:05:20Z", "turn_2"));

    let original_meta = session_meta("2026-12-02T11:00:00Z", "cx_thread_1");
    let mut original = vec![original_meta.clone()];
    original.extend(history.iter().cloned());
    write_file(
        &sessions.join("rollout-1.jsonl"),
        &rollout(&original),
        day_2_noon,
    );
    write_file(
        &codex.join("archived_sessions/rollout-1-copy.jsonl"),
        &rollout(&original),
        day_2_noon + 60,
    );

    let mut subagent = vec![subagent_meta(
        "2026-12-02T13:20:00Z",
        "cx_thread_2",
        "cx_thread_1",
        "fig",
    )];
    subagent.extend(copied("2026-12-02T13:20:00.250Z", &history));
    subagent.extend(own_turn(
        "2026-12-02T13:20:30Z",
        "turn_3",
        "gpt-5.4-mini",
        &usage(30_000, 24_000, 3_000, 1_000),
        &usage(5_000, 4_000, 500, 100),
    ));
    write_file(
        &sessions.join("rollout-2-subagent.jsonl"),
        &rollout(&subagent),
        day_2_noon + 5_000,
    );

    let mut after_compaction = vec![
        subagent_meta("2026-12-02T14:10:00Z", "cx_thread_3", "cx_thread_1", "plum"),
        compacted("2026-12-02T14:10:00.250Z"),
        token_count(
            "2026-12-02T14:10:00.250Z",
            &first,
            &json!({
                "input_tokens": 0, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
                "output_tokens": 0, "reasoning_output_tokens": 0, "total_tokens": 9_000,
            }),
        ),
        token_count("2026-12-02T14:10:00.250Z", &second, &second_response),
    ];
    after_compaction.extend(own_turn(
        "2026-12-02T14:10:30Z",
        "turn_3",
        "gpt-5.4",
        &usage(29_000, 23_000, 2_900, 1_000),
        &usage(4_000, 3_000, 400, 100),
    ));
    write_file(
        &sessions.join("rollout-3-compacted.jsonl"),
        &rollout(&after_compaction),
        day_2_noon + 8_000,
    );

    let mut cli_fork = vec![cli_fork_meta(
        "2026-12-02T16:40:00Z",
        "cx_thread_4",
        "cx_thread_1",
    )];
    cli_fork.extend(copied("2026-12-02T16:40:00.250Z", &[original_meta]));
    cli_fork.extend(copied("2026-12-02T16:40:00.250Z", &history));
    let mut own = own_turn(
        "2026-12-02T16:40:30Z",
        "turn_3",
        "gpt-5.4",
        &usage(31_000, 25_000, 3_100, 1_100),
        &usage(6_000, 5_000, 600, 200),
    );
    own.retain(|(_, kind, _)| *kind != "inter_agent_communication_metadata");
    cli_fork.extend(own);
    write_file(
        &sessions.join("rollout-4-cli.jsonl"),
        &rollout(&cli_fork),
        day_2_noon + 17_000,
    );

    cfg.add_root(AgentId::Codex, codex.join("sessions"));
    cfg.add_root(AgentId::Codex, codex.join("archived_sessions"));
}

fn planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    let name = p.name;
    write_jsonl(
        &root.join(format!("codex/sessions/{name}/rollout-{name}.jsonl")),
        &[
            json!({"type": "session_meta", "timestamp": "2026-12-02T11:00:00Z", "payload": {
                "id": p.id(6), "forked_from_id": p.id(8), "cwd": p.text, "instructions": p.text, "model": p.model,
                "git": {"branch": p.text, "repository_url": p.text},
            }}),
            json!({"type": "turn_context", "timestamp": "2026-12-02T11:00:05Z", "payload": {
                "turn_id": p.id(7), "model": p.model, "cwd": p.text, "summary": p.text,
            }}),
            json!({"type": "response_item", "timestamp": "2026-12-02T11:00:06Z", "payload": {
                "type": "message", "content": [{"type": "input_text", "text": p.prose_naming_usage_markers()}],
            }}),
            json!({"type": "event_msg", "timestamp": "2026-12-02T11:00:07Z", "payload": {
                "type": "thread_settings_applied",
                "thread_settings": {"model": p.model, "reasoning_summary": p.text, "runtime_workspace_roots": [p.text]},
            }}),
            json!({"type": "world_state", "timestamp": "2026-12-02T11:00:08Z", "payload": {
                "state": {"model": p.model, "context_window_guidance": p.text, "environments": {"timezone": p.text}},
            }}),
            json!({"type": "event_msg", "timestamp": "2026-12-02T11:00:10Z", "payload": {
                "type": "token_count",
                "info": {
                    "model": p.model,
                    "total_token_usage": {"input_tokens": 900, "cached_input_tokens": 0, "output_tokens": 100},
                    "last_token_usage": {"input_tokens": 900, "cached_input_tokens": 0, "output_tokens": 100},
                },
            }}),
        ],
    );
    cfg.add_root(AgentId::Codex, root.join("codex/sessions"));
    1
}

fn undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    write_lines(
        &root.join("codex/sessions/rollout-1.jsonl"),
        &[
            NOT_A_USAGE_LINE.to_string(),
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"#
                .to_string(),
        ],
    );
    cfg.add_root(AgentId::Codex, root.join("codex/sessions"));
    Undecodable {
        invalid_json: 1,
        invalid_utf8: 0,
    }
}

fn untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let session_meta = if anchored {
        r#"{"type":"session_meta","timestamp":"2026-12-02T11:00:00Z","payload":{"id":"cx1","model":"gpt-5.4"}}"#
    } else {
        r#"{"type":"session_meta","payload":{"id":"cx1","model":"gpt-5.4"}}"#
    };
    write_lines(
        &root.join("codex/sessions/rollout-1.jsonl"),
        &[
            session_meta.to_string(),
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100}}}}"#.to_string(),
        ],
    );
    cfg.add_root(AgentId::Codex, root.join("codex/sessions"));
    Anchored {
        hour_utc: hour_utc("2026-12-02T11:00:00Z"),
        tokens: 1_000,
    }
}
