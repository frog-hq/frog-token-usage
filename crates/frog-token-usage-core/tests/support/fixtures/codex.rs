use super::{Anchored, Expected, Fixture, Planted, Undecodable, NOT_A_USAGE_LINE};
use crate::support::{hour_utc, write_file, write_jsonl, write_lines, DAY_1_NOON_SECS};
use frog_token_usage_core::{AgentId, ScanConfig};
use serde_json::json;
use std::path::Path;

pub const FIXTURE: Fixture = Fixture {
    agent: AgentId::Codex,
    store,
    expected: Expected {
        files: 2,
        events: 2,
        tokens: 27_500,
        duplicates: 2,
    },
    planted,
    undecodable: Some(undecodable),
    untimestamped: Some(untimestamped),
};

const ROLLOUT: &str = concat!(
    r#"{"type":"session_meta","timestamp":"2026-12-02T11:00:00Z","payload":{"id":"cx_thread_1","model":"gpt-5.4"}}"#,
    "\n",
    r#"{"type":"turn_context","timestamp":"2026-12-02T11:00:05Z","payload":{"turn_id":"turn_1","model":"gpt-5.4"}}"#,
    "\n",
    r#"{"type":"event_msg","timestamp":"2026-12-02T11:00:10Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10000,"cached_input_tokens":8000,"output_tokens":1000,"reasoning_output_tokens":400},"last_token_usage":{"input_tokens":10000,"cached_input_tokens":8000,"output_tokens":1000,"reasoning_output_tokens":400}}}}"#,
    "\n",
    r#"{"type":"turn_context","timestamp":"2026-12-02T11:05:00Z","payload":{"turn_id":"turn_2","model":"gpt-5.4"}}"#,
    "\n",
    r#"{"type":"event_msg","timestamp":"2026-12-02T11:05:10Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":25000,"cached_input_tokens":20000,"output_tokens":2500,"reasoning_output_tokens":900},"last_token_usage":{"input_tokens":15000,"cached_input_tokens":12000,"output_tokens":1500,"reasoning_output_tokens":500}}}}"#,
    "\n"
);

fn store(root: &Path, cfg: &mut ScanConfig) {
    let day_2_noon = DAY_1_NOON_SECS + 86_400;
    let codex = root.join("codex");
    write_file(
        &codex.join("sessions/2026/12/rollout-1.jsonl"),
        ROLLOUT,
        day_2_noon,
    );
    write_file(
        &codex.join("archived_sessions/rollout-1-copy.jsonl"),
        ROLLOUT,
        day_2_noon + 60,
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
