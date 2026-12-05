use super::{Anchored, Expected, Fixture, Planted, Undecodable, NOT_A_USAGE_LINE};
use crate::support::{hour_utc, write_file, write_jsonl, write_lines, DAY_1_NOON_SECS};
use frog_token_usage_core::{AgentId, ScanConfig};
use serde_json::json;
use std::path::Path;

pub const PI: Fixture = Fixture {
    agent: AgentId::Pi,
    store: pi_store,
    expected: Expected {
        files: 1,
        events: 2,
        tokens: 4_870,
        duplicates: 0,
    },
    planted: pi_planted,
    undecodable: Some(pi_undecodable),
    untimestamped: Some(pi_untimestamped),
};

pub const OMP: Fixture = Fixture {
    agent: AgentId::Omp,
    store: omp_store,
    expected: Expected {
        files: 1,
        events: 1,
        tokens: 1_100,
        duplicates: 1,
    },
    planted: omp_planted,
    undecodable: Some(omp_undecodable),
    untimestamped: Some(omp_untimestamped),
};

const DIRECTORY_BOTH_AGENTS_READ: &str = "pi-shared/sessions";

fn pi_store(root: &Path, cfg: &mut ScanConfig) {
    write_file(
        &root.join(DIRECTORY_BOTH_AGENTS_READ).join("proj/s1.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"pm1","timestamp":"2026-12-02T12:01:00Z","message":{"role":"assistant","model":"claude-sonnet-4-6","usage":{"input":500,"output":200,"cacheRead":4000,"cacheWrite":100,"totalTokens":4800}}}"#,
            "\n",
            r#"{"type":"message","id":"pm2","timestamp":"2026-12-02T12:09:00Z","message":{"role":"assistant","model":"claude-sonnet-4-6","usage":{"input":50,"output":20,"totalTokens":70}}}"#,
            "\n"
        ),
        DAY_1_NOON_SECS + 86_400 + 600,
    );
    cfg.add_root(AgentId::Pi, root.join(DIRECTORY_BOTH_AGENTS_READ));
}

fn omp_store(root: &Path, cfg: &mut ScanConfig) {
    write_file(
        &root.join("omp/sessions/proj/omp1.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"omp_s1","timestamp":"2026-12-02T12:30:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"om1","timestamp":"2026-12-02T12:31:00Z","message":{"role":"assistant","model":"z-ai/glm-5:free","usage":{"input":800,"output":300,"totalTokens":1100}}}"#,
            "\n"
        ),
        DAY_1_NOON_SECS + 86_400 + 1_900,
    );
    cfg.add_root(AgentId::Omp, root.join(DIRECTORY_BOTH_AGENTS_READ));
    cfg.add_root(AgentId::Omp, root.join("omp/sessions"));
}

fn planted(root: &Path, p: &Planted, agent: AgentId, first_id: u32, cfg: &mut ScanConfig) -> u64 {
    let name = p.name;
    let sessions = root.join(agent.slug()).join("sessions");
    write_jsonl(
        &sessions.join(format!("{name}/{name}.jsonl")),
        &[
            json!({"type": "session", "version": 3, "id": p.id(first_id), "cwd": p.text, "timestamp": "2026-12-02T12:00:00Z"}),
            json!({"type": "message", "id": p.id(first_id + 1), "message": {"role": "user", "content": p.prose_naming_usage_markers()}}),
            json!({"type": "message", "id": p.id(first_id + 2), "timestamp": "2026-12-02T12:01:00Z", "message": {
                "role": "assistant", "model": p.model, "provider": p.text,
                "content": [{"type": "text", "text": p.text}],
                "usage": {"input": 50, "output": 5, "totalTokens": 55},
            }}),
        ],
    );
    cfg.add_root(agent, sessions);
    1
}

fn pi_planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    planted(root, p, AgentId::Pi, 20, cfg)
}

fn omp_planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    planted(root, p, AgentId::Omp, 30, cfg)
}

fn undecodable(root: &Path, agent: AgentId, cfg: &mut ScanConfig) -> Undecodable {
    let sessions = root.join(agent.slug()).join("sessions");
    write_lines(
        &sessions.join("proj/s1.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#
                .to_string(),
            NOT_A_USAGE_LINE.to_string(),
            r#"{"type":"message","id":"pm1","message":{"role":"assistant","usage":{"input":500,"#
                .to_string(),
        ],
    );
    cfg.add_root(agent, sessions);
    Undecodable {
        invalid_json: 1,
        invalid_utf8: 0,
    }
}

fn pi_undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    undecodable(root, AgentId::Pi, cfg)
}

fn omp_undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    undecodable(root, AgentId::Omp, cfg)
}

fn untimestamped(root: &Path, agent: AgentId, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let session = if anchored {
        r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#
    } else {
        r#"{"type":"session","version":3,"id":"pi_s1"}"#
    };
    let sessions = root.join(agent.slug()).join("sessions");
    write_lines(
        &sessions.join("proj/s1.jsonl"),
        &[
            session.to_string(),
            r#"{"type":"message","id":"pm1","message":{"role":"assistant","model":"claude-sonnet-4-6","usage":{"input":500,"output":200,"totalTokens":700}}}"#.to_string(),
        ],
    );
    cfg.add_root(agent, sessions);
    Anchored {
        hour_utc: hour_utc("2026-12-02T12:00:00Z"),
        tokens: 700,
    }
}

fn pi_untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    untimestamped(root, AgentId::Pi, anchored, cfg)
}

fn omp_untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    untimestamped(root, AgentId::Omp, anchored, cfg)
}
