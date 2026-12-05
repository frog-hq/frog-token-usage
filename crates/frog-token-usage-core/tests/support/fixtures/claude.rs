use super::{Anchored, Expected, Fixture, Planted, Undecodable, NOT_A_USAGE_LINE};
use crate::support::{
    claude_event, hour_utc, lines, write_file, write_jsonl, write_lines, DAY_1_NOON_SECS,
};
use frog_token_usage_core::{AgentId, ScanConfig};
use serde_json::json;
use std::fs;
use std::path::Path;

pub const FIXTURE: Fixture = Fixture {
    agent: AgentId::Claude,
    store,
    expected: Expected {
        files: 3,
        events: 8,
        tokens: 29_367,
        duplicates: 3,
    },
    planted,
    undecodable: Some(undecodable),
    untimestamped: Some(untimestamped),
};

fn store(root: &Path, cfg: &mut ScanConfig) {
    let noon = DAY_1_NOON_SECS;
    let day = 86_400;
    let claude = root.join("claude/projects");
    write_file(
        &claude.join("p1/a.jsonl"),
        &lines(&[
            claude_event(
                "cs1",
                "r1",
                "2026-12-01T10:00:00Z",
                "claude-sonnet-4-6",
                100,
                5,
            ),
            claude_event(
                "cs1",
                "r1",
                "2026-12-01T10:00:03Z",
                "claude-sonnet-4-6",
                100,
                10,
            ),
            claude_event(
                "cs1",
                "r2",
                "2026-12-01T10:20:00Z",
                "claude-sonnet-4-6",
                200,
                20,
            ),
            claude_event(
                "cs1",
                "r3",
                "2026-12-01T11:50:00Z",
                "claude-sonnet-4-6",
                300,
                30,
            ),
        ]),
        noon,
    );
    write_file(
        &claude.join("p2/b.jsonl"),
        &lines(&[
            claude_event(
                "cs1",
                "r2",
                "2026-12-01T10:20:00Z",
                "claude-sonnet-4-6",
                200,
                25,
            ),
            claude_event(
                "cs1",
                "r3",
                "2026-12-01T11:50:00Z",
                "claude-sonnet-4-6",
                300,
                30,
            ),
            claude_event(
                "cs1",
                "r4",
                "2026-12-01T12:05:00Z",
                "claude-opus-4.6",
                400,
                40,
            ),
            claude_event(
                "cs1",
                "r5",
                "2026-12-01T12:10:00Z",
                "claude-opus-4-6-20260205",
                500,
                50,
            ),
        ]),
        noon + 3_600,
    );
    write_file(
        &claude.join("p3/c.jsonl"),
        &lines(&[
            claude_event("cs2", "r6", "2026-12-03T09:07:00Z", "claude-haiku-4-5", 600, 60),
            r#"{"type":"assistant","sessionId":"cs2","requestId":"r7","message":{"id":"m-r7","model":"claude-haiku-4-5","usage":{"input_tokens":70,"output_tokens":7}}}"#.to_string(),
            claude_event("cs2", "r8", "2026-12-03T09:20:00Z", "model-without-a-rate", 800, 80),
        ]),
        noon + 2 * day,
    );
    fs::create_dir_all(claude.join("p4")).unwrap();
    fs::hard_link(claude.join("p1/a.jsonl"), claude.join("p4/a-link.jsonl")).unwrap();
    cfg.add_root(AgentId::Claude, claude);
}

fn planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    let name = p.name;
    write_jsonl(
        &root.join(format!("claude/projects/{name}/{name}.jsonl")),
        &[
            json!({"type": "user", "sessionId": p.id(1), "cwd": p.text, "message": {"role": "user", "content": p.prose_naming_usage_markers()}}),
            json!({
                "type": "assistant", "sessionId": p.id(1), "requestId": p.id(2), "uuid": p.id(3),
                "cwd": p.text, "gitBranch": p.text, "slug": p.text, "timestamp": "2026-12-02T10:00:00Z",
                "message": {
                    "id": p.id(4), "role": "assistant", "model": p.model,
                    "content": [
                        {"type": "text", "text": p.text},
                        {"type": "tool_use", "id": p.id(5), "name": p.text, "input": {"command": p.text}},
                    ],
                    "usage": {"input_tokens": 1000, "output_tokens": 100, "service_tier": p.text},
                },
            }),
            json!({
                "type": "assistant", "timestamp": "2026-12-02T10:01:00Z",
                "message": {"model": p.model, "content": p.text, "usage": {"input_tokens": 10, "output_tokens": 1}},
            }),
        ],
    );
    cfg.add_root(AgentId::Claude, root.join("claude/projects"));
    2
}

fn usage_line(request: &str, timestamp: Option<&str>, input: u64) -> String {
    let timestamp = timestamp.map_or(String::new(), |t| format!(r#""timestamp":"{t}","#));
    format!(
        r#"{{"type":"assistant","sessionId":"s","requestId":"{request}",{timestamp}"message":{{"id":"m-{request}","model":"claude-sonnet-4-6","usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
    )
}

fn undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    write_lines(
        &root.join("claude/projects/p/s.jsonl"),
        &[
            NOT_A_USAGE_LINE.to_string(),
            r#"{"type":"assistant","message":{"usage":{"input_tokens":5,"output_tokens""#
                .to_string(),
        ],
    );
    cfg.add_root(AgentId::Claude, root.join("claude/projects"));
    Undecodable {
        invalid_json: 1,
        invalid_utf8: 0,
    }
}

fn untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let mut session = Vec::new();
    if anchored {
        session.push(usage_line("r1", Some("2026-12-02T10:59:00Z"), 100));
    }
    session.push(usage_line("r2", None, 10));
    write_lines(&root.join("claude/projects/p/s.jsonl"), &session);
    cfg.add_root(AgentId::Claude, root.join("claude/projects"));
    Anchored {
        hour_utc: hour_utc("2026-12-02T10:00:00Z"),
        tokens: 101 + 11,
    }
}
