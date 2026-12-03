#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::{scan, AgentId, ScanConfig, ScanOutput, SkipCounts, SkipReason};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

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
