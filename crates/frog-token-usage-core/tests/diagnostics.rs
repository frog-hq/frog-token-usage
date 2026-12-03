#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::util::parse_rfc3339_ms;
use frog_token_usage_core::{
    scan, scan_with_cache, AgentId, ScanCache, ScanConfig, ScanOutput, SkipCounts, SkipReason,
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
    cfg.claude_roots.push(root.to_path_buf());
    cfg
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
    cfg.opencode_roots.push(tmp.path().join("opencode"));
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
    cfg.claude_roots.push(root_link);
    cfg.claude_roots.push(dangling);
    cfg.claude_roots.push(tmp.path().join("does-not-exist"));
    cfg.claude_roots.push(store.clone());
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
    cfg.pi_roots.push(root.join("pi/sessions"));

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
    cfg.codex_roots.push(root.join("codex/sessions"));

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
    cfg.dsh_roots.push(root.join("dsh/sessions"));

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
    cfg.kilo_roots.push(root.join("kilo"));

    let mut claw = Vec::new();
    if anchored {
        claw.push(r#"{"type":"message","id":"e1","timestamp":"2026-12-02T15:00:00Z","message":{"role":"assistant","model":"grok-4","usage":{"input":10,"output":5}}}"#.to_string());
    }
    claw.push(r#"{"type":"message","id":"e2","message":{"role":"assistant","model":"grok-4","usage":{"input":20,"output":6}}}"#.to_string());
    write_lines(
        &root.join("openclaw/agents/main/sessions/claw.jsonl"),
        &claw,
    );
    cfg.openclaw_roots.push(root.join("openclaw/agents"));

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
    cfg.opencode_roots
        .push(root.join("opencode/storage/message"));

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
    cfg.hermes_roots.push(hermes_dir);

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
    cfg.codex_roots.push(codex_dir);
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
    cfg.agy_roots.push(agy);
    cfg.kilo_roots.push(tmp.path().join("kilo"));
    let out = scan(&cfg).unwrap();
    assert!(out.hourly.is_empty());
    assert_eq!(skips(&out, AgentId::Agy).unreadable, 2);
    assert_eq!(skips(&out, AgentId::Kilo).unreadable, 1);
    assert_eq!(out.diagnostics.files_scanned, 0);
    assert_eq!(out.diagnostics.files_skipped, 3);
}
