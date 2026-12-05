#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::util::{open_sqlite_snapshot, parse_rfc3339_ms};
use frog_token_usage_core::{
    price_tokens, scan, scan_with_cache, AgentId, PricingCatalog, ScanCache, ScanConfig,
    ScanOutput, SkipCounts, SkipReason, TokenCounts, MAX_PLAUSIBLE_TOKENS,
};
use rusqlite::Connection;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn hour(rfc3339: &str) -> i64 {
    parse_rfc3339_ms(rfc3339).unwrap() / 3_600_000
}

fn skips(out: &ScanOutput, agent: AgentId) -> SkipCounts {
    out.diagnostics
        .agents
        .iter()
        .find(|a| a.agent == agent)
        .map(|a| a.skipped)
        .unwrap_or_default()
}

fn tokens(out: &ScanOutput, agent: AgentId) -> u64 {
    out.hourly
        .iter()
        .filter(|r| r.agent == agent)
        .map(|r| r.tokens.total())
        .sum()
}

fn hours(out: &ScanOutput, agent: AgentId) -> Vec<(i64, u64)> {
    out.hourly
        .iter()
        .filter(|r| r.agent == agent)
        .map(|r| (r.hour_utc, r.tokens.total()))
        .collect()
}

fn claude_line(request: &str, timestamp: Option<&str>, input: &str) -> String {
    let timestamp = timestamp.map_or(String::new(), |t| format!(r#""timestamp":"{t}","#));
    format!(
        r#"{{"type":"assistant","sessionId":"s","requestId":"{request}",{timestamp}"message":{{"id":"m-{request}","model":"claude-sonnet-4-6","usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
    )
}

fn write_lines(path: &Path, lines: &[String]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

fn claude_config(root: &Path) -> ScanConfig {
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, root.to_path_buf());
    cfg
}

fn listing(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut entries: Vec<(String, Vec<u8>)> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    entries.sort();
    entries
}

fn names(dir: &Path) -> Vec<String> {
    listing(dir).into_iter().map(|(name, _)| name).collect()
}

#[test]
fn files_over_the_byte_limit_are_counted() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    write_lines(
        &root.join("p/small.jsonl"),
        &[claude_line("r1", Some("2026-12-02T10:00:00Z"), "100")],
    );
    let big: Vec<String> = (0..20)
        .map(|i| claude_line(&format!("b{i}"), Some("2026-12-02T10:00:00Z"), "100"))
        .collect();
    write_lines(&root.join("p/big.jsonl"), &big);

    let mut cfg = claude_config(&root);
    cfg.max_file_bytes = 1_024;
    let out = scan(&cfg).unwrap();

    assert_eq!(tokens(&out, AgentId::Claude), 101);
    assert_eq!(skips(&out, AgentId::Claude).file_too_large, 1);
    assert_eq!(
        skips(&out, AgentId::Claude).get(SkipReason::FileTooLarge),
        1
    );
    assert_eq!(out.diagnostics.skipped.file_too_large, 1);
    assert_eq!(out.diagnostics.files_skipped, 1);
    assert_eq!(out.diagnostics.files_scanned, 1);
}

fn opencode_db(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("opencode.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);
        INSERT INTO message VALUES ('m1', 's1', 1796216400000, '{"id":"m1","role":"assistant","modelID":"qwen3-coder-plus","tokens":{"input":1200,"output":350,"reasoning":50,"cache":{"read":6000,"write":200}},"time":{"created":1796216400000}}');
        INSERT INTO message VALUES ('m2', 's1', 1796220000000, '{"id":"m2","role":"assistant","modelID":"qwen3-coder-plus","tokens":{"input":10,"output":5}}');
        "#,
    )
    .unwrap();
    path
}

#[test]
fn sqlite_databases_have_their_own_size_limit() {
    let tmp = TempDir::new().unwrap();
    let db = opencode_db(&tmp.path().join("opencode"));
    let db_len = fs::metadata(&db).unwrap().len();

    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::OpenCode, tmp.path().join("opencode"));
    cfg.max_file_bytes = 1_024;
    assert!(db_len > cfg.max_file_bytes);
    let out = scan(&cfg).unwrap();
    assert_eq!(tokens(&out, AgentId::OpenCode), 7_815);
    assert!(skips(&out, AgentId::OpenCode).is_empty());
    assert_eq!(
        hours(&out, AgentId::OpenCode),
        vec![(498_949, 7_800), (498_950, 15)],
        "a row without time.created uses the time_created column"
    );

    cfg.max_sqlite_bytes = 1_024;
    let out = scan(&cfg).unwrap();
    assert_eq!(tokens(&out, AgentId::OpenCode), 0);
    assert_eq!(skips(&out, AgentId::OpenCode).file_too_large, 1);
}

#[test]
fn files_beyond_the_per_agent_cap_are_counted() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    for name in ["a", "b", "c"] {
        write_lines(
            &root.join(format!("p/{name}.jsonl")),
            &[claude_line(name, Some("2026-12-02T10:00:00Z"), "100")],
        );
    }
    let mut cfg = claude_config(&root);
    cfg.max_files_per_agent = 2;
    let out = scan(&cfg).unwrap();
    assert_eq!(tokens(&out, AgentId::Claude), 202);
    assert_eq!(skips(&out, AgentId::Claude).over_file_cap, 1);
    assert_eq!(out.diagnostics.files_skipped, 1);
}

#[cfg(unix)]
#[test]
fn symlinked_root_is_followed_once_and_links_below_it_are_not() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let store = tmp.path().join("store/projects");
    write_lines(
        &store.join("p/inside.jsonl"),
        &[claude_line("in", Some("2026-12-02T10:00:00Z"), "100")],
    );
    let outside = tmp.path().join("outside");
    write_lines(
        &outside.join("q/outside.jsonl"),
        &[claude_line("out", Some("2026-12-02T10:00:00Z"), "5000")],
    );
    symlink(
        outside.join("q/outside.jsonl"),
        store.join("p/linked.jsonl"),
    )
    .unwrap();
    symlink(outside.join("q"), store.join("linked-dir")).unwrap();

    let root_link = tmp.path().join("root-link");
    symlink(&store, &root_link).unwrap();
    let dangling = tmp.path().join("dangling-root");
    symlink(tmp.path().join("missing-target"), &dangling).unwrap();

    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, root_link);
    cfg.add_root(AgentId::Claude, dangling);
    cfg.add_root(AgentId::Claude, tmp.path().join("does-not-exist"));
    cfg.add_root(AgentId::Claude, store.clone());
    let out = scan(&cfg).unwrap();

    assert_eq!(tokens(&out, AgentId::Claude), 101);
    let skipped = skips(&out, AgentId::Claude);
    assert_eq!(skipped.symlink_not_followed, 2);
    assert_eq!(skipped.symlink_root_unresolved, 1);
    assert_eq!(skipped.total(), 3);
    assert_eq!(
        out.diagnostics.duplicates_dropped, 0,
        "a root reached both directly and through a link is walked once"
    );
}

#[test]
fn untimestamped_events_take_the_previous_timestamp_and_ignore_file_mtime() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    let file = root.join("p/s.jsonl");
    write_lines(
        &file,
        &[
            claude_line("r0", None, "1000"),
            claude_line("r1", Some("2026-12-02T10:59:00Z"), "100"),
            claude_line("r2", None, "10"),
            claude_line("r3", Some("not a time"), "20"),
        ],
    );
    let cfg = claude_config(&root);
    let first = scan(&cfg).unwrap();
    assert_eq!(
        hours(&first, AgentId::Claude),
        vec![(hour("2026-12-02T10:00:00Z"), 133)]
    );
    assert_eq!(skips(&first, AgentId::Claude).untimestamped_event, 1);

    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    let second = scan(&cfg).unwrap();
    assert_eq!(first.hourly, second.hourly);
    assert_eq!(first.genesis_fingerprint, second.genesis_fingerprint);
}

struct ProviderFixtures {
    _tmp: TempDir,
    cfg: ScanConfig,
}

fn provider_fixtures(anchored: bool) -> ProviderFixtures {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let mut cfg = ScanConfig::empty();

    let mut pi = Vec::new();
    if anchored {
        pi.push(
            r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#
                .to_string(),
        );
    } else {
        pi.push(r#"{"type":"session","version":3,"id":"pi_s1"}"#.to_string());
    }
    pi.push(r#"{"type":"message","id":"pm1","message":{"role":"assistant","model":"claude-sonnet-4-6","usage":{"input":500,"output":200,"totalTokens":700}}}"#.to_string());
    write_lines(&root.join("pi/sessions/proj/s1.jsonl"), &pi);
    cfg.add_root(AgentId::Pi, root.join("pi/sessions"));

    let mut codex = Vec::new();
    if anchored {
        codex.push(r#"{"type":"session_meta","timestamp":"2026-12-02T11:00:00Z","payload":{"id":"cx1","model":"gpt-5.4"}}"#.to_string());
    } else {
        codex.push(
            r#"{"type":"session_meta","payload":{"id":"cx1","model":"gpt-5.4"}}"#.to_string(),
        );
    }
    codex.push(r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":100}}}}"#.to_string());
    write_lines(&root.join("codex/sessions/rollout-1.jsonl"), &codex);
    cfg.add_root(AgentId::Codex, root.join("codex/sessions"));

    let mut dsh = Vec::new();
    if anchored {
        dsh.push(
            r#"{"type":"session","data":{"id":"dsh_s1","createdAt":1796220000000}}"#.to_string(),
        );
    } else {
        dsh.push(r#"{"type":"session","data":{"id":"dsh_s1"}}"#.to_string());
    }
    dsh.push(r#"{"type":"assistant/message","data":{"turn":1,"step":1,"message":{"source":{"model":"deepseek-v3.2"}},"usage":{"inputTokens":40,"outputTokens":7}}}"#.to_string());
    write_lines(&root.join("dsh/sessions/proj/dsh_s1/session.jsonl"), &dsh);
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));

    let kilo_first = if anchored {
        r#"{"type":"say","say":"text","ts":1796223600000}"#
    } else {
        r#"{"type":"say","say":"text"}"#
    };
    let kilo_dir = root.join("kilo/task-1");
    fs::create_dir_all(&kilo_dir).unwrap();
    fs::write(
        kilo_dir.join("ui_messages.json"),
        format!(
            r#"[{kilo_first},{{"type":"say","say":"api_req_started","text":"{{\"tokensIn\":600,\"tokensOut\":150,\"model\":\"claude-haiku-4-5\"}}"}}]"#
        ),
    )
    .unwrap();
    cfg.add_root(AgentId::Kilo, root.join("kilo"));

    let mut claw = Vec::new();
    if anchored {
        claw.push(r#"{"type":"message","id":"e1","timestamp":"2026-12-02T15:00:00Z","message":{"role":"assistant","model":"grok-4","usage":{"input":10,"output":5}}}"#.to_string());
    }
    claw.push(r#"{"type":"message","id":"e2","message":{"role":"assistant","model":"grok-4","usage":{"input":20,"output":6}}}"#.to_string());
    write_lines(
        &root.join("openclaw/agents/main/sessions/claw.jsonl"),
        &claw,
    );
    cfg.add_root(AgentId::OpenClaw, root.join("openclaw/agents"));

    let oc_msg = root.join("opencode/storage/message/ses_1");
    fs::create_dir_all(&oc_msg).unwrap();
    let oc_time = if anchored {
        r#","time":{"completed":1796216400000}"#
    } else {
        ""
    };
    fs::write(
        oc_msg.join("msg_1.json"),
        format!(
            r#"{{"id":"msg_1","sessionID":"ses_1","role":"assistant","modelID":"qwen3-coder-plus","tokens":{{"input":5,"output":5}}{oc_time}}}"#
        ),
    )
    .unwrap();
    cfg.add_root(AgentId::OpenCode, root.join("opencode/storage/message"));

    let hermes_dir = root.join("hermes");
    fs::create_dir_all(&hermes_dir).unwrap();
    let started_at = if anchored { "1796205600.5" } else { "NULL" };
    Connection::open(hermes_dir.join("state.db"))
        .unwrap()
        .execute_batch(&format!(
            "
            CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, started_at REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
            INSERT INTO sessions VALUES ('hm_s1', 'kimi-k2.5', {started_at}, 300, 90, 0, 0, 0, 0, 0);
            "
        ))
        .unwrap();
    cfg.add_root(AgentId::Hermes, hermes_dir);

    ProviderFixtures { _tmp: tmp, cfg }
}

const ANCHORABLE_AGENTS: [AgentId; 7] = [
    AgentId::Pi,
    AgentId::Codex,
    AgentId::Dsh,
    AgentId::Kilo,
    AgentId::OpenClaw,
    AgentId::OpenCode,
    AgentId::Hermes,
];

#[test]
fn events_without_any_in_file_timestamp_are_dropped_and_counted() {
    let fixtures = provider_fixtures(false);
    let out = scan(&fixtures.cfg).unwrap();
    assert!(out.hourly.is_empty(), "{:?}", out.hourly);
    for agent in ANCHORABLE_AGENTS {
        assert_eq!(
            skips(&out, agent).untimestamped_event,
            1,
            "{} must report its dropped event",
            agent.slug()
        );
    }
    assert_eq!(out.diagnostics.skipped.untimestamped_event, 7);
    assert_eq!(out.diagnostics.files_skipped, 0);
}

#[test]
fn events_without_their_own_timestamp_use_the_session_anchor() {
    let fixtures = provider_fixtures(true);
    let out = scan(&fixtures.cfg).unwrap();
    assert!(out.diagnostics.skipped.is_empty(), "{:?}", out.diagnostics);
    let expected = [
        (AgentId::Pi, hour("2026-12-02T12:00:00Z"), 700),
        (AgentId::Codex, hour("2026-12-02T11:00:00Z"), 1_000),
        (AgentId::Dsh, 498_950, 47),
        (AgentId::Kilo, 498_951, 750),
        (AgentId::OpenClaw, hour("2026-12-02T15:00:00Z"), 41),
        (AgentId::OpenCode, 498_949, 10),
        (AgentId::Hermes, hour("2026-12-02T10:00:00Z"), 390),
    ];
    for (agent, hour_utc, total) in expected {
        assert_eq!(
            hours(&out, agent),
            vec![(hour_utc, total)],
            "{}",
            agent.slug()
        );
    }
}

#[test]
fn implausible_token_counts_drop_the_event() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    let at_cap = MAX_PLAUSIBLE_TOKENS.to_string();
    let over_cap = (MAX_PLAUSIBLE_TOKENS + 1).to_string();
    write_lines(
        &root.join("p/s.jsonl"),
        &[
            claude_line("r1", Some("2026-12-02T10:00:00Z"), "1e30"),
            claude_line("r2", Some("2026-12-02T10:00:00Z"), &over_cap),
            claude_line("r3", Some("2026-12-02T10:00:00Z"), &at_cap),
            claude_line("r4", Some("2026-12-02T10:00:00Z"), "100"),
        ],
    );
    let mut cfg = claude_config(&root);

    let codex_total = |n: &str| {
        format!(
            r#"{{"type":"event_msg","timestamp":"2026-12-02T11:00:10Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{n},"cached_input_tokens":0,"output_tokens":0}}}}}}}}"#
        )
    };
    write_lines(
        &tmp.path().join("codex/rollout-1.jsonl"),
        &[
            codex_total("1000"),
            codex_total("1e30"),
            codex_total("3000"),
        ],
    );
    cfg.add_root(AgentId::Codex, tmp.path().join("codex"));

    let out = scan(&cfg).unwrap();
    assert_eq!(
        tokens(&out, AgentId::Claude),
        MAX_PLAUSIBLE_TOKENS + 1 + 101
    );
    assert_eq!(skips(&out, AgentId::Claude).implausible_token_count, 2);
    assert_eq!(tokens(&out, AgentId::Codex), 3_000);
    assert_eq!(skips(&out, AgentId::Codex).implausible_token_count, 1);
}

#[test]
fn oversize_lines_and_truncated_zstd_are_attributed_and_survive_the_cache() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    write_lines(
        &root.join("p/s.jsonl"),
        &[
            format!(
                r#"{{"type":"user","message":{{"content":"{}"}}}}"#,
                "x".repeat(4_096)
            ),
            claude_line("r1", Some("2026-12-02T10:00:00Z"), "100"),
        ],
    );
    let mut cfg = claude_config(&root);
    cfg.max_line_bytes = 1_024;

    let codex_total = |n: u64| {
        format!(
            r#"{{"type":"event_msg","timestamp":"2026-12-02T11:00:10Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{n},"cached_input_tokens":0,"output_tokens":0}}}}}}}}"#
        )
    };
    let rollout: String = (1..=50u64).map(|n| codex_total(n * 100) + "\n").collect();
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("rollout-1.jsonl.zst"),
        compress_to_vec(rollout.as_bytes(), CompressionLevel::Fastest),
    )
    .unwrap();
    cfg.add_root(AgentId::Codex, codex_dir);
    cfg.max_zstd_decoded_bytes = rollout.len() / 2;

    let mut cache = ScanCache::default();
    let first = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(tokens(&first, AgentId::Claude), 101);
    assert_eq!(skips(&first, AgentId::Claude).oversize_line, 1);
    assert_eq!(skips(&first, AgentId::Codex).truncated_zstd, 1);
    let decoded_codex = tokens(&first, AgentId::Codex);
    assert!((2_000..5_000).contains(&decoded_codex), "{decoded_codex}");
    assert_eq!(first.diagnostics.files_skipped, 0);

    let second = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(second.diagnostics.files_cached, 2);
    assert_eq!(second.hourly, first.hourly);
    assert_eq!(second.diagnostics.agents, {
        let mut expected = first.diagnostics.agents.clone();
        for agent in &mut expected {
            agent.files_cached = agent.files_scanned;
            agent.files_scanned = 0;
        }
        expected
    });

    cfg.max_zstd_decoded_bytes = rollout.len();
    let full = scan(&cfg).unwrap();
    assert_eq!(tokens(&full, AgentId::Codex), 5_000);
    assert!(skips(&full, AgentId::Codex).is_empty());
}

#[test]
fn unreadable_files_are_reported_instead_of_looking_empty() {
    let tmp = TempDir::new().unwrap();
    let agy = tmp.path().join("agy");
    fs::create_dir_all(&agy).unwrap();
    fs::write(
        agy.join("garbage.db"),
        b"this is not a sqlite database at all",
    )
    .unwrap();
    fs::write(agy.join("export.json"), b"{ not json").unwrap();
    let kilo = tmp.path().join("kilo/task-1");
    fs::create_dir_all(&kilo).unwrap();
    fs::write(kilo.join("ui_messages.json"), b"[ truncated").unwrap();

    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Agy, agy);
    cfg.add_root(AgentId::Kilo, tmp.path().join("kilo"));
    let out = scan(&cfg).unwrap();
    assert!(out.hourly.is_empty());
    assert_eq!(skips(&out, AgentId::Agy).unreadable, 2);
    assert_eq!(skips(&out, AgentId::Kilo).unreadable, 1);
    assert_eq!(out.diagnostics.files_scanned, 0);
    assert_eq!(out.diagnostics.files_skipped, 3);
}

fn message_table_sql(model: &str) -> String {
    format!(
        r#"
        CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
        INSERT INTO message VALUES ('m1', 's1', '{{"id":"m1","role":"assistant","modelID":"{model}","tokens":{{"input":1000,"output":250}},"time":{{"created":1796223600000}}}}');
        "#
    )
}

const AGY_JSON_SQL: &str = r#"
    CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY (idx));
    INSERT INTO gen_metadata VALUES (1, '{"responseModel":"gemini-3-pro","timestamp":1796212800,"usage":{"inputTokens":3000,"outputTokens":600,"responseId":"r1"}}');
"#;

const HERMES_SQL: &str = "
    CREATE TABLE sessions (id TEXT PRIMARY KEY, model TEXT, started_at REAL, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, reasoning_tokens INTEGER, actual_cost_usd REAL, estimated_cost_usd REAL);
    INSERT INTO sessions VALUES ('hm_s1', 'kimi-k2.5', 1796205600.5, 300, 90, 0, 0, 0, 0, 0);
";

const OPENCLAW_SQL: &str = r#"
    CREATE TABLE transcript_events (session_key TEXT, event_json TEXT, event_zstd BLOB);
    INSERT INTO transcript_events VALUES ('claw_s1', '{"type":"message","id":"e1","timestamp":"2026-12-02T15:00:00Z","message":{"role":"assistant","model":"grok-4","usage":{"input":1500,"output":400}}}', NULL);
"#;

fn sqlite_fixtures(root: &Path) -> (ScanConfig, Vec<(AgentId, PathBuf, String, u64)>) {
    let fixtures = vec![
        (
            AgentId::Agy,
            root.join("agy/conv.db"),
            AGY_JSON_SQL.to_string(),
            3_600,
        ),
        (
            AgentId::OpenCode,
            root.join("opencode/opencode.db"),
            message_table_sql("qwen3-coder-plus"),
            1_250,
        ),
        (
            AgentId::Hermes,
            root.join("hermes/state.db"),
            HERMES_SQL.to_string(),
            390,
        ),
        (
            AgentId::Kilo,
            root.join("kilo/kilo.db"),
            message_table_sql("minimax/m2.5"),
            1_250,
        ),
        (
            AgentId::OpenClaw,
            root.join("openclaw/main/agent/openclaw-agent.sqlite"),
            OPENCLAW_SQL.to_string(),
            1_900,
        ),
    ];
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Agy, root.join("agy"));
    cfg.add_root(AgentId::OpenCode, root.join("opencode"));
    cfg.add_root(AgentId::Hermes, root.join("hermes"));
    cfg.add_root(AgentId::Kilo, root.join("kilo"));
    cfg.add_root(AgentId::OpenClaw, root.join("openclaw"));
    for (_, path, _, _) in &fixtures {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    (cfg, fixtures)
}

#[test]
fn scanning_wal_mode_databases_leaves_their_directories_byte_for_byte_unchanged() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("store #1 %41 ü?");
    let (cfg, fixtures) = sqlite_fixtures(&root);
    for (_, path, sql, _) in &fixtures {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch(sql).unwrap();
        drop(conn);
        let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            names(path.parent().unwrap()),
            vec![file_name],
            "the fixture starts as a WAL-mode database with no side files"
        );
        assert_eq!(
            &fs::read(path).unwrap()[18..20],
            &[2, 2],
            "WAL journal mode header"
        );
    }
    let before: Vec<_> = fixtures
        .iter()
        .map(|(_, path, _, _)| listing(path.parent().unwrap()))
        .collect();

    let out = scan(&cfg).unwrap();

    for (agent, _, _, expected) in &fixtures {
        assert_eq!(tokens(&out, *agent), *expected, "{}", agent.slug());
    }
    assert!(out.diagnostics.skipped.is_empty(), "{:?}", out.diagnostics);
    let after: Vec<_> = fixtures
        .iter()
        .map(|(_, path, _, _)| listing(path.parent().unwrap()))
        .collect();
    assert_eq!(before, after);
}

#[test]
fn live_wal_is_read_from_a_private_snapshot_without_touching_the_store() {
    let tmp = TempDir::new().unwrap();
    let (mut cfg, fixtures) = sqlite_fixtures(tmp.path());
    let mut writers = Vec::new();
    for (_, path, sql, _) in &fixtures {
        let writer = Connection::open(path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        writer.execute_batch(sql).unwrap();
        let mut wal = path.clone().into_os_string();
        wal.push("-wal");
        assert!(
            fs::metadata(&wal).unwrap().len() > 0,
            "the rows exist only in the write-ahead log"
        );
        writers.push(writer);
    }
    let before: Vec<_> = fixtures
        .iter()
        .map(|(_, path, _, _)| listing(path.parent().unwrap()))
        .collect();

    let out = scan(&cfg).unwrap();
    for (agent, _, _, expected) in &fixtures {
        assert_eq!(tokens(&out, *agent), *expected, "{}", agent.slug());
    }
    assert!(out.diagnostics.skipped.is_empty(), "{:?}", out.diagnostics);

    cfg.max_file_bytes = 1_024;
    let skipped = scan(&cfg).unwrap();
    assert!(skipped.hourly.is_empty());
    for (agent, _, _, _) in &fixtures {
        assert_eq!(skips(&skipped, *agent).sqlite_busy, 1, "{}", agent.slug());
    }
    assert_eq!(skipped.diagnostics.files_skipped, 5);

    let after: Vec<_> = fixtures
        .iter()
        .map(|(_, path, _, _)| listing(path.parent().unwrap()))
        .collect();
    assert_eq!(before, after);
    drop(writers);
}

#[test]
fn wal_snapshot_scratch_directory_is_private_and_removed() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("state.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer.execute_batch(HERMES_SQL).unwrap();

    let snapshot = open_sqlite_snapshot(&path, 1 << 20).unwrap();
    let scratch = snapshot.scratch_dir().unwrap().to_path_buf();
    assert!(scratch.is_dir());
    assert!(!scratch.starts_with(tmp.path()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&scratch).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let rows: i64 = snapshot
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1);
    drop(snapshot);
    assert!(!scratch.exists());

    drop(writer);
    let immutable = open_sqlite_snapshot(&path, 0).unwrap();
    assert!(immutable.scratch_dir().is_none());
}

#[test]
fn database_with_a_rollback_journal_in_progress_is_skipped() {
    let tmp = TempDir::new().unwrap();
    let (cfg, fixtures) = sqlite_fixtures(tmp.path());
    let (_, path, sql, _) = &fixtures[2];
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
    let mut journal = path.clone().into_os_string();
    journal.push("-journal");
    fs::write(&journal, b"hot journal").unwrap();

    let out = scan(&cfg).unwrap();
    assert!(out.hourly.is_empty());
    assert_eq!(skips(&out, AgentId::Hermes).sqlite_busy, 1);
    assert_eq!(fs::read(&journal).unwrap(), b"hot journal");
}

#[test]
fn value_taken_from_agent_recorded_cost_is_reported_apart_from_table_value() {
    let tmp = TempDir::new().unwrap();
    let pi_message = |id: &str, model: &str, cost: &str| {
        format!(
            r#"{{"type":"message","id":"{id}","timestamp":"2026-12-02T12:01:00Z","message":{{"role":"assistant","model":"{model}","usage":{{"input":1000000,"output":0,"totalTokens":1000000,"cost":{cost}}}}}}}"#
        )
    };
    write_lines(
        &tmp.path().join("pi/proj/s1.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#
                .to_string(),
            pi_message("m1", "no-table-row-model", r#"{"total":0.25}"#),
            pi_message("m2", "no-table-row-model", "0.5"),
            pi_message("m3", "claude-sonnet-4-6", "99.0"),
            pi_message("m4", "no-table-row-model", "0"),
            pi_message("m5", "local/no-table-row-model", "7.0"),
        ],
    );
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Pi, tmp.path().join("pi"));
    let out = scan(&cfg).unwrap();

    let value: u64 = out.hourly.iter().map(|r| r.api_value_micros).sum();
    let table_value = price_tokens(
        TokenCounts {
            input: 1_000_000,
            ..TokenCounts::default()
        },
        PricingCatalog::builtin().rate("claude-sonnet-4-6").unwrap(),
    );
    assert!(table_value > 0 && table_value != 99_000_000);
    assert_eq!(value, 750_000 + table_value);
    assert_eq!(out.diagnostics.agent_reported_value_micros, 750_000);
    let pi = out
        .diagnostics
        .agents
        .iter()
        .find(|a| a.agent == AgentId::Pi)
        .unwrap();
    assert_eq!(pi.agent_reported_value_micros, 750_000);
    let unpriced: u64 = out.hourly.iter().map(|r| r.unpriced_tokens).sum();
    assert_eq!(
        unpriced, 1_000_000,
        "the event with neither a rate nor a cost"
    );
}

#[test]
fn undecodable_lines_are_counted_and_ordinary_non_usage_lines_are_not() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    let file = root.join("p/s.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut body: Vec<u8> = Vec::new();
    for line in [
        br#"{"type":"user","message":{"content":"a line without the usage marker"}}"#.as_slice(),
        br#"{"type":"user","message":{"content":"cut short and never parsed"#.as_slice(),
        br#"{"type":"summary","note":"valid JSON that mentions \"usage\" but is no event"}"#
            .as_slice(),
        br#"{"type":"assistant","message":{"usage":{"input_tokens":5,"output_tokens""#.as_slice(),
        b"{\"type\":\"assistant\",\"note\":\"\xff\xfe\"}".as_slice(),
        b"\xff\xfe\xfd".as_slice(),
        claude_line("r1", Some("2026-12-02T10:00:00Z"), "100").as_bytes(),
    ] {
        body.extend_from_slice(line);
        body.push(b'\n');
    }
    body.extend_from_slice(br#"{"type":"assistant","message":{"usage":{"input_tokens":5}"#);
    fs::write(&file, body).unwrap();

    let cfg = claude_config(&root);
    let mut cache = ScanCache::default();
    let first = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(tokens(&first, AgentId::Claude), 101);
    let skipped = skips(&first, AgentId::Claude);
    assert_eq!(
        skipped.invalid_json, 1,
        "only the line that carries the usage marker and is not JSON; the unfinished last line is still being written"
    );
    assert_eq!(
        skipped.invalid_utf8, 2,
        "a line that is not UTF-8 cannot be examined at all"
    );
    assert_eq!(skipped.total(), 3);
    assert_eq!(first.diagnostics.skipped, skipped);
    assert_eq!(first.diagnostics.files_skipped, 0);

    let second = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(second.diagnostics.files_cached, 1);
    assert_eq!(skips(&second, AgentId::Claude), skipped);
}

#[test]
fn every_parser_counts_the_usage_records_it_cannot_decode() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let mut cfg = ScanConfig::empty();
    let not_usage = r#"{"type":"note","text":"cut short"#.to_string();

    write_lines(
        &root.join("pi/sessions/proj/s1.jsonl"),
        &[
            r#"{"type":"session","version":3,"id":"pi_s1","timestamp":"2026-12-02T12:00:00Z"}"#
                .to_string(),
            not_usage.clone(),
            r#"{"type":"message","id":"pm1","message":{"role":"assistant","usage":{"input":500,"#
                .to_string(),
        ],
    );
    cfg.add_root(AgentId::Pi, root.join("pi/sessions"));

    write_lines(
        &root.join("codex/sessions/rollout-1.jsonl"),
        &[
            not_usage.clone(),
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"#
                .to_string(),
        ],
    );
    cfg.add_root(AgentId::Codex, root.join("codex/sessions"));

    write_lines(
        &root.join("dsh/sessions/proj/dsh_s1/session.jsonl"),
        &[
            not_usage.clone(),
            r#"{"type":"assistant/message","data":{"usage":{"inputTokens":40,"#.to_string(),
        ],
    );
    cfg.add_root(AgentId::Dsh, root.join("dsh/sessions"));

    let kilo_dir = root.join("kilo/task-1");
    fs::create_dir_all(&kilo_dir).unwrap();
    fs::write(
        kilo_dir.join("ui_messages.json"),
        r#"[{"type":"say","say":"text","ts":1796223600000,"text":"{prose, not JSON"},{"type":"say","say":"api_req_started","ts":1796223600000,"text":"{\"tokensIn\":600,"}]"#,
    )
    .unwrap();
    cfg.add_root(AgentId::Kilo, root.join("kilo"));

    write_lines(
        &root.join("openclaw/agents/main/sessions/claw.jsonl"),
        &[
            not_usage,
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":20,"#.to_string(),
        ],
    );
    let claw_db = root.join("openclaw/agents/main/agent/openclaw-agent.sqlite");
    fs::create_dir_all(claw_db.parent().unwrap()).unwrap();
    let conn = Connection::open(&claw_db).unwrap();
    conn.execute_batch(
        "CREATE TABLE transcript_events (session_key TEXT, event_json TEXT, event_zstd BLOB);",
    )
    .unwrap();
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
    drop(conn);
    cfg.add_root(AgentId::OpenClaw, root.join("openclaw/agents"));

    let opencode = root.join("opencode/opencode.db");
    fs::create_dir_all(opencode.parent().unwrap()).unwrap();
    Connection::open(&opencode)
        .unwrap()
        .execute_batch(
            r#"
            CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
            INSERT INTO message VALUES ('m1', 's1', '{"id":"m1","role":"assistant","tokens":{"input":1000,');
            "#,
        )
        .unwrap();
    cfg.add_root(AgentId::OpenCode, root.join("opencode"));

    let agy = root.join("agy/conv.db");
    fs::create_dir_all(agy.parent().unwrap()).unwrap();
    Connection::open(&agy)
        .unwrap()
        .execute_batch(
            r#"
            CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY (idx));
            INSERT INTO gen_metadata VALUES (1, '{"responseModel":"gemini-3-pro","usage":{"inputTokens":3000,');
            "#,
        )
        .unwrap();
    cfg.add_root(AgentId::Agy, root.join("agy"));

    let out = scan(&cfg).unwrap();
    assert!(out.hourly.is_empty(), "{:?}", out.hourly);
    for (agent, invalid_json, invalid_utf8) in [
        (AgentId::Pi, 1, 0),
        (AgentId::Codex, 1, 0),
        (AgentId::Dsh, 1, 0),
        (AgentId::Kilo, 1, 0),
        (AgentId::OpenClaw, 2, 1),
        (AgentId::OpenCode, 1, 0),
        (AgentId::Agy, 1, 0),
    ] {
        let skipped = skips(&out, agent);
        assert_eq!(skipped.invalid_json, invalid_json, "{}", agent.slug());
        assert_eq!(skipped.invalid_utf8, invalid_utf8, "{}", agent.slug());
        assert_eq!(
            skipped.total(),
            invalid_json + invalid_utf8,
            "{}",
            agent.slug()
        );
    }
    assert_eq!(out.diagnostics.files_skipped, 0);
}

#[test]
fn events_dated_1970_or_earlier_or_more_than_48_hours_ahead_are_dropped_and_counted() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    write_lines(
        &root.join("p/s.jsonl"),
        &[
            claude_line("now", Some("2026-12-02T11:00:00Z"), "100"),
            claude_line("limit", Some("2026-12-04T12:00:00Z"), "1000"),
            claude_line("past-limit", Some("2026-12-04T12:00:00.001Z"), "10000"),
            claude_line("far", Some("9999-12-31T23:59:59Z"), "100000"),
            claude_line("epoch", Some("1970-01-01T00:00:00Z"), "1000000"),
            claude_line("before", Some("1969-07-20T20:17:00Z"), "10000000"),
        ],
    );
    let mut cfg = claude_config(&root);
    let hermes_dir = tmp.path().join("hermes");
    fs::create_dir_all(&hermes_dir).unwrap();
    Connection::open(hermes_dir.join("state.db"))
        .unwrap()
        .execute_batch(&HERMES_SQL.replace("1796205600.5", "4102444800.0"))
        .unwrap();
    cfg.add_root(AgentId::Hermes, hermes_dir);

    let now_ms = parse_rfc3339_ms("2026-12-02T12:00:00Z").unwrap();
    cfg.now_unix_ms = Some(now_ms);
    let mut cache = ScanCache::default();
    let out = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(
        tokens(&out, AgentId::Claude),
        101 + 1_001,
        "an event exactly 48 hours ahead of the scan's clock is kept"
    );
    let claude = skips(&out, AgentId::Claude);
    assert_eq!(claude.future_timestamp, 2);
    assert_eq!(claude.pre_epoch_timestamp, 2);
    assert_eq!(claude.total(), 4);
    assert_eq!(tokens(&out, AgentId::Hermes), 0);
    assert_eq!(skips(&out, AgentId::Hermes).future_timestamp, 1);
    assert_eq!(out.diagnostics.skipped.future_timestamp, 3);
    assert_eq!(out.diagnostics.skipped.pre_epoch_timestamp, 2);
    assert_eq!(out.diagnostics.events_counted, 2);
    assert_eq!(out.diagnostics.files_skipped, 0);

    cfg.now_unix_ms = Some(now_ms + 1);
    let later = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(later.diagnostics.files_cached, 2);
    assert_eq!(
        tokens(&later, AgentId::Claude),
        101 + 1_001 + 10_001,
        "the bound follows the clock of each scan, also for a file served from the cache"
    );
    assert_eq!(skips(&later, AgentId::Claude).future_timestamp, 1);

    cfg.now_unix_ms = None;
    let system_clock = scan(&cfg).unwrap();
    assert_eq!(skips(&system_clock, AgentId::Claude).future_timestamp, 1);
    assert_eq!(skips(&system_clock, AgentId::Claude).pre_epoch_timestamp, 2);
}

#[cfg(unix)]
#[test]
fn only_stale_scratch_directories_of_this_tool_are_removed_from_the_temp_directory() {
    use frog_token_usage_core::util::remove_stale_scratch_dirs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    let base = TempDir::new().unwrap();
    let now = SystemTime::now();
    let two_days_ago = now - Duration::from_secs(2 * 86_400);
    let make = |name: &str, files: &[&str], mode: u32, modified: SystemTime| -> PathBuf {
        let dir = base.path().join(name);
        fs::create_dir(&dir).unwrap();
        for file in files {
            fs::write(dir.join(file), b"synthetic").unwrap();
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        fs::File::open(&dir)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        dir
    };
    let snapshot = ["snapshot.db", "snapshot.db-wal", "snapshot.db-shm"];

    let stale = make(
        "frog-token-usage-4242-0-123456789",
        &snapshot,
        0o700,
        two_days_ago,
    );
    let stale_and_empty = make("frog-token-usage-4242-1-5", &[], 0o700, two_days_ago);
    let kept = [
        make("frog-token-usage-4242-2-123456789", &snapshot, 0o700, now),
        make(
            "frog-token-usage-4242-3-1",
            &["snapshot.db", "notes.txt"],
            0o700,
            two_days_ago,
        ),
        make("frog-token-usage-4242-4-1", &snapshot, 0o755, two_days_ago),
        make("frog-token-usage-4242-5", &snapshot, 0o700, two_days_ago),
        make(
            "frog-token-usage-4242-6-7-8",
            &snapshot,
            0o700,
            two_days_ago,
        ),
        make(
            "frog-token-usage-4242-9-12x",
            &snapshot,
            0o700,
            two_days_ago,
        ),
        make(
            "frog-token-usage-cli-test-4242-json",
            &snapshot,
            0o700,
            two_days_ago,
        ),
        make("frog-token-usage--1-2", &snapshot, 0o700, two_days_ago),
        make(
            "other-frog-token-usage-1-2-3",
            &snapshot,
            0o700,
            two_days_ago,
        ),
    ];
    let holds_a_directory = base.path().join("frog-token-usage-4242-10-1");
    fs::create_dir_all(holds_a_directory.join("snapshot.db")).unwrap();
    fs::set_permissions(&holds_a_directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::File::open(&holds_a_directory)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();
    let plain_file = base.path().join("frog-token-usage-4242-11-1");
    fs::write(&plain_file, b"synthetic").unwrap();
    fs::File::options()
        .write(true)
        .open(&plain_file)
        .unwrap()
        .set_modified(two_days_ago)
        .unwrap();
    let link_target = make("link-target", &snapshot, 0o700, two_days_ago);
    let link = base.path().join("frog-token-usage-4242-12-1");
    symlink(&link_target, &link).unwrap();

    assert_eq!(remove_stale_scratch_dirs(base.path(), now), 2);
    assert!(!stale.exists());
    assert!(!stale_and_empty.exists());
    for dir in kept.iter().chain([&holds_a_directory, &link_target]) {
        assert!(dir.is_dir(), "{} must be left alone", dir.display());
    }
    assert!(plain_file.is_file());
    assert!(fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(names(&link_target).len(), 3);
    assert_eq!(
        names(&kept[1]),
        ["notes.txt", "snapshot.db"],
        "a directory holding anything else is not touched, not even its snapshot file"
    );

    assert_eq!(remove_stale_scratch_dirs(base.path(), now), 0);
    assert_eq!(
        remove_stale_scratch_dirs(&base.path().join("missing"), now),
        0
    );
}
