use super::{Anchored, Expected, Fixture, Planted, Undecodable, NOT_A_USAGE_LINE};
use crate::support::{
    hour_utc, lines, write_db, write_file, write_jsonl, write_lines, DAY_1_NOON_SECS,
};
use frog_token_usage_core::{AgentId, ScanConfig};
use rusqlite::Connection;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use serde_json::json;
use std::fs;
use std::path::Path;

pub const FIXTURE: Fixture = Fixture {
    agent: AgentId::OpenClaw,
    store,
    expected: Expected {
        files: 2,
        events: 1,
        tokens: 6_900,
        duplicates: 2,
    },
    planted,
    undecodable: Some(undecodable),
    untimestamped: Some(untimestamped),
};

const EVENTS_TABLE: &str =
    "CREATE TABLE transcript_events (session_key TEXT, event_json TEXT, event_zstd BLOB);";
const EVENT_IN_BOTH_FILES: &str = r#"{"type":"message","id":"ocw_ev1","timestamp":"2026-12-02T15:00:00Z","message":{"role":"assistant","model":"grok-code-fast-1","usage":{"input":1500,"output":400,"cacheRead":5000,"cacheWrite":0,"totalTokens":6900}}}"#;
const MIRROR_OF_THE_CODEX_FIXTURE_TURN: &str = r#"{"type":"message","id":"ocw_mirror","timestamp":"2026-12-02T11:00:40Z","codex":{"threadId":"cx_thread_1","turnId":"turn_1"},"message":{"role":"assistant","model":"gpt-5.4","usage":{"input":2000,"output":1000,"cacheRead":8000,"cacheWrite":0,"totalTokens":11000}}}"#;

fn store(root: &Path, cfg: &mut ScanConfig) {
    let day_2_noon = DAY_1_NOON_SECS + 86_400;
    let agents = root.join("openclaw/agents");
    write_db(
        &agents.join("main/agent/openclaw-agent.sqlite"),
        &format!(
            "{EVENTS_TABLE}
             INSERT INTO transcript_events VALUES ('claw_s1', '{EVENT_IN_BOTH_FILES}', NULL);
             INSERT INTO transcript_events VALUES ('claw_s1', '{MIRROR_OF_THE_CODEX_FIXTURE_TURN}', NULL);"
        ),
        day_2_noon + 14_000,
    );
    write_file(
        &agents.join("main/sessions/claw_s1.jsonl"),
        &lines(&[EVENT_IN_BOTH_FILES.to_string()]),
        day_2_noon + 14_100,
    );
    cfg.add_root(AgentId::OpenClaw, agents);
}

fn planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    let name = p.name;
    let event = |id: u32, with_codex: bool| {
        let mut event = json!({
            "type": "message", "id": p.id(id), "timestamp": "2026-12-02T15:00:00Z",
            "message": {"role": "assistant", "model": p.model, "content": p.text, "usage": {"input": 1500, "output": 400}},
        });
        if with_codex {
            event["codex"] = json!({"threadId": p.id(id + 1), "turnId": p.id(id + 2)});
        }
        event
    };
    let agent = root.join(format!("openclaw/agents/{name}/agent"));
    fs::create_dir_all(&agent).unwrap();
    let conn = Connection::open(agent.join("openclaw-agent.sqlite")).unwrap();
    conn.execute(EVENTS_TABLE, []).unwrap();
    conn.execute(
        "INSERT INTO transcript_events VALUES (?1, ?2, NULL)",
        (p.id(80), event(81, true).to_string()),
    )
    .unwrap();
    conn.execute(
        "INSERT INTO transcript_events VALUES (?1, NULL, ?2)",
        (
            p.id(80),
            compress_to_vec(
                event(84, false).to_string().as_bytes(),
                CompressionLevel::Fastest,
            ),
        ),
    )
    .unwrap();
    write_jsonl(
        &root.join(format!("openclaw/agents/{name}/sessions/{name}.jsonl")),
        &[event(85, false)],
    );
    cfg.add_root(AgentId::OpenClaw, root.join("openclaw/agents"));
    3
}

fn undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    let agents = root.join("openclaw/agents");
    write_lines(
        &agents.join("main/sessions/claw.jsonl"),
        &[
            NOT_A_USAGE_LINE.to_string(),
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":20,"#.to_string(),
        ],
    );
    let db = agents.join("main/agent/openclaw-agent.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute(EVENTS_TABLE, []).unwrap();
    conn.execute(
        "INSERT INTO transcript_events VALUES ('claw_s1', ?1, NULL)",
        [r#"{"type":"message","message":{"usage":{"input":20,"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO transcript_events VALUES ('claw_s1', NULL, ?1)",
        [compress_to_vec(
            b"\xff\xfe\xfd".as_slice(),
            CompressionLevel::Fastest,
        )],
    )
    .unwrap();
    cfg.add_root(AgentId::OpenClaw, agents);
    Undecodable {
        invalid_json: 2,
        invalid_utf8: 1,
    }
}

fn untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let mut session = Vec::new();
    if anchored {
        session.push(r#"{"type":"message","id":"e1","timestamp":"2026-12-02T15:00:00Z","message":{"role":"assistant","model":"grok-4","usage":{"input":10,"output":5}}}"#.to_string());
    }
    session.push(r#"{"type":"message","id":"e2","message":{"role":"assistant","model":"grok-4","usage":{"input":20,"output":6}}}"#.to_string());
    let agents = root.join("openclaw/agents");
    write_lines(&agents.join("main/sessions/claw.jsonl"), &session);
    cfg.add_root(AgentId::OpenClaw, agents);
    Anchored {
        hour_utc: hour_utc("2026-12-02T15:00:00Z"),
        tokens: 41,
    }
}
