use super::{Anchored, Expected, Fixture, Planted, Undecodable, NOT_A_USAGE_LINE};
use crate::support::{write_file, write_jsonl, write_lines, DAY_1_NOON_SECS};
use frog_token_usage_core::{AgentId, ScanConfig};
use serde_json::json;
use std::path::Path;

pub const FIXTURE: Fixture = Fixture {
    agent: AgentId::Dsh,
    store,
    expected: Expected {
        files: 1,
        events: 1,
        tokens: 24_700,
        duplicates: 0,
    },
    planted,
    undecodable: Some(undecodable),
    untimestamped: Some(untimestamped),
};

fn store(root: &Path, cfg: &mut ScanConfig) {
    write_file(
        &root.join("dsh/sessions/proj/dsh_s1/session.jsonl"),
        concat!(
            r#"{"type":"session","data":{"id":"dsh_s1","createdAt":1796220000000}}"#,
            "\n",
            r#"{"type":"assistant/message","timestamp":1796220010000,"data":{"turn":1,"step":1,"message":{"source":{"model":"deepseek-reasoner"}},"usage":{"inputTokens":4000,"cacheReadTokens":20000,"outputTokens":700,"reasoningTokens":200}}}"#,
            "\n"
        ),
        DAY_1_NOON_SECS + 86_400 + 8_000,
    );
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));
}

fn planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    let name = p.name;
    write_jsonl(
        &root.join(format!("dsh/sessions/{name}/{name}/session.jsonl")),
        &[
            json!({"type": "session", "timestamp": 1_796_220_000_000u64, "data": {"id": p.id(60), "cwd": p.text}}),
            json!({"type": "request/header", "data": {"model": p.model, "system": p.text}}),
            json!({"type": "assistant/message", "timestamp": 1_796_220_010_000u64, "data": {
                "id": p.id(61),
                "message": {"content": p.text, "source": {"model": p.model, "replayState": {"response": {"responseModel": p.model}}}},
                "usage": {"inputTokens": 40, "outputTokens": 7},
            }}),
        ],
    );
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));
    1
}

fn undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    write_lines(
        &root.join("dsh/sessions/proj/dsh_s1/session.jsonl"),
        &[
            NOT_A_USAGE_LINE.to_string(),
            r#"{"type":"assistant/message","data":{"usage":{"inputTokens":40,"#.to_string(),
        ],
    );
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));
    Undecodable {
        invalid_json: 1,
        invalid_utf8: 0,
    }
}

fn untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let session = if anchored {
        r#"{"type":"session","data":{"id":"dsh_s1","createdAt":1796220000000}}"#
    } else {
        r#"{"type":"session","data":{"id":"dsh_s1"}}"#
    };
    write_lines(
        &root.join("dsh/sessions/proj/dsh_s1/session.jsonl"),
        &[
            session.to_string(),
            r#"{"type":"assistant/message","data":{"turn":1,"step":1,"message":{"source":{"model":"deepseek-v3.2"}},"usage":{"inputTokens":40,"outputTokens":7}}}"#.to_string(),
        ],
    );
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));
    Anchored {
        hour_utc: 1_796_220_000 / 3_600,
        tokens: 47,
    }
}
