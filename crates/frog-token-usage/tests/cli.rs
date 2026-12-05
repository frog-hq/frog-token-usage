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
fn skip_line_names_undecodable_lines_and_out_of_range_timestamps() {
    let home = Home::new("dropped");
    let dir = home.0.join(".claude/projects/p");
    fs::create_dir_all(&dir).unwrap();
    let mut body: Vec<u8> = Vec::new();
    for line in [
        usage_line("r1", "claude-opus-4-8", "2025-06-01T10:00:00Z").into_bytes(),
        br#"{"type":"assistant","message":{"usage":{"input_tokens":5,"#.to_vec(),
        b"{\"type\":\"assistant\",\"note\":\"\xff\xfe\"}".to_vec(),
        usage_line("r2", "claude-opus-4-8", "1969-07-20T20:17:00Z").into_bytes(),
        usage_line("r3", "claude-opus-4-8", "9999-12-31T23:59:59Z").into_bytes(),
    ] {
        body.extend_from_slice(&line);
        body.push(b'\n');
    }
    fs::write(dir.join("s.jsonl"), body).unwrap();

    let output = run(&home.0, &["--days", "all"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_nothing_planted(&stdout);
    let skipped: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("Skipped"))
        .collect();
    assert_eq!(
        skipped,
        vec![
            "  Skipped — lines or rows that are not valid JSON: 1 (claude); lines that are not valid UTF-8: 1 (claude); events dated 1970 or earlier: 1 (claude); events dated more than 48 hours ahead: 1 (claude)"
        ]
    );

    let report = json_report(&home.0, &["--days", "all", "--json"]);
    assert_eq!(report["ledger"]["summary"]["tokens"]["input"], 1_000);
    let per_agent = &report["diagnostics"]["agents"][0]["skipped"];
    for reason in [
        "invalid_json",
        "invalid_utf8",
        "pre_epoch_timestamp",
        "future_timestamp",
    ] {
        assert_eq!(per_agent[reason], 1, "{reason}");
    }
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

fn json_report(home: &Path, args: &[&str]) -> serde_json::Value {
    let output = run(home, args);
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn budgeted_runs_resume_from_the_cache_until_the_ledger_matches_an_uncached_run() {
    let home = Home::new("budget");
    for (index, day) in ["2025-06-01", "2025-06-03", "2025-06-05", "2025-06-07"]
        .into_iter()
        .enumerate()
    {
        let dir = home.0.join(format!(".claude/projects/p{index}"));
        fs::create_dir_all(&dir).unwrap();
        let line = usage_line(
            &format!("r{index}"),
            "claude-opus-4-8",
            &format!("{day}T10:00:00Z"),
        );
        fs::write(dir.join("s.jsonl"), line + "\n").unwrap();
    }
    let cache = home.0.join("cache dir");
    fs::create_dir_all(&cache).unwrap();
    let cache = cache.join("scan.db");
    let cache_arg = cache.to_str().unwrap();

    let uncached = json_report(&home.0, &["--days", "all", "--json"]);
    assert_eq!(uncached["progress"]["complete"], true);
    assert_eq!(uncached["hourly_rows"], 4);

    let budgeted = [
        "--days",
        "all",
        "--json",
        "--cache",
        cache_arg,
        "--budget-ms",
        "1",
    ];
    let mut done_before = 0u64;
    let mut calls = 0;
    let finished = loop {
        calls += 1;
        assert!(calls <= 4, "each call reads at least one more file");
        let report = json_report(&home.0, &budgeted);
        let progress = &report["progress"];
        assert_eq!(progress["files_total"], 4);
        let done = progress["files_done"].as_u64().unwrap();
        assert!(done > done_before, "{done} after {done_before}");
        done_before = done;
        if progress["complete"] == true {
            assert!(progress["sealed_from_hour"].is_null());
            break report;
        }
        assert!(progress["sealed_from_hour"].as_i64().unwrap() > 0);
        assert!(report["hourly_rows"].as_u64().unwrap() < 4);
        let human = run(
            &home.0,
            &["--days", "all", "--cache", cache_arg, "--budget-ms", "1"],
        );
        let stdout = String::from_utf8(human.stdout).unwrap();
        if stdout.contains("Scan incomplete") {
            assert!(
                stdout.contains(" of 4 files read; only usage from 20")
                    && stdout.contains(":00 UTC on is shown. Run again to continue."),
                "{stdout}"
            );
            assert_nothing_planted(&stdout);
        }
    };
    assert_eq!(finished["ledger"], uncached["ledger"]);

    let warm = json_report(&home.0, &["--days", "all", "--json", "--cache", cache_arg]);
    assert_eq!(warm["ledger"], uncached["ledger"]);
    assert_eq!(warm["diagnostics"]["files_cached"], 4);
    assert_eq!(warm["diagnostics"]["files_scanned"], 0);

    let cache_bytes = fs::read(&cache).unwrap();
    for marker in ["PLANTED", "hunter2", "alice", "secret-proj"] {
        assert!(
            !cache_bytes
                .windows(marker.len())
                .any(|window| window.eq_ignore_ascii_case(marker.as_bytes())),
            "`{marker}` is in the scan cache"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(unix)]
#[test]
fn progress_counts_the_same_files_with_and_without_a_cache() {
    let home = Home::new("progress");
    let dir = home.0.join(".claude/projects/p");
    fs::create_dir_all(&dir).unwrap();
    let line = usage_line("r1", "claude-opus-4-8", "2025-06-01T10:00:00Z");
    fs::write(dir.join("s.jsonl"), line + "\n").unwrap();
    std::os::unix::fs::symlink(dir.join("s.jsonl"), dir.join("link.jsonl")).unwrap();
    let cache = home.0.join("scan.db");

    let uncached = json_report(&home.0, &["--days", "all", "--json"]);
    let cached = json_report(
        &home.0,
        &[
            "--days",
            "all",
            "--json",
            "--cache",
            cache.to_str().unwrap(),
        ],
    );
    assert_eq!(uncached["diagnostics"]["files_skipped"], 1);
    assert_eq!(uncached["progress"]["files_total"], 1);
    assert_eq!(
        uncached["progress"], cached["progress"],
        "a file that is skipped whole is not a file the scan reads, in either mode"
    );
}

#[test]
fn root_adds_a_second_home_of_an_agent_and_its_events_still_count_once() {
    let home = Home::new("root");
    let write = |dir: PathBuf, requests: &[&str]| {
        fs::create_dir_all(&dir).unwrap();
        let body: String = requests
            .iter()
            .map(|request| usage_line(request, "claude-opus-4-8", "2025-06-01T10:00:00Z") + "\n")
            .collect();
        fs::write(dir.join("s.jsonl"), body).unwrap();
    };
    write(home.0.join(".claude/projects/p"), &["r1", "r2"]);
    let second_home = home.0.join("second home/.claude");
    write(second_home.join("projects/p"), &["r2", "r3"]);
    write(second_home.join("backups/p"), &["r4"]);
    #[cfg(unix)]
    std::os::unix::fs::symlink(second_home.join("projects"), second_home.join("latest")).unwrap();
    let root = format!("Claude={}", second_home.display());

    let default_only = json_report(&home.0, &["--days", "all", "--json"]);
    assert_eq!(default_only["ledger"]["summary"]["turn_count"], 2);

    let both = json_report(&home.0, &["--days", "all", "--json", "--root", &root]);
    assert_eq!(both["ledger"]["summary"]["turn_count"], 3);
    assert_eq!(both["ledger"]["summary"]["tokens"]["input"], 3_000);
    assert_eq!(both["diagnostics"]["duplicates_dropped"], 1);
    assert_eq!(
        both["progress"]["files_total"], 2,
        "of a home only the agent's default locations are read, here `projects`"
    );
    assert_eq!(both["diagnostics"]["files_skipped"], 0);

    let twice = json_report(
        &home.0,
        &["--days", "all", "--json", "--root", &root, "--root", &root],
    );
    assert_eq!(twice["ledger"], both["ledger"]);

    let sessions_only = format!("claude={}", second_home.join("projects").display());
    let named_directly = json_report(
        &home.0,
        &["--days", "all", "--json", "--root", &sessions_only],
    );
    assert_eq!(
        named_directly["ledger"], both["ledger"],
        "a directory without the default locations is read as it is"
    );
    let anything = format!("claude={}", second_home.join("backups").display());
    let backups = json_report(&home.0, &["--days", "all", "--json", "--root", &anything]);
    assert_eq!(backups["ledger"]["summary"]["turn_count"], 3);
    assert_eq!(backups["ledger"]["summary"]["tokens"]["input"], 3_000);

    let codex_home = home.0.join("second home/.codex");
    for (dir, total) in [
        ("sessions/2025/06", 1_000),
        ("archived_sessions", 2_000),
        ("worktrees/w", 4_000),
    ] {
        fs::create_dir_all(codex_home.join(dir)).unwrap();
        fs::write(
            codex_home.join(dir).join("rollout.jsonl"),
            format!(
                r#"{{"type":"event_msg","timestamp":"2025-06-01T10:00:00Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{total},"cached_input_tokens":0,"output_tokens":0}}}}}}}}"#
            ) + "\n",
        )
        .unwrap();
    }
    let codex_root = format!("codex={}", codex_home.display());
    let codex = json_report(
        &home.0,
        &[
            "--days",
            "all",
            "--json",
            "--agent",
            "codex",
            "--root",
            &codex_root,
        ],
    );
    assert_eq!(
        codex["ledger"]["summary"]["tokens"]["input"], 3_000,
        "`sessions` and `archived_sessions` of the home, and nothing next to them"
    );
    assert_eq!(codex["progress"]["files_total"], 2);

    for (refused, reason) in [
        (vec!["--root"], "--root requires <agent>=<dir>"),
        (vec!["--root", "claude"], "expected <agent>=<dir>"),
        (vec!["--root", "claude="], "expected <agent>=<dir>"),
        (
            vec!["--root", "no-such-agent=/"],
            "unknown agent `no-such-agent`",
        ),
        (
            vec!["--root", "claude=/no/such/directory"],
            "does not exist",
        ),
    ] {
        let output = run(&home.0, &refused);
        assert_eq!(output.status.code(), Some(2), "{refused:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(reason), "{refused:?}: {stderr}");
    }

    let help = String::from_utf8(run(&home.0, &["--help"]).stdout).unwrap();
    assert!(help.contains("[--root <agent>=<dir>]..."), "{help}");
}

#[test]
fn help_states_the_days_the_parser_accepts() {
    let home = Home::new("help");
    let help = run(&home.0, &["--help"]);
    assert!(help.status.success(), "{help:?}");
    let usage = String::from_utf8(help.stdout).unwrap();
    assert!(usage.contains("[--days <1-3650|all>]"), "{usage}");

    for accepted in ["1", "45", "3650", "all"] {
        let output = run(&home.0, &["--days", accepted]);
        assert!(output.status.success(), "--days {accepted}: {output:?}");
    }
    for refused in ["0", "3651", "-1", "week"] {
        let output = run(&home.0, &["--days", refused]);
        assert_eq!(output.status.code(), Some(2), "--days {refused}");
    }
}

#[cfg(unix)]
#[test]
fn scan_removes_a_scratch_directory_a_killed_scan_left_behind() {
    let home = Home::new("stale-scratch");
    let temp = home.0.join("tmp");
    let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
    let scratch = |name: &str, modified: std::time::SystemTime| {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("snapshot.db"), b"synthetic").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::File::open(&dir)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        dir
    };
    let stale = scratch("frog-token-usage-4242-0-123456789", two_days_ago);
    let recent = scratch(
        "frog-token-usage-4242-1-123456789",
        std::time::SystemTime::now(),
    );
    let not_a_scratch_dir = scratch("frog-token-usage-cli-test-4242-json", two_days_ago);

    let output = Command::new(env!("CARGO_BIN_EXE_frog-token-usage"))
        .args(["--days", "all"])
        .env_clear()
        .env("HOME", &home.0)
        .env("TMPDIR", &temp)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!stale.exists());
    assert!(recent.is_dir());
    assert!(not_a_scratch_dir.join("snapshot.db").is_file());
}

#[test]
fn budget_without_a_cache_is_refused() {
    let home = Home::new("budget-no-cache");
    let output = run(&home.0, &["--budget-ms", "25000"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--budget-ms needs --cache"), "{stderr}");

    let unusable = run(
        &home.0,
        &["--cache", home.0.join("missing/scan.db").to_str().unwrap()],
    );
    assert_eq!(unusable.status.code(), Some(2));
    assert!(String::from_utf8(unusable.stderr)
        .unwrap()
        .contains("cannot open the scan cache"));
}

#[test]
fn cache_path_holding_another_sqlite_database_is_refused_and_left_unchanged() {
    let home = Home::new("foreign-cache");
    let foreign = home.0.join("places.sqlite");
    let mut bytes = b"SQLite format 3\0".to_vec();
    bytes.extend_from_slice(&[0x10, 0x00, 0x01, 0x01]);
    bytes.resize(4_096, 0);
    fs::write(&foreign, &bytes).unwrap();

    let output = run(&home.0, &["--cache", foreign.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("is not a frog-token-usage scan cache and was left unchanged"),
        "{stderr}"
    );
    assert_eq!(fs::read(&foreign).unwrap(), bytes);
}
