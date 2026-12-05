#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{
    price_tokens, scan, scan_budgeted, scan_with_cache, AgentId, HourlyRollup, LedgerProjection,
    PricingCatalog, ProjectionOptions, ScanBudget, ScanCache, ScanConfig, ScanDiagnostics,
    ScanOutput, SqliteScanStore, TokenCounts, COUNTING_REVISION, PRICING_SNAPSHOT_DATE,
    SCHEMA_VERSION,
};
use rusqlite::Connection;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use std::fs;
use support::{agent_tokens, push_bytes_field, push_varint_field};
use tempfile::TempDir;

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
fn stores_of_many_agents_are_read_deduplicated_across_agents_and_priced_together() {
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
        ProjectionOptions::new(now_ms).with_window_days(Some(30)),
    );
    let cst_proj = LedgerProjection::from_rollups(
        &first.hourly,
        ProjectionOptions::new(now_ms)
            .with_tz_offset_minutes(480)
            .with_window_days(Some(30)),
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
    assert_eq!(cache.len(), 1);
}

#[test]
fn counting_revision_is_the_version_cached_files_are_kept_under() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let mut cache = ScanCache::default();
    let cold = scan_with_cache(&cfg, &mut cache).unwrap();
    let files = cold.diagnostics.files_scanned;
    assert!(files > 0);

    let mut serialized = serde_json::to_value(&cache).unwrap();
    let entries = serialized["entries"].as_object_mut().unwrap();
    assert_eq!(entries.len() as u64, files);
    for entry in entries.values_mut() {
        assert_eq!(
            entry["schema"], COUNTING_REVISION,
            "a scan stores what it parsed under the revision the crate publishes"
        );
    }
    let mut same_revision: ScanCache = serde_json::from_value(serialized.clone()).unwrap();
    let warm = scan_with_cache(&cfg, &mut same_revision).unwrap();
    assert_eq!(warm.diagnostics.files_cached, files);

    for entry in serialized["entries"].as_object_mut().unwrap().values_mut() {
        entry["schema"] = (COUNTING_REVISION - 1).into();
    }
    let mut earlier_revision: ScanCache = serde_json::from_value(serialized).unwrap();
    let reread = scan_with_cache(&cfg, &mut earlier_revision).unwrap();
    assert_eq!(
        (
            reread.diagnostics.files_cached,
            reread.diagnostics.files_scanned
        ),
        (0, files),
        "a release that raises the revision reads every file again"
    );
    assert_eq!(reread.hourly, cold.hourly);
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
fn output_rebuilt_from_stored_rows_serializes_like_the_output_of_a_scan() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("projects/p");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("s.jsonl"), claude_usage_line("r1", 100)).unwrap();
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, tmp.path().join("projects"));
    let scanned = scan(&cfg).unwrap();
    assert_eq!(scanned.schema_version, SCHEMA_VERSION);
    assert_eq!(scanned.pricing_snapshot_date, PRICING_SNAPSHOT_DATE);

    let stored: Vec<HourlyRollup> =
        serde_json::from_str(&serde_json::to_string(&scanned.hourly).unwrap()).unwrap();
    let mut rebuilt = ScanOutput::new(stored);
    assert_eq!(rebuilt.genesis_fingerprint, None);
    assert_eq!(rebuilt.diagnostics, ScanDiagnostics::default());
    rebuilt.genesis_fingerprint = scanned.genesis_fingerprint.clone();
    rebuilt.diagnostics = scanned.diagnostics.clone();
    assert_eq!(rebuilt, scanned);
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
            ProjectionOptions::new(((DEC_2 + 1) * 24 + 12) * 3_600_000)
                .with_tz_offset_minutes(tz_offset_minutes),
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
        ProjectionOptions::new(((DEC_2 + 1) * 24 + 12) * 3_600_000)
            .with_tz_offset_minutes(120)
            .with_window_days(Some(1)),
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
