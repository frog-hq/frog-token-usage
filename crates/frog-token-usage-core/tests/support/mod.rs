#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::{AgentId, ScanConfig};
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DAY_1_NOON_SECS: u64 = 1_796_126_400;
pub const GOLDEN_FILES: u64 = 17;

pub fn set_mtime(path: &Path, unix_secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(unix_secs))
        .unwrap();
}

pub fn mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub fn write_file(path: &Path, content: &str, mtime_unix_secs: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    set_mtime(path, mtime_unix_secs);
}

pub fn write_db(path: &Path, sql: &str, mtime_unix_secs: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
    set_mtime(path, mtime_unix_secs);
}

pub fn claude_event(
    session: &str,
    request: &str,
    timestamp: &str,
    model: &str,
    input: u64,
    output: u64,
) -> String {
    format!(
        r#"{{"type":"assistant","sessionId":"{session}","requestId":"{request}","timestamp":"{timestamp}","message":{{"id":"m-{request}","model":"{model}","usage":{{"input_tokens":{input},"cache_read_input_tokens":{cached},"output_tokens":{output}}}}}}}"#,
        cached = input * 9
    )
}

pub fn lines(entries: &[String]) -> String {
    let mut out = entries.join("\n");
    out.push('\n');
    out
}

const CODEX_ROLLOUT: &str = concat!(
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

const AGY_SQL: &str = r#"
    CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY (idx));
    INSERT INTO gen_metadata VALUES (1, '{"responseModel":"gemini-2.5-pro","timestamp":1796212800,"usage":{"inputTokens":3000,"outputTokens":600,"responseId":"agy_shared_1"}}');
"#;

const HERMES_SQL: &str = "
    CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, started_at REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
    INSERT INTO sessions VALUES ('hm_s1', 'kimi-k2.5', 1796205600.5, 300, 90, 0, 0, 0, 0, 0);
    INSERT INTO sessions VALUES ('hm_s2', 'model-without-a-rate', 1796209200.0, 1000, 50, 0, 0, 0, 0.125, 0);
";

fn message_sql(id: &str, model: &str, created_ms: u64) -> String {
    format!(
        r#"
        CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
        INSERT INTO message VALUES ('{id}', 's-{id}', '{{"id":"{id}","role":"assistant","modelID":"{model}","tokens":{{"input":1200,"output":350,"reasoning":50,"cache":{{"read":6000,"write":200}}}},"time":{{"created":{created_ms}}}}}');
        "#
    )
}

const CLAW_SHARED_EVENT: &str = r#"{"type":"message","id":"ocw_ev1","timestamp":"2026-12-02T15:00:00Z","message":{"role":"assistant","model":"grok-code-fast-1","usage":{"input":1500,"output":400,"cacheRead":5000,"cacheWrite":0,"totalTokens":6900}}}"#;
const CLAW_CODEX_MIRROR: &str = r#"{"type":"message","id":"ocw_mirror","timestamp":"2026-12-02T11:00:40Z","codex":{"threadId":"cx_thread_1","turnId":"turn_1"},"message":{"role":"assistant","model":"gpt-5.4","usage":{"input":2000,"output":1000,"cacheRead":8000,"cacheWrite":0,"totalTokens":11000}}}"#;

pub fn golden_tree(root: &Path) -> ScanConfig {
    let mut cfg = ScanConfig::empty();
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

    let codex = root.join("codex");
    write_file(
        &codex.join("sessions/2026/12/rollout-1.jsonl"),
        CODEX_ROLLOUT,
        noon + day,
    );
    write_file(
        &codex.join("archived_sessions/rollout-1-copy.jsonl"),
        CODEX_ROLLOUT,
        noon + day + 60,
    );
    cfg.add_root(AgentId::Codex, codex.join("sessions"));
    cfg.add_root(AgentId::Codex, codex.join("archived_sessions"));

    write_db(&root.join("agy-cli/conv1.db"), AGY_SQL, noon + day);
    write_db(&root.join("agy-ide/conv1.db"), AGY_SQL, noon + day + 5);
    cfg.add_root(AgentId::Agy, root.join("agy-cli"));
    cfg.add_root(AgentId::Agy, root.join("agy-ide"));

    write_file(
        &root.join("pi-shared/sessions/proj/s1.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"pm1","timestamp":"2026-12-02T12:01:00Z","message":{"role":"assistant","model":"claude-sonnet-4-6","usage":{"input":500,"output":200,"cacheRead":4000,"cacheWrite":100,"totalTokens":4800}}}"#,
            "\n",
            r#"{"type":"message","id":"pm2","timestamp":"2026-12-02T12:09:00Z","message":{"role":"assistant","model":"claude-sonnet-4-6","usage":{"input":50,"output":20,"totalTokens":70}}}"#,
            "\n"
        ),
        noon + day + 600,
    );
    write_file(
        &root.join("omp/sessions/proj/omp1.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"omp_s1","timestamp":"2026-12-02T12:30:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"om1","timestamp":"2026-12-02T12:31:00Z","message":{"role":"assistant","model":"z-ai/glm-5:free","usage":{"input":800,"output":300,"totalTokens":1100}}}"#,
            "\n"
        ),
        noon + day + 1_900,
    );
    cfg.add_root(AgentId::Pi, root.join("pi-shared/sessions"));
    cfg.add_root(AgentId::Omp, root.join("pi-shared/sessions"));
    cfg.add_root(AgentId::Omp, root.join("omp/sessions"));

    write_db(
        &root.join("opencode/opencode.db"),
        &message_sql("oc_m1", "gpt-5", 1_796_216_400_000),
        noon + day + 4_000,
    );
    write_file(
        &root.join("opencode/storage/message/ses_1/msg_1.json"),
        r#"{"id":"msg_1","sessionID":"ses_1","role":"assistant","modelID":"gpt-5","tokens":{"input":5,"output":5},"time":{"completed":1796216460000}}"#,
        noon + day + 4_100,
    );
    cfg.add_root(AgentId::OpenCode, root.join("opencode/opencode.db"));
    cfg.add_root(AgentId::OpenCode, root.join("opencode/storage/message"));

    write_db(&root.join("hermes/state.db"), HERMES_SQL, noon + day);
    cfg.add_root(AgentId::Hermes, root.join("hermes/state.db"));

    write_file(
        &root.join("dsh/sessions/proj/dsh_s1/session.jsonl"),
        concat!(
            r#"{"type":"session","data":{"id":"dsh_s1","createdAt":1796220000000}}"#,
            "\n",
            r#"{"type":"assistant/message","timestamp":1796220010000,"data":{"turn":1,"step":1,"message":{"source":{"model":"deepseek-reasoner"}},"usage":{"inputTokens":4000,"cacheReadTokens":20000,"outputTokens":700,"reasoningTokens":200}}}"#,
            "\n"
        ),
        noon + day + 8_000,
    );
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));

    write_db(
        &root.join("kilo-cli/kilo.db"),
        &message_sql("kl_m1", "minimax/minimax-m2.5", 1_796_223_600_000),
        noon + day + 12_000,
    );
    write_file(
        &root.join("kilo-ide/task-1/ui_messages.json"),
        r#"[{"type":"say","say":"api_req_started","ts":"2026-12-02T14:30:00Z","text":"{\"tokensIn\":600,\"tokensOut\":150,\"cacheReads\":2400,\"cacheWrites\":0}"}]"#,
        noon + day + 12_100,
    );
    cfg.add_root(AgentId::Kilo, root.join("kilo-cli/kilo.db"));
    cfg.add_root(AgentId::Kilo, root.join("kilo-ide"));

    let claw = root.join("openclaw/agents");
    write_db(
        &claw.join("main/agent/openclaw-agent.sqlite"),
        &format!(
            "CREATE TABLE transcript_events (session_key TEXT, event_json TEXT, event_zstd BLOB);
             INSERT INTO transcript_events VALUES ('claw_s1', '{CLAW_SHARED_EVENT}', NULL);
             INSERT INTO transcript_events VALUES ('claw_s1', '{CLAW_CODEX_MIRROR}', NULL);"
        ),
        noon + day + 14_000,
    );
    write_file(
        &claw.join("main/sessions/claw_s1.jsonl"),
        &lines(&[CLAW_SHARED_EVENT.to_string()]),
        noon + day + 14_100,
    );
    cfg.add_root(AgentId::OpenClaw, claw);

    cfg
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
