use super::{
    message_table_sql, planted_message_db, Anchored, Expected, Fixture, Planted, Undecodable,
};
use crate::support::{write_db, write_file, DAY_1_NOON_SECS};
use frog_token_usage_core::{AgentId, ScanConfig};
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::path::Path;

pub const OPENCODE: Fixture = Fixture {
    agent: AgentId::OpenCode,
    store: opencode_store,
    expected: Expected {
        files: 2,
        events: 2,
        tokens: 7_810,
        duplicates: 0,
    },
    planted: opencode_planted,
    undecodable: Some(opencode_undecodable),
    untimestamped: Some(opencode_untimestamped),
};

pub const KILO: Fixture = Fixture {
    agent: AgentId::Kilo,
    store: kilo_store,
    expected: Expected {
        files: 2,
        events: 2,
        tokens: 10_950,
        duplicates: 0,
    },
    planted: kilo_planted,
    undecodable: Some(kilo_undecodable),
    untimestamped: Some(kilo_untimestamped),
};

const DAY_2_NOON_SECS: u64 = DAY_1_NOON_SECS + 86_400;

fn opencode_store(root: &Path, cfg: &mut ScanConfig) {
    write_db(
        &root.join("opencode/opencode.db"),
        &message_table_sql("oc_m1", "gpt-5", 1_796_216_400_000),
        DAY_2_NOON_SECS + 4_000,
    );
    write_file(
        &root.join("opencode/storage/message/ses_1/msg_1.json"),
        r#"{"id":"msg_1","sessionID":"ses_1","role":"assistant","modelID":"gpt-5","tokens":{"input":5,"output":5},"time":{"completed":1796216460000}}"#,
        DAY_2_NOON_SECS + 4_100,
    );
    cfg.add_root(AgentId::OpenCode, root.join("opencode/opencode.db"));
    cfg.add_root(AgentId::OpenCode, root.join("opencode/storage/message"));
}

fn kilo_store(root: &Path, cfg: &mut ScanConfig) {
    write_db(
        &root.join("kilo-cli/kilo.db"),
        &message_table_sql("kl_m1", "minimax/minimax-m2.5", 1_796_223_600_000),
        DAY_2_NOON_SECS + 12_000,
    );
    write_file(
        &root.join("kilo-ide/task-1/ui_messages.json"),
        r#"[{"type":"say","say":"api_req_started","ts":"2026-12-02T14:30:00Z","text":"{\"tokensIn\":600,\"tokensOut\":150,\"cacheReads\":2400,\"cacheWrites\":0}"}]"#,
        DAY_2_NOON_SECS + 12_100,
    );
    cfg.add_root(AgentId::Kilo, root.join("kilo-cli/kilo.db"));
    cfg.add_root(AgentId::Kilo, root.join("kilo-ide"));
}

fn opencode_planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    let name = p.name;
    planted_message_db(&root.join("opencode/opencode.db"), p, 40);
    let message = root.join(format!("opencode/storage/message/{name}/{name}.json"));
    fs::create_dir_all(message.parent().unwrap()).unwrap();
    fs::write(
        &message,
        json!({
            "id": p.id(42), "sessionID": p.id(43), "role": "assistant", "modelID": p.model,
            "system": p.text, "path": {"cwd": p.text},
            "tokens": {"input": 7, "output": 1}, "time": {"created": 1_796_216_400_000u64},
        })
        .to_string(),
    )
    .unwrap();
    cfg.add_root(AgentId::OpenCode, root.join("opencode"));
    2
}

fn kilo_planted(root: &Path, p: &Planted, cfg: &mut ScanConfig) -> u64 {
    planted_message_db(&root.join("kilo-cli/kilo.db"), p, 70);
    let task = root.join(format!("kilo-ide/{}", p.name));
    fs::create_dir_all(&task).unwrap();
    fs::write(
        task.join("api_conversation_history.json"),
        json!([{"role": "user", "content": format!("<environment_details><model>{}</model></environment_details>", p.text)}])
            .to_string(),
    )
    .unwrap();
    fs::write(
        task.join("ui_messages.json"),
        json!([
            {"type": "say", "say": "text", "ts": 1_796_223_600_000u64, "text": p.text},
            {"type": "say", "say": "api_req_started", "ts": 1_796_223_601_000u64,
             "text": json!({"request": p.text, "tokensIn": 600, "tokensOut": 150, "model": p.model}).to_string()},
            {"type": "say", "say": "api_req_started", "ts": 1_796_223_602_000u64,
             "text": json!({"request": p.text, "tokensIn": 60, "tokensOut": 15}).to_string()},
        ])
        .to_string(),
    )
    .unwrap();
    cfg.add_root(AgentId::Kilo, root.join("kilo-cli"));
    cfg.add_root(AgentId::Kilo, root.join("kilo-ide"));
    3
}

fn opencode_undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    let db = root.join("opencode/opencode.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            r#"
            CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
            INSERT INTO message VALUES ('m1', 's1', '{"id":"m1","role":"assistant","tokens":{"input":1000,');
            "#,
        )
        .unwrap();
    cfg.add_root(AgentId::OpenCode, root.join("opencode"));
    Undecodable {
        invalid_json: 1,
        invalid_utf8: 0,
    }
}

fn kilo_undecodable(root: &Path, cfg: &mut ScanConfig) -> Undecodable {
    let task = root.join("kilo/task-1");
    fs::create_dir_all(&task).unwrap();
    fs::write(
        task.join("ui_messages.json"),
        r#"[{"type":"say","say":"text","ts":1796223600000,"text":"{prose, not JSON"},{"type":"say","say":"api_req_started","ts":1796223600000,"text":"{\"tokensIn\":600,"}]"#,
    )
    .unwrap();
    cfg.add_root(AgentId::Kilo, root.join("kilo"));
    Undecodable {
        invalid_json: 1,
        invalid_utf8: 0,
    }
}

fn opencode_untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let time = if anchored {
        r#","time":{"completed":1796216400000}"#
    } else {
        ""
    };
    let session = root.join("opencode/storage/message/ses_1");
    fs::create_dir_all(&session).unwrap();
    fs::write(
        session.join("msg_1.json"),
        format!(
            r#"{{"id":"msg_1","sessionID":"ses_1","role":"assistant","modelID":"qwen3-coder-plus","tokens":{{"input":5,"output":5}}{time}}}"#
        ),
    )
    .unwrap();
    cfg.add_root(AgentId::OpenCode, root.join("opencode/storage/message"));
    Anchored {
        hour_utc: 1_796_216_400 / 3_600,
        tokens: 10,
    }
}

fn kilo_untimestamped(root: &Path, anchored: bool, cfg: &mut ScanConfig) -> Anchored {
    let first = if anchored {
        r#"{"type":"say","say":"text","ts":1796223600000}"#
    } else {
        r#"{"type":"say","say":"text"}"#
    };
    let task = root.join("kilo/task-1");
    fs::create_dir_all(&task).unwrap();
    fs::write(
        task.join("ui_messages.json"),
        format!(
            r#"[{first},{{"type":"say","say":"api_req_started","text":"{{\"tokensIn\":600,\"tokensOut\":150,\"model\":\"claude-haiku-4-5\"}}"}}]"#
        ),
    )
    .unwrap();
    cfg.add_root(AgentId::Kilo, root.join("kilo"));
    Anchored {
        hour_utc: 1_796_223_600 / 3_600,
        tokens: 750,
    }
}
