#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::{
    scan, scan_with_cache, AgentId, LedgerProjection, ProjectionOptions, ScanCache, ScanConfig,
    TokenCounts,
};
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        buf.push(b);
        if v == 0 {
            break;
        }
    }
}

fn push_bytes_field(buf: &mut Vec<u8>, field_no: u64, payload: &[u8]) {
    push_varint(buf, (field_no << 3) | 2);
    push_varint(buf, payload.len() as u64);
    buf.extend_from_slice(payload);
}

fn push_varint_field(buf: &mut Vec<u8>, field_no: u64, val: u64) {
    push_varint(buf, field_no << 3);
    push_varint(buf, val);
}

fn encode_agy_gen_blob(model: &str, resp_id: &str, ts_secs: u64, tokens: TokenCounts) -> Vec<u8> {
    let mut ts_inner = Vec::new();
    push_varint_field(&mut ts_inner, 1, ts_secs);
    let mut field9 = Vec::new();
    push_bytes_field(&mut field9, 4, &ts_inner);

    let mut usage = Vec::new();
    push_varint_field(&mut usage, 2, tokens.input);
    push_varint_field(&mut usage, 3, tokens.billed_output_total());
    push_varint_field(&mut usage, 4, tokens.cache_write);
    push_varint_field(&mut usage, 5, tokens.cache_read);
    push_varint_field(&mut usage, 9, tokens.reasoning);
    push_bytes_field(&mut usage, 11, resp_id.as_bytes());

    let mut chat_model = Vec::new();
    push_bytes_field(&mut chat_model, 4, &usage);
    push_bytes_field(&mut chat_model, 9, &field9);
    push_bytes_field(&mut chat_model, 19, model.as_bytes());

    let mut root = Vec::new();
    push_bytes_field(&mut root, 1, &chat_model);
    root
}

#[test]
fn ten_agents_ingest_deduplicate_and_price_accurately() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let mut cfg = ScanConfig::empty();

    let claude_dir = root.join("claude/projects/demo");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("s1.jsonl"),
        concat!(
            r#"{"type":"assistant","sessionId":"cs1","requestId":"r1","timestamp":"2026-12-02T10:00:00Z","message":{"id":"m1","model":"claude-opus-4-6-20260501","usage":{"input_tokens":1000,"cache_creation_input_tokens":2000,"cache_read_input_tokens":50000,"output_tokens":100}}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"cs1","requestId":"r1","timestamp":"2026-12-02T10:00:02Z","message":{"id":"m1","model":"claude-opus-4-6-20260501","usage":{"input_tokens":1000,"cache_creation_input_tokens":2000,"cache_read_input_tokens":50000,"output_tokens":400}}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"cs1","requestId":"r_incomplete","timestamp":"2026-12-02T10:01:00Z","message":{"id":"m2""#
        ),
    )
    .unwrap();
    cfg.claude_roots.push(root.join("claude/projects"));

    let codex_live = root.join("codex/sessions/2026/12");
    let codex_arch = root.join("codex/archived_sessions");
    fs::create_dir_all(&codex_live).unwrap();
    fs::create_dir_all(&codex_arch).unwrap();
    let rollout_content = concat!(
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
    fs::write(codex_live.join("rollout-1.jsonl"), rollout_content).unwrap();
    fs::write(codex_arch.join("rollout-1-copy.jsonl"), rollout_content).unwrap();
    cfg.codex_roots.push(root.join("codex/sessions"));
    cfg.codex_roots.push(codex_arch);

    let agy_cli = root.join("agy-cli");
    let agy_ide = root.join("agy-ide");
    fs::create_dir_all(&agy_cli).unwrap();
    fs::create_dir_all(&agy_ide).unwrap();
    for dir in [&agy_cli, &agy_ide] {
        let db = Connection::open(dir.join("conv1.db")).unwrap();
        db.execute("CREATE TABLE gen_metadata (data BLOB NOT NULL)", [])
            .unwrap();
        let blob = encode_agy_gen_blob(
            "gemini-3-pro",
            "agy_resp_shared_1",
            1_796_212_800,
            TokenCounts {
                input: 3_000,
                cache_write: 500,
                cache_read: 12_000,
                output: 600,
                reasoning: 300,
            },
        );
        db.execute("INSERT INTO gen_metadata (data) VALUES (?1)", [blob])
            .unwrap();
    }
    cfg.agy_roots.push(agy_cli);
    cfg.agy_roots.push(agy_ide);

    let shared_pi_dir = root.join("pi-shared/sessions/proj");
    fs::create_dir_all(&shared_pi_dir).unwrap();
    fs::write(
        shared_pi_dir.join("s1.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"pm1","timestamp":"2026-12-02T12:01:00Z","message":{"role":"assistant","model":"claude-sonnet-4-6","usage":{"input":500,"output":200,"cacheRead":4000,"cacheWrite":100,"totalTokens":4800}}}"#,
            "\n"
        ),
    )
    .unwrap();
    cfg.pi_roots.push(root.join("pi-shared/sessions"));
    cfg.omp_roots.push(root.join("pi-shared/sessions"));

    let omp_only = root.join("omp/sessions/proj");
    fs::create_dir_all(&omp_only).unwrap();
    fs::write(
        omp_only.join("omp1.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"omp_s1","timestamp":"2026-12-02T12:30:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"om1","timestamp":"2026-12-02T12:31:00Z","message":{"role":"assistant","model":"z-ai/glm-5:free","usage":{"input":800,"output":300,"cacheRead":0,"cacheWrite":0,"totalTokens":1100}}}"#,
            "\n"
        ),
    )
    .unwrap();
    cfg.omp_roots.push(root.join("omp/sessions"));

    let oc_dir = root.join("opencode");
    fs::create_dir_all(&oc_dir).unwrap();
    {
        let conn = Connection::open(oc_dir.join("opencode.db")).unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            (
                "oc_m1",
                "oc_s1",
                r#"{"id":"oc_m1","role":"assistant","modelID":"qwen3-coder-plus","tokens":{"input":1200,"output":350,"reasoning":50,"cache":{"read":6000,"write":200}},"time":{"created":1796216400000}}"#,
            ),
        )
        .unwrap();
    }
    cfg.opencode_roots.push(oc_dir);

    let hermes_dir = root.join("hermes");
    fs::create_dir_all(&hermes_dir).unwrap();
    {
        let conn = Connection::open(hermes_dir.join("state.db")).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, started_at TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
            CREATE TABLE session_model_usage (session_id TEXT, model TEXT, billing_provider TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
            ",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES ('hm_s1', 'kimi-k2.5', '2026-12-02T13:00:00Z', 99999, 99999, 0, 0, 0, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_model_usage VALUES ('hm_s1', 'kimi-k2.5', 'moonshot', 2000, 500, 8000, 0, 100, 0.0, 0.0)",
            [],
        )
        .unwrap();
    }
    cfg.hermes_roots.push(hermes_dir);

    let dsh_dir = root.join("dsh/sessions/proj/dsh_s1");
    fs::create_dir_all(&dsh_dir).unwrap();
    fs::write(
        dsh_dir.join("session.jsonl"),
        concat!(
            r#"{"type":"session","data":{"id":"dsh_s1","createdAt":1796220000000}}"#,
            "\n",
            r#"{"type":"assistant/message","timestamp":1796220010000,"data":{"turn":1,"step":1,"message":{"source":{"model":"deepseek-v3.2"}},"usage":{"inputTokens":4000,"cacheReadTokens":20000,"outputTokens":700,"reasoningTokens":200}}}"#,
            "\n"
        ),
    )
    .unwrap();
    cfg.dsh_roots.push(root.join("dsh/sessions"));

    let kilo_cli_dir = root.join("kilo-cli");
    let kilo_ide_dir = root.join("kilo-ide/task-1");
    fs::create_dir_all(&kilo_cli_dir).unwrap();
    fs::create_dir_all(&kilo_ide_dir).unwrap();
    {
        let conn = Connection::open(kilo_cli_dir.join("kilo.db")).unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('kl_m1', 'kl_s1', ?1)",
            [r#"{"id":"kl_m1","session_id":"kl_s1","role":"assistant","modelID":"minimax/m2.5","tokens":{"input":1000,"output":250,"cache":{"read":3000,"write":0}},"time":{"created":1796223600000}}"#],
        )
        .unwrap();
    }
    fs::write(
        kilo_ide_dir.join("api_conversation_history.json"),
        "<environment_details><model>claude-haiku-4-5</model></environment_details>",
    )
    .unwrap();
    fs::write(
        kilo_ide_dir.join("ui_messages.json"),
        r#"[{"type":"say","say":"api_req_started","ts":"2026-12-02T14:30:00Z","text":"{\"tokensIn\":600,\"tokensOut\":150,\"cacheReads\":2400,\"cacheWrites\":0}"}]"#,
    )
    .unwrap();
    cfg.kilo_roots.push(kilo_cli_dir);
    cfg.kilo_roots.push(root.join("kilo-ide"));

    let claw_agent_dir = root.join("openclaw/agents/main/agent");
    let claw_sess_dir = root.join("openclaw/agents/main/sessions");
    fs::create_dir_all(&claw_agent_dir).unwrap();
    fs::create_dir_all(&claw_sess_dir).unwrap();
    let shared_event = r#"{"type":"message","id":"ocw_ev1","timestamp":"2026-12-02T15:00:00Z","message":{"role":"assistant","model":"grok-4","usage":{"input":1500,"output":400,"cacheRead":5000,"cacheWrite":0,"totalTokens":6900}}}"#;
    let codex_mirror_event = r#"{"type":"message","id":"ocw_mirror","timestamp":"2026-12-02T11:00:10Z","codex":{"threadId":"cx_thread_1","turnId":"turn_1"},"message":{"role":"assistant","model":"gpt-5.4","usage":{"input":2000,"output":1000,"cacheRead":8000,"cacheWrite":0,"totalTokens":11000}}}"#;
    {
        let conn = Connection::open(claw_agent_dir.join("openclaw-agent.sqlite")).unwrap();
        conn.execute(
            "CREATE TABLE transcript_events (session_key TEXT, event_json TEXT, event_zstd BLOB)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transcript_events VALUES ('claw_s1', ?1, NULL)",
            [shared_event],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transcript_events VALUES ('claw_s1', ?1, NULL)",
            [codex_mirror_event],
        )
        .unwrap();
    }
    fs::write(
        claw_sess_dir.join("claw_s1.jsonl"),
        format!("{shared_event}\n"),
    )
    .unwrap();
    cfg.openclaw_roots.push(root.join("openclaw/agents"));

    let mut cache = ScanCache::default();
    let first = scan_with_cache(&cfg, &mut cache).unwrap();
    assert!(first.genesis_fingerprint.is_some());

    let agents_present: Vec<AgentId> = {
        let mut v: Vec<AgentId> = first.hourly.iter().map(|r| r.agent).collect();
        v.sort();
        v.dedup();
        v
    };
    assert_eq!(agents_present, AgentId::ALL.to_vec());

    let claude_row = first
        .hourly
        .iter()
        .find(|r| r.agent == AgentId::Claude)
        .unwrap();
    assert_eq!(claude_row.tokens.output, 400);
    assert_eq!(claude_row.turn_count, 1);
    assert_eq!(claude_row.model, "claude-opus-4-6");
    assert_eq!(
        claude_row.api_value_micros,
        5_000 + 12_500 + 25_000 + 10_000,
        "1000 input, 2000 cache write, 50000 cache read and 400 output at 5 / 6.25 / 0.50 / 25"
    );

    let codex_tokens: u64 = first
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::Codex)
        .map(|r| r.tokens.total())
        .sum();
    assert_eq!(codex_tokens, 27_500);

    let agy_rows: Vec<_> = first
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::Agy)
        .collect();
    assert_eq!(agy_rows.len(), 1);
    assert_eq!(agy_rows[0].tokens.output, 600);
    assert_eq!(agy_rows[0].tokens.reasoning, 300);

    let claw_rows: Vec<_> = first
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::OpenClaw)
        .collect();
    assert_eq!(claw_rows.len(), 1);
    assert_eq!(claw_rows[0].tokens.total(), 6_900);

    let encoded_cache = serde_json::to_vec(&cache).unwrap();
    let mut decoded_cache: ScanCache = serde_json::from_slice(&encoded_cache).unwrap();
    let second = scan_with_cache(&cfg, &mut decoded_cache).unwrap();
    assert_eq!(first.hourly, second.hourly);
    assert!(second.diagnostics.files_cached > 0);

    let now_ms = 1_796_256_000_000i64;
    let utc_proj = LedgerProjection::from_rollups(
        &first.hourly,
        ProjectionOptions {
            now_ms,
            tz_offset_minutes: 0,
            window_days: Some(30),
            agent_filter: None,
        },
    );
    let cst_proj = LedgerProjection::from_rollups(
        &first.hourly,
        ProjectionOptions {
            now_ms,
            tz_offset_minutes: 480,
            window_days: Some(30),
            agent_filter: None,
        },
    );
    assert_eq!(
        utc_proj.summary.tokens.total(),
        cst_proj.summary.tokens.total()
    );
    assert_eq!(
        utc_proj.summary.api_value_micros,
        cst_proj.summary.api_value_micros
    );
    assert_eq!(utc_proj.voiceprint_24x30.len(), 24);
    assert_eq!(utc_proj.voiceprint_24x30[0].len(), 30);
}

#[test]
fn unpriced_models_never_distort_priced_totals() {
    let tmp = TempDir::new().unwrap();
    let claude_dir = tmp.path().join("projects/p1");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(
        claude_dir.join("u.jsonl"),
        concat!(
            r#"{"type":"assistant","sessionId":"s1","requestId":"r1","timestamp":"2026-12-02T10:00:00Z","message":{"id":"m1","model":"internal-company-fine-tune-v9","usage":{"input_tokens":5000,"output_tokens":1000}}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s1","requestId":"r2","timestamp":"2026-12-02T10:05:00Z","message":{"id":"m2","model":"ollama/qwen3:32b","usage":{"input_tokens":3000,"output_tokens":500}}}"#,
            "\n"
        ),
    )
    .unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.claude_roots.push(tmp.path().join("projects"));
    let out = scan(&cfg).unwrap();
    let unpriced_sum: u64 = out.hourly.iter().map(|r| r.unpriced_tokens).sum();
    let total_sum: u64 = out.hourly.iter().map(|r| r.tokens.total()).sum();
    assert_eq!(unpriced_sum, 6_000);
    assert_eq!(total_sum, 9_500);
}

#[test]
fn repository_sources_contain_no_secrets_or_personal_paths() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().and_then(Path::parent).unwrap();
    let forbidden = ["sk-ant-", "sk-proj-", "ghp_", "/Users/", "/home/"];
    let mut stack = vec![repo_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "target" || name == ".git" || name == "providers_and_privacy.rs" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(text) = fs::read_to_string(&p) {
                for pat in forbidden {
                    assert!(
                        !text.contains(pat),
                        "{} contains forbidden pattern `{pat}`",
                        p.display()
                    );
                }
            }
        }
    }
}
