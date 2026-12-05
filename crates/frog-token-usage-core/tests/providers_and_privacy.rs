#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::providers::collect_all;
use frog_token_usage_core::{
    price_tokens, scan, scan_budgeted, scan_with_cache, AgentId, HourlyRollup, LedgerProjection,
    PricingCatalog, ProjectionOptions, ScanBudget, ScanCache, ScanConfig, ScanOutput,
    SqliteScanStore, TokenCounts,
};
use rusqlite::Connection;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn agent_tokens(out: &ScanOutput, agent: AgentId) -> u64 {
    out.hourly
        .iter()
        .filter(|r| r.agent == agent)
        .map(|r| r.tokens.total())
        .sum()
}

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
    cfg.add_root(AgentId::Claude, root.join("claude/projects"));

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
    cfg.add_root(AgentId::Codex, root.join("codex/sessions"));
    cfg.add_root(AgentId::Codex, codex_arch);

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
    cfg.add_root(AgentId::Agy, agy_cli);
    cfg.add_root(AgentId::Agy, agy_ide);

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
    cfg.add_root(AgentId::Pi, root.join("pi-shared/sessions"));
    cfg.add_root(AgentId::Omp, root.join("pi-shared/sessions"));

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
    cfg.add_root(AgentId::Omp, root.join("omp/sessions"));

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
    cfg.add_root(AgentId::OpenCode, oc_dir);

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
    cfg.add_root(AgentId::Hermes, hermes_dir);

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
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));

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
            [r#"{"id":"kl_m1","session_id":"kl_s1","role":"assistant","modelID":"minimax/minimax-m2.5","tokens":{"input":1000,"output":250,"cache":{"read":3000,"write":0}},"time":{"created":1796223600000}}"#],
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
    cfg.add_root(AgentId::Kilo, kilo_cli_dir);
    cfg.add_root(AgentId::Kilo, root.join("kilo-ide"));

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
    cfg.add_root(AgentId::OpenClaw, root.join("openclaw/agents"));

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
    let opus_rate = PricingCatalog::builtin().rate("claude-opus-4-6").unwrap();
    assert_eq!(
        claude_row.api_value_micros,
        price_tokens(claude_row.tokens, opus_rate),
        "1000 input, 2000 cache write, 50000 cache read and 400 output at the table rate"
    );
    assert!(claude_row.api_value_micros > 0);

    assert_eq!(
        agent_tokens(&first, AgentId::Pi),
        4_800,
        "the session file under the shared Pi/OMP root is counted once, for Pi"
    );
    assert_eq!(agent_tokens(&first, AgentId::Omp), 1_100);
    assert!(first.diagnostics.duplicates_dropped >= 1);
    let kilo_models: Vec<&str> = first
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::Kilo)
        .map(|r| r.model.as_str())
        .collect();
    assert_eq!(
        kilo_models,
        vec!["unknown", "minimax-m2.5"],
        "a task without a structured model stays unknown; conversation text is never consulted"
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
    cfg.add_root(AgentId::Claude, tmp.path().join("projects"));
    let out = scan(&cfg).unwrap();
    let unpriced_sum: u64 = out.hourly.iter().map(|r| r.unpriced_tokens).sum();
    let total_sum: u64 = out.hourly.iter().map(|r| r.tokens.total()).sum();
    assert_eq!(unpriced_sum, 6_000);
    assert_eq!(total_sum, 9_500);
}

#[test]
fn dated_model_with_its_own_rate_is_reported_and_priced_under_its_dated_id() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("projects/p1");
    fs::create_dir_all(&dir).unwrap();
    let line = |request: &str, model: &str| {
        format!(
            r#"{{"type":"assistant","sessionId":"s1","requestId":"{request}","timestamp":"2026-12-02T10:00:00Z","message":{{"id":"m-{request}","model":"{model}","usage":{{"input_tokens":1000000,"output_tokens":1000000}}}}}}"#
        )
    };
    fs::write(
        dir.join("u.jsonl"),
        [
            line("r1", "gpt-4o-2024-05-13"),
            line("r2", "openai/GPT-4o-2024-05-13"),
            line("r3", "gpt-4o-2024-08-06"),
            line("r4", "gpt-4o"),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, tmp.path().join("projects"));

    let mut cache = ScanCache::default();
    let cold = scan_with_cache(&cfg, &mut cache).unwrap();
    let rows: Vec<(&str, u32, u64)> = cold
        .hourly
        .iter()
        .map(|r| (r.model.as_str(), r.turn_count, r.api_value_micros))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("gpt-4o", 2, 2 * (2_500_000 + 10_000_000)),
            ("gpt-4o-2024-05-13", 2, 2 * (5_000_000 + 15_000_000)),
        ]
    );
    let warm = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(warm.diagnostics.files_cached, 1);
    assert_eq!(warm.hourly, cold.hourly);
}

#[test]
fn one_hour_cache_writes_are_priced_at_the_one_hour_rate_inside_the_same_cache_write_count() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("projects/p1");
    fs::create_dir_all(&dir).unwrap();
    let line = |request: &str, model: &str, usage: &str| {
        format!(
            r#"{{"type":"assistant","sessionId":"s1","requestId":"{request}","timestamp":"2026-12-02T10:00:00Z","message":{{"id":"m-{request}","model":"{model}","usage":{{{usage}}}}}}}"#
        )
    };
    let split = r#""cache_creation_input_tokens":1000000,"cache_creation":{"ephemeral_5m_input_tokens":400000,"ephemeral_1h_input_tokens":600000}"#;
    fs::write(
        dir.join("u.jsonl"),
        [
            line("r1", "claude-sonnet-4-6", split),
            line(
                "r2",
                "claude-sonnet-4-6",
                r#""cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1000000}"#,
            ),
            line(
                "r3",
                "claude-sonnet-4-6",
                r#""cache_creation_input_tokens":1000000"#,
            ),
            line("r4", "gpt-5", split),
            line("r5", "model-without-a-rate", split),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, tmp.path().join("projects"));

    let catalog = PricingCatalog::builtin();
    let sonnet = catalog.rate("claude-sonnet-4-6").unwrap();
    assert_eq!(sonnet.cache_write_micros_per_1m, 3_750_000);
    assert_eq!(sonnet.cache_write_1h_micros_per_1m, 6_000_000);
    let gpt = catalog.rate("gpt-5").unwrap();
    assert_eq!(
        gpt.cache_write_1h_micros_per_1m, gpt.cache_write_micros_per_1m,
        "a model LiteLLM lists no one-hour rate for"
    );

    let store_dir = TempDir::new().unwrap();
    let mut store = SqliteScanStore::open(&store_dir.path().join("scan.db")).unwrap();
    let cold = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED)
        .unwrap()
        .output;
    let rows: Vec<(&str, u64, u64, u64)> = cold
        .hourly
        .iter()
        .map(|r| {
            (
                r.model.as_str(),
                r.tokens.cache_write,
                r.tokens.total(),
                r.api_value_micros,
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "claude-sonnet-4-6",
                3_000_000,
                3_000_000,
                (1_500_000 + 3_600_000) + 6_000_000 + 3_750_000
            ),
            ("gpt-5", 1_000_000, 1_000_000, gpt.cache_write_micros_per_1m),
            ("model-without-a-rate", 1_000_000, 1_000_000, 0),
        ]
    );
    let warm = scan_budgeted(&cfg, &mut store, ScanBudget::UNLIMITED)
        .unwrap()
        .output;
    assert_eq!(warm.diagnostics.files_cached, 1);
    assert_eq!(
        warm.hourly, cold.hourly,
        "the one-hour share survives the scan cache"
    );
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

struct Planted {
    model: String,
    id_seed: String,
    text: String,
    name: &'static str,
}

impl Planted {
    fn id(&self, n: u32) -> String {
        format!("{}-{n}", self.id_seed)
    }
}

fn planted_prose() -> String {
    "PLANTED-PROMPT refactor /home/alice/secret-proj/src/billing.rs then export token=hunter2 sk-ant-api03-PLANTEDKEY alice@example.com".to_string()
}

const PLANTED_MARKERS: [&str; 7] = [
    "planted",
    "hunter2",
    "alice",
    "secret-proj",
    "sk-ant",
    "example.com",
    "billing.rs",
];

fn jsonl(path: &Path, lines: &[serde_json::Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(path, body).unwrap();
}

fn planted_agy_generation(p: &Planted, response_id: &str) -> Vec<u8> {
    let mut usage = Vec::new();
    push_varint_field(&mut usage, 2, 300);
    push_varint_field(&mut usage, 3, 30);
    push_bytes_field(&mut usage, 11, response_id.as_bytes());
    let mut chat_model = Vec::new();
    push_bytes_field(&mut chat_model, 4, &usage);
    push_bytes_field(&mut chat_model, 17, p.text.as_bytes());
    push_bytes_field(&mut chat_model, 19, p.model.as_bytes());
    push_bytes_field(&mut chat_model, 20, p.text.as_bytes());
    push_bytes_field(&mut chat_model, 21, p.text.as_bytes());
    let mut root = Vec::new();
    push_bytes_field(&mut root, 1, &chat_model);
    push_bytes_field(&mut root, 8, p.text.as_bytes());
    root
}

fn planted_agy_step(response_id: &str) -> Vec<u8> {
    let mut ts = Vec::new();
    push_varint_field(&mut ts, 1, 1_796_212_800);
    let mut usage = Vec::new();
    push_bytes_field(&mut usage, 11, response_id.as_bytes());
    let mut meta = Vec::new();
    push_bytes_field(&mut meta, 1, &ts);
    push_bytes_field(&mut meta, 9, &usage);
    meta
}

fn message_db(path: &Path, p: &Planted, first_id: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL)",
        [],
    )
    .unwrap();
    let data = serde_json::json!({
        "id": p.id(first_id),
        "sessionID": p.id(first_id + 1),
        "role": "assistant",
        "modelID": p.model,
        "providerID": p.text,
        "system": p.text,
        "path": {"cwd": p.text, "root": p.text},
        "tokens": {"input": 70, "output": 7},
        "time": {"created": 1_796_216_400_000u64},
    });
    conn.execute(
        "INSERT INTO message VALUES (?1, ?2, ?3)",
        (p.id(first_id), p.id(first_id + 1), data.to_string()),
    )
    .unwrap();
}

fn planted_store(root: &Path, p: &Planted) -> ScanConfig {
    use serde_json::json;
    let mut cfg = ScanConfig::empty();
    let name = p.name;
    let quoted_usage = format!("{} \"usage\" \"token_count\" \"session\"", p.text);

    jsonl(
        &root.join(format!("claude/projects/{name}/{name}.jsonl")),
        &[
            json!({"type": "user", "sessionId": p.id(1), "cwd": p.text, "message": {"role": "user", "content": quoted_usage}}),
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

    jsonl(
        &root.join(format!("codex/sessions/{name}/rollout-{name}.jsonl")),
        &[
            json!({"type": "session_meta", "timestamp": "2026-12-02T11:00:00Z", "payload": {
                "id": p.id(6), "cwd": p.text, "instructions": p.text, "model": p.model,
                "git": {"branch": p.text, "repository_url": p.text},
            }}),
            json!({"type": "turn_context", "timestamp": "2026-12-02T11:00:05Z", "payload": {
                "turn_id": p.id(7), "model": p.model, "cwd": p.text, "summary": p.text,
            }}),
            json!({"type": "response_item", "timestamp": "2026-12-02T11:00:06Z", "payload": {
                "type": "message", "content": [{"type": "input_text", "text": quoted_usage}],
            }}),
            json!({"type": "event_msg", "timestamp": "2026-12-02T11:00:10Z", "payload": {
                "type": "token_count",
                "info": {"model": p.model, "total_token_usage": {"input_tokens": 900, "cached_input_tokens": 0, "output_tokens": 100}},
            }}),
        ],
    );
    cfg.add_root(AgentId::Codex, root.join("codex/sessions"));

    let agy_dir = root.join("agy");
    fs::create_dir_all(&agy_dir).unwrap();
    {
        let db = Connection::open(agy_dir.join(format!("{name}.db"))).unwrap();
        db.execute_batch(
            "
            CREATE TABLE steps (idx integer, step_type integer NOT NULL DEFAULT 0, metadata blob, step_payload blob, PRIMARY KEY (idx));
            CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY (idx));
            CREATE TABLE trajectory_metadata_blob (id text DEFAULT 'main', data blob, PRIMARY KEY (id));
            ",
        )
        .unwrap();
        let mut trajectory = Vec::new();
        push_bytes_field(&mut trajectory, 1, p.text.as_bytes());
        push_bytes_field(&mut trajectory, 3, p.text.as_bytes());
        db.execute(
            "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
            [trajectory],
        )
        .unwrap();
        db.execute(
            "INSERT INTO gen_metadata VALUES (1, ?1)",
            [planted_agy_generation(p, &p.id(8))],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (2, 15, ?1, ?2)",
            (planted_agy_step(&p.id(8)), p.text.as_bytes()),
        )
        .unwrap();
    }
    fs::write(
        agy_dir.join(format!("{name}.json")),
        json!({
            "createdAt": "2026-12-02T09:00:00Z",
            "title": p.text,
            "steps": [{"responseModel": p.model, "responseId": p.id(9), "text": p.text, "usage": {"inputTokens": 30, "outputTokens": 3}}],
        })
        .to_string(),
    )
    .unwrap();
    cfg.add_root(AgentId::Agy, agy_dir);

    for (agent_dir, base) in [("pi", 20), ("omp", 30)] {
        jsonl(
            &root.join(format!("{agent_dir}/sessions/{name}/{name}.jsonl")),
            &[
                json!({"type": "session", "version": 3, "id": p.id(base), "cwd": p.text, "timestamp": "2026-12-02T12:00:00Z"}),
                json!({"type": "message", "id": p.id(base + 1), "message": {"role": "user", "content": quoted_usage}}),
                json!({"type": "message", "id": p.id(base + 2), "timestamp": "2026-12-02T12:01:00Z", "message": {
                    "role": "assistant", "model": p.model, "provider": p.text,
                    "content": [{"type": "text", "text": p.text}],
                    "usage": {"input": 50, "output": 5, "totalTokens": 55},
                }}),
            ],
        );
    }
    cfg.add_root(AgentId::Pi, root.join("pi/sessions"));
    cfg.add_root(AgentId::Omp, root.join("omp/sessions"));

    message_db(&root.join("opencode/opencode.db"), p, 40);
    let oc_message = root.join(format!("opencode/storage/message/{name}/{name}.json"));
    fs::create_dir_all(oc_message.parent().unwrap()).unwrap();
    fs::write(
        &oc_message,
        json!({
            "id": p.id(42), "sessionID": p.id(43), "role": "assistant", "modelID": p.model,
            "system": p.text, "path": {"cwd": p.text},
            "tokens": {"input": 7, "output": 1}, "time": {"created": 1_796_216_400_000u64},
        })
        .to_string(),
    )
    .unwrap();
    cfg.add_root(AgentId::OpenCode, root.join("opencode"));

    let hermes_dir = root.join("hermes");
    fs::create_dir_all(&hermes_dir).unwrap();
    {
        let conn = Connection::open(hermes_dir.join("state.db")).unwrap();
        conn.execute_batch(
            "
            CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, title TEXT, system_prompt TEXT, cwd TEXT, started_at REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
            CREATE TABLE session_model_usage (session_id TEXT, model TEXT, billing_provider TEXT, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
            ",
        )
        .unwrap();
        for session in [p.id(50), p.id(51)] {
            conn.execute(
                "INSERT INTO sessions VALUES (?1, ?2, ?3, ?3, ?3, 1796205600.5, 300, 90, 0, 0, 0, 0, 0.01)",
                (session, &p.model, &p.text),
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO session_model_usage VALUES (?1, ?2, ?3, 2000, 500, 8000, 0, 100, 0.0, 0.02)",
            (p.id(50), &p.model, &p.text),
        )
        .unwrap();
    }
    cfg.add_root(AgentId::Hermes, hermes_dir);

    jsonl(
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

    message_db(&root.join("kilo-cli/kilo.db"), p, 70);
    let kilo_task = root.join(format!("kilo-ide/{name}"));
    fs::create_dir_all(&kilo_task).unwrap();
    fs::write(
        kilo_task.join("api_conversation_history.json"),
        json!([{"role": "user", "content": format!("<environment_details><model>{}</model></environment_details>", p.text)}])
            .to_string(),
    )
    .unwrap();
    fs::write(
        kilo_task.join("ui_messages.json"),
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

    let claw_event = |id: u32, with_codex: bool| {
        let mut event = json!({
            "type": "message", "id": p.id(id), "timestamp": "2026-12-02T15:00:00Z",
            "message": {"role": "assistant", "model": p.model, "content": p.text, "usage": {"input": 1500, "output": 400}},
        });
        if with_codex {
            event["codex"] = json!({"threadId": p.id(id + 1), "turnId": p.id(id + 2)});
        }
        event
    };
    let claw_agent = root.join(format!("openclaw/agents/{name}/agent"));
    fs::create_dir_all(&claw_agent).unwrap();
    {
        let conn = Connection::open(claw_agent.join("openclaw-agent.sqlite")).unwrap();
        conn.execute(
            "CREATE TABLE transcript_events (session_key TEXT, event_json TEXT, event_zstd BLOB)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transcript_events VALUES (?1, ?2, NULL)",
            (p.id(80), claw_event(81, true).to_string()),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transcript_events VALUES (?1, NULL, ?2)",
            (
                p.id(80),
                compress_to_vec(
                    claw_event(84, false).to_string().as_bytes(),
                    CompressionLevel::Fastest,
                ),
            ),
        )
        .unwrap();
    }
    jsonl(
        &root.join(format!("openclaw/agents/{name}/sessions/{name}.jsonl")),
        &[claw_event(85, false)],
    );
    cfg.add_root(AgentId::OpenClaw, root.join("openclaw/agents"));

    cfg
}

fn assert_nothing_planted(label: &str, output: &str) {
    let lower = output.to_lowercase();
    for marker in PLANTED_MARKERS {
        assert!(
            !lower.contains(marker),
            "`{marker}` reached {label}: {output}"
        );
    }
}

fn assert_store_text_never_reaches_output(p: &Planted) {
    let tmp = TempDir::new().unwrap();
    let cfg = planted_store(tmp.path(), p);

    let mut cache = ScanCache::default();
    let raw = collect_all(&cfg, &mut cache).unwrap();
    let mut agents: Vec<AgentId> = raw.records.iter().map(|r| r.agent).collect();
    agents.sort();
    agents.dedup();
    assert_eq!(
        agents,
        AgentId::ALL.to_vec(),
        "every provider must have produced events from the planted store"
    );
    assert_eq!(raw.records.len(), 18);

    let out = scan_with_cache(&cfg, &mut ScanCache::default()).unwrap();
    assert!(
        out.hourly.iter().all(|r| r.model == "unknown"),
        "{:?}",
        out.hourly
    );
    let ledger = LedgerProjection::from_rollups(
        &out.hourly,
        ProjectionOptions {
            now_ms: 1_796_256_000_000,
            tz_offset_minutes: 0,
            window_days: None,
            agent_filter: None,
        },
    );
    assert!(ledger.summary.tokens.total() > 0);

    assert_nothing_planted("events", &serde_json::to_string(&raw.records).unwrap());
    assert_nothing_planted("events (debug)", &format!("{:?}", raw.records));
    assert_nothing_planted(
        "collection diagnostics",
        &serde_json::to_string(&raw.diagnostics).unwrap(),
    );
    assert_nothing_planted("scan cache", &serde_json::to_string(&cache).unwrap());
    assert_nothing_planted("rollups", &serde_json::to_string(&out).unwrap());
    assert_nothing_planted("rollups (debug)", &format!("{out:?}"));
    assert_nothing_planted("report", &serde_json::to_string(&ledger).unwrap());
}

#[test]
fn planted_prompt_text_never_reaches_any_output() {
    assert_store_text_never_reaches_output(&Planted {
        model: planted_prose(),
        id_seed: planted_prose(),
        text: planted_prose(),
        name: "PLANTED-alice-secret-proj",
    });
}

#[test]
fn planted_paths_and_secrets_never_reach_any_output() {
    assert_store_text_never_reaches_output(&Planted {
        model: "/home/alice/secret-proj".to_string(),
        id_seed: "sk-ant-api03-PLANTEDKEY-hunter2".to_string(),
        text: planted_prose(),
        name: "PLANTED-hunter2",
    });
}

#[test]
fn identifiers_leave_the_parsers_as_digests_that_do_not_depend_on_where_the_store_is() {
    let planted = Planted {
        model: "claude-sonnet-4-6".to_string(),
        id_seed: "session-A".to_string(),
        text: planted_prose(),
        name: "store",
    };
    let observe = |root: &Path| {
        let cfg = planted_store(root, &planted);
        let mut records = collect_all(&cfg, &mut ScanCache::default())
            .unwrap()
            .records;
        records.sort_by(|a, b| (a.agent, &a.dedup_key).cmp(&(b.agent, &b.dedup_key)));
        let ids: Vec<_> = records
            .into_iter()
            .map(|r| (r.agent, r.session_id, r.dedup_key, r.codex_mirror_turn))
            .collect();
        (ids, scan(&cfg).unwrap().genesis_fingerprint)
    };
    let first_home = TempDir::new().unwrap();
    let second_home = TempDir::new().unwrap();
    let (ids, fingerprint) = observe(first_home.path());
    assert_eq!(
        (ids.clone(), fingerprint.clone()),
        observe(&second_home.path().join("moved/elsewhere")),
        "the same history under another path gives the same identifiers"
    );
    assert!(fingerprint.is_some());
    assert_eq!(ids.len(), 18);

    let is_digest = |id: &str| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    let mut mirrored = 0;
    for (_, session_id, dedup_key, mirror) in &ids {
        assert!(is_digest(session_id) && is_digest(dedup_key));
        if let Some((thread, turn)) = mirror {
            assert!(is_digest(thread) && is_digest(turn));
            mirrored += 1;
        }
    }
    assert!(
        mirrored >= 2,
        "Codex turns and their OpenClaw mirror carry digests too"
    );
}

fn claude_usage_line(request: &str, input: u64) -> String {
    format!(
        r#"{{"type":"assistant","sessionId":"s","requestId":"{request}","timestamp":"2026-12-02T10:00:00Z","message":{{"id":"m-{request}","model":"claude-sonnet-4-6","usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
    ) + "\n"
}

#[test]
fn cache_entry_is_replaced_when_the_file_grows_or_is_truncated() {
    use std::io::Write;

    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("projects/p");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("s.jsonl");
    fs::write(
        &file,
        claude_usage_line("r1", 100) + &claude_usage_line("r2", 200),
    )
    .unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, tmp.path().join("projects"));
    let mut cache = ScanCache::default();

    let first = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(agent_tokens(&first, AgentId::Claude), 302);
    assert_eq!(first.diagnostics.files_scanned, 1);

    let unchanged = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(unchanged.hourly, first.hourly);
    assert_eq!(unchanged.diagnostics.files_cached, 1);
    assert_eq!(unchanged.diagnostics.files_scanned, 0);

    fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(claude_usage_line("r3", 400).as_bytes())
        .unwrap();
    let grown = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(agent_tokens(&grown, AgentId::Claude), 703);
    assert_eq!(grown.diagnostics.files_cached, 0);
    assert_eq!(grown.diagnostics.files_scanned, 1);

    fs::write(&file, claude_usage_line("r1", 100)).unwrap();
    let truncated = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(agent_tokens(&truncated, AgentId::Claude), 101);
    assert_eq!(truncated.diagnostics.files_cached, 0);
    assert_eq!(cache.entries.len(), 1);
}

#[test]
fn zstd_compressed_session_reads_like_plain_jsonl() {
    let tmp = TempDir::new().unwrap();
    let session = |id: &str| {
        format!(
            concat!(
                r#"{{"type":"session","data":{{"id":"{id}","createdAt":1796220000000}}}}"#,
                "\n",
                r#"{{"type":"assistant/message","timestamp":1796220010000,"data":{{"turn":1,"step":1,"message":{{"source":{{"model":"deepseek-v3.2"}}}},"usage":{{"inputTokens":4000,"cacheReadTokens":20000,"outputTokens":700,"reasoningTokens":200}}}}}}"#,
                "\n",
                r#"{{"type":"assistant/message","timestamp":1796220020000,"data":{{"turn":1,"step":2,"message":{{"source":{{"model":"deepseek-v3.2"}}}},"usage":{{"inputTokens":100,"outputTokens":10}}}}}}"#,
            ),
            id = id
        )
    };
    let plain_dir = tmp.path().join("sessions/proj/plain");
    let packed_dir = tmp.path().join("sessions/proj/packed");
    fs::create_dir_all(&plain_dir).unwrap();
    fs::create_dir_all(&packed_dir).unwrap();
    fs::write(plain_dir.join("session.jsonl"), session("plain")).unwrap();
    fs::write(
        packed_dir.join("session.jsonl.zstd"),
        compress_to_vec(session("packed").as_bytes(), CompressionLevel::Fastest),
    )
    .unwrap();

    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Dsh, tmp.path().join("sessions"));
    let out = scan(&cfg).unwrap();
    let rows: Vec<&HourlyRollup> = out
        .hourly
        .iter()
        .filter(|r| r.agent == AgentId::Dsh)
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session_count, 2);
    assert_eq!(rows[0].turn_count, 4);
    assert_eq!(rows[0].tokens.total(), 2 * (24_700 + 110));
    assert_eq!(rows[0].tokens.reasoning, 400);
    assert!(out.diagnostics.skipped.is_empty());
}

#[test]
fn local_calendar_day_follows_the_timezone_offset() {
    const DEC_2: i64 = 20_789;
    let rollup = |hour_utc: i64, input: u64| HourlyRollup {
        hour_utc,
        agent: AgentId::Claude,
        model: "claude-sonnet-4-6".to_string(),
        tokens: TokenCounts {
            input,
            ..TokenCounts::default()
        },
        unpriced_tokens: 0,
        api_value_micros: input,
        turn_count: 1,
        session_count: 1,
        active_seconds: 60,
    };
    let rollups = [rollup(DEC_2 * 24 + 23, 100), rollup((DEC_2 + 1) * 24, 10)];
    let days = |tz_offset_minutes: i32| -> Vec<(String, u64)> {
        LedgerProjection::from_rollups(
            &rollups,
            ProjectionOptions {
                now_ms: ((DEC_2 + 1) * 24 + 12) * 3_600_000,
                tz_offset_minutes,
                window_days: None,
                agent_filter: None,
            },
        )
        .daily
        .into_iter()
        .map(|d| (d.date, d.tokens.total()))
        .collect()
    };
    let day = |date: &str, total: u64| (date.to_string(), total);

    assert_eq!(days(0), vec![day("2026-12-02", 100), day("2026-12-03", 10)]);
    assert_eq!(days(120), vec![day("2026-12-03", 110)]);
    assert_eq!(days(330), vec![day("2026-12-03", 110)]);
    assert_eq!(
        days(-90),
        vec![day("2026-12-02", 110), day("2026-12-03", 0)]
    );
    assert_eq!(days(60), vec![day("2026-12-03", 110)]);
    assert_eq!(days(-1), vec![day("2026-12-02", 110), day("2026-12-03", 0)]);

    let shifted = LedgerProjection::from_rollups(
        &rollups,
        ProjectionOptions {
            now_ms: ((DEC_2 + 1) * 24 + 12) * 3_600_000,
            tz_offset_minutes: 120,
            window_days: Some(1),
            agent_filter: None,
        },
    );
    assert_eq!(shifted.summary.tokens.total(), 110);
    assert_eq!(shifted.summary.active_days, 1);
    assert!(
        shifted.voiceprint_24x30[1][29] > 0,
        "23:00 UTC is 01:00 local"
    );
    assert!(
        shifted.voiceprint_24x30[2][29] > 0,
        "00:00 UTC is 02:00 local"
    );
}
