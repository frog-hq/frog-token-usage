#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::{price_tokens, PricingCatalog, TokenCounts};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "frog-token-usage-cli-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_frog-token-usage"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .output()
        .unwrap()
}

fn planted_text() -> String {
    format!(
        "PLANTED prompt: deploy /{}/alice/secret-proj with token=hunter2 and {}-api03-PLANTED",
        "home",
        ["sk", "ant"].join("-")
    )
}

fn usage_line(request: &str, model: &str, timestamp: &str) -> String {
    format!(
        r#"{{"type":"assistant","sessionId":"s","requestId":"{request}","cwd":"{text}","timestamp":"{timestamp}","message":{{"id":"m-{request}","model":"{model}","content":[{{"type":"text","text":"{text}"}}],"usage":{{"input_tokens":1000,"output_tokens":100}}}}}}"#,
        text = planted_text()
    )
}

fn usage_line_value_micros(model: &str) -> u64 {
    price_tokens(
        TokenCounts {
            input: 1_000,
            output: 100,
            ..TokenCounts::default()
        },
        PricingCatalog::builtin().rate(model).unwrap(),
    )
}

fn write_claude_fixture(home: &Path) {
    let dir = home.join(".claude/projects/-PLANTED-alice-secret-proj");
    fs::create_dir_all(&dir).unwrap();
    let mut body = String::new();
    body.push_str(r#"{"type":"user","message":{"content":""#);
    body.push_str(&"x".repeat(5 * 1024 * 1024));
    body.push_str("\"}}\n");
    body.push_str(&usage_line("r1", "claude-opus-4-8", "2025-06-01T10:00:00Z"));
    body.push('\n');
    body.push_str(&usage_line("r2", &planted_text(), "2025-06-01T11:00:00Z"));
    body.push('\n');
    body.push_str(&usage_line(
        "r3",
        "claude-opus-4-8",
        "2025-06-01T10:00:00+9999999999999999:00",
    ));
    body.push('\n');
    fs::write(dir.join("PLANTED-hunter2.jsonl"), body).unwrap();
}

fn assert_nothing_planted(output: &str) {
    let lower = output.to_lowercase();
    for marker in ["planted", "hunter2", "alice", "secret-proj", "api03"] {
        assert!(!lower.contains(marker), "`{marker}` leaked into: {output}");
    }
}

#[test]
fn json_report_carries_per_agent_diagnostics_and_no_store_text() {
    let home = Home::new("json");
    write_claude_fixture(&home.0);

    let output = run(&home.0, &["--days", "all", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_nothing_planted(&stdout);

    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["ledger"]["summary"]["tokens"]["input"], 3_000);
    let priced = 2 * usage_line_value_micros("claude-opus-4-8");
    assert!(priced > 0);
    assert_eq!(report["ledger"]["summary"]["api_value_micros"], priced);
    assert_eq!(report["ledger"]["summary"]["unpriced_tokens"], 1_100);
    let models: Vec<&str> = report["ledger"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["model"].as_str().unwrap())
        .collect();
    assert_eq!(models, vec!["claude-opus-4-8", "unknown"]);

    let diagnostics = &report["diagnostics"];
    assert_eq!(diagnostics["skipped"]["oversize_line"], 1);
    assert_eq!(diagnostics["agents"][0]["agent"], "claude");
    assert_eq!(diagnostics["agents"][0]["files_scanned"], 1);
    assert_eq!(diagnostics["agents"][0]["skipped"]["oversize_line"], 1);
    assert_eq!(diagnostics["agents"][0]["skipped"]["file_too_large"], 0);
}

#[test]
fn human_report_summarizes_skips_on_one_line() {
    let home = Home::new("human");
    write_claude_fixture(&home.0);

    let output = run(&home.0, &["--days", "all", "--by", "model"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_nothing_planted(&stdout);
    let skipped: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("Skipped"))
        .collect();
    assert_eq!(skipped, vec!["  Skipped — oversize lines: 1 (claude)"]);
    assert!(stdout.contains("claude-opus-4-8"));
    let cents = (2 * usage_line_value_micros("claude-opus-4-8") + 5_000) / 10_000;
    let shown = format!("${}.{:02}", cents / 100, cents % 100);
    assert!(stdout.contains(&shown), "{shown} in {stdout}");
}

#[test]
fn clean_scan_prints_no_skip_line() {
    let home = Home::new("clean");
    let dir = home.0.join(".claude/projects/p");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("s.jsonl"),
        usage_line("r1", "claude-opus-4-8", "2025-06-01T10:00:00Z") + "\n",
    )
    .unwrap();
    let output = run(&home.0, &["--days", "all"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("Skipped"), "{stdout}");
    assert!(!stdout.contains("Agent-recorded"), "{stdout}");
    assert!(stdout.contains("Claude Code"));
}

#[test]
fn agent_recorded_cost_is_called_out() {
    let home = Home::new("reported");
    let dir = home.0.join(".pi/agent/sessions/p");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("s.jsonl"),
        concat!(
            r#"{"type":"session","version":3,"id":"s1","timestamp":"2025-06-01T10:00:00Z"}"#,
            "\n",
            r#"{"type":"message","id":"m1","message":{"role":"assistant","model":"no-table-row-model","usage":{"input":1000,"output":10,"totalTokens":1010,"cost":{"total":1.25}}}}"#,
            "\n",
        ),
    )
    .unwrap();

    let human = run(&home.0, &["--days", "all"]);
    let stdout = String::from_utf8(human.stdout).unwrap();
    assert!(
        stdout.contains(
            "  Agent-recorded cost for models without a table rate, all time — $1.25 (pi)"
        ),
        "{stdout}"
    );

    let json = run(&home.0, &["--days", "all", "--json"]);
    let report: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(report["ledger"]["summary"]["api_value_micros"], 1_250_000);
    assert_eq!(
        report["diagnostics"]["agent_reported_value_micros"],
        1_250_000
    );
    let per_agent: Vec<(&str, u64)> = report["diagnostics"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["agent"].as_str().unwrap(),
                a["agent_reported_value_micros"].as_u64().unwrap(),
            )
        })
        .filter(|&(_, micros)| micros > 0)
        .collect();
    assert_eq!(per_agent, vec![("pi", 1_250_000)]);
}
