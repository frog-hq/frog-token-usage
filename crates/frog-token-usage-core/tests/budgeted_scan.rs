#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use frog_token_usage_core::{
    format_day_index, scan, scan_budgeted, scan_with_cache, AgentId, BudgetedScan, HourlyRollup,
    ScanBudget, ScanCache, ScanConfig, ScanOutput,
};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;
use support::{
    claude_event, golden_files, lines, set_mtime, write_db, write_file, DAY_1_NOON_SECS,
};
use tempfile::TempDir;

const HOUR_MS: i64 = 3_600_000;
const ASSUMPTIONS: &str = "a partial scan is final only if a file's mtime is not older than its newest record, copies of one event carry the same timestamp unless their file names the session it was forked from, and a Codex turn and its OpenClaw mirror are less than an hour apart";

fn already_past() -> ScanBudget {
    ScanBudget::until(Instant::now())
}

type RowKey = (i64, AgentId, String);

fn rows_by_key(out: &ScanOutput) -> BTreeMap<RowKey, &HourlyRollup> {
    out.hourly
        .iter()
        .map(|row| ((row.hour_utc, row.agent, row.model.clone()), row))
        .collect()
}

fn assert_partial_rows_are_final(partial: &BudgetedScan, complete: &ScanOutput, context: &str) {
    let Some(from_hour) = partial.progress.sealed_from_hour else {
        assert!(partial.progress.complete, "{context}");
        assert_eq!(partial.output.hourly, complete.hourly, "{context}");
        assert_eq!(
            partial.output.genesis_fingerprint, complete.genesis_fingerprint,
            "{context}"
        );
        return;
    };
    assert!(!partial.progress.complete, "{context}");
    assert!(
        partial.progress.files_done < partial.progress.files_total,
        "{context}"
    );
    assert_eq!(partial.output.genesis_fingerprint, None, "{context}");
    let final_rows = rows_by_key(complete);
    for row in &partial.output.hourly {
        assert!(row.hour_utc >= from_hour, "{context}: {row:?}");
        let key = (row.hour_utc, row.agent, row.model.clone());
        assert_eq!(
            final_rows.get(&key).copied(),
            Some(row),
            "{context}: {ASSUMPTIONS}"
        );
    }
    let sealed_in_complete = complete
        .hourly
        .iter()
        .filter(|row| row.hour_utc >= from_hour)
        .count();
    assert_eq!(
        partial.output.hourly.len(),
        sealed_in_complete,
        "{context}: every row at or after the sealed hour is already present"
    );
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn pick<'a>(&mut self, options: &[&'a str]) -> &'a str {
        options[self.below(options.len() as u64) as usize]
    }
}

fn rfc3339(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rest = unix_secs % 86_400;
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        format_day_index(days),
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[derive(Clone, Copy, Default)]
struct CodexUsage {
    input: u64,
    cached: u64,
    output: u64,
}

impl CodexUsage {
    fn random(rng: &mut Rng) -> Self {
        let input = 100 + rng.below(5_000);
        Self {
            input,
            cached: rng.below(input),
            output: 10 + rng.below(500),
        }
    }

    fn plus(self, other: Self) -> Self {
        Self {
            input: self.input + other.input,
            cached: self.cached + other.cached,
            output: self.output + other.output,
        }
    }

    fn json(self) -> String {
        format!(
            r#"{{"input_tokens":{},"cached_input_tokens":{},"output_tokens":{},"reasoning_output_tokens":0}}"#,
            self.input, self.cached, self.output
        )
    }
}

fn codex_count(at_secs: u64, total: CodexUsage, last: CodexUsage) -> String {
    format!(
        r#"{{"type":"event_msg","timestamp":"{at}","payload":{{"type":"token_count","info":{{"total_token_usage":{total},"last_token_usage":{last}}}}}}}"#,
        at = rfc3339(at_secs),
        total = total.json(),
        last = last.json()
    )
}

struct ClaudeEvent {
    request: String,
    session: &'static str,
    model: &'static str,
    at_secs: u64,
    input: u64,
}

struct RandomTree {
    cfg: ScanConfig,
    files: usize,
}

fn random_tree(root: &Path, seed: u64) -> RandomTree {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let window_secs = 30 * 3_600;
    let mut files = 0usize;
    let mut cfg = ScanConfig::empty();

    let mut pool: Vec<ClaudeEvent> = Vec::new();
    let mut at_secs = DAY_1_NOON_SECS + rng.below(window_secs);
    for index in 0..(6 + rng.below(18)) {
        at_secs = if rng.below(2) == 0 {
            at_secs + rng.below(1_500)
        } else {
            DAY_1_NOON_SECS + rng.below(window_secs)
        };
        pool.push(ClaudeEvent {
            request: format!("r{index}"),
            session: ["sa", "sb", "sc"][rng.below(3) as usize],
            model: [
                "claude-sonnet-4-6",
                "claude-haiku-4-5",
                "model-without-a-rate",
            ][rng.below(3) as usize],
            at_secs,
            input: 10 + rng.below(1_000),
        });
    }
    for file_index in 0..(3 + rng.below(6)) {
        let mut newest = 0u64;
        let mut body = Vec::new();
        for _ in 0..(1 + rng.below(6)) {
            let event = &pool[rng.below(pool.len() as u64) as usize];
            newest = newest.max(event.at_secs);
            body.push(claude_event(
                event.session,
                &event.request,
                &rfc3339(event.at_secs),
                event.model,
                event.input,
                1 + rng.below(40),
            ));
        }
        write_file(
            &root.join(format!("claude/d{file_index:02}/f.jsonl")),
            &lines(&body),
            newest + rng.below(3 * 3_600),
        );
        files += 1;
    }
    cfg.add_root(AgentId::Claude, root.join("claude"));

    let mut turns: Vec<(String, String, u64)> = Vec::new();
    for thread_index in 0..(1 + rng.below(3)) {
        let thread = format!("cx{seed}_{thread_index}");
        let mut at_secs = DAY_1_NOON_SECS + rng.below(window_secs);
        let mut body = vec![format!(
            r#"{{"type":"session_meta","timestamp":"{}","payload":{{"id":"{thread}","model":"gpt-5"}}}}"#,
            rfc3339(at_secs)
        )];
        let mut total = CodexUsage::default();
        let mut responses: Vec<(CodexUsage, CodexUsage)> = Vec::new();
        for turn_index in 0..(1 + rng.below(4)) {
            at_secs += 5 + rng.below(4_000);
            let turn = format!("turn{turn_index}");
            let last = CodexUsage::random(&mut rng);
            total = total.plus(last);
            body.push(format!(
                r#"{{"type":"turn_context","timestamp":"{at}","payload":{{"turn_id":"{turn}","model":"gpt-5"}}}}"#,
                at = rfc3339(at_secs)
            ));
            body.push(codex_count(at_secs + 2, total, last));
            responses.push((total, last));
            turns.push((thread.clone(), turn, at_secs + 2));
        }
        let path = root.join(format!("codex/t{thread_index}/rollout.jsonl"));
        write_file(&path, &lines(&body), at_secs + 2 + rng.below(7_200));
        files += 1;
        if rng.below(3) == 0 {
            write_file(
                &root.join(format!("codex-archive/t{thread_index}/rollout.jsonl")),
                &lines(&body),
                at_secs + 2 + rng.below(90_000),
            );
            files += 1;
        }

        let mut parent = thread;
        let mut written_at = at_secs + 2;
        for fork_index in 0..rng.below(3) {
            let fork = format!("{parent}_f{fork_index}");
            let model = rng.pick(&[r#","model":"gpt-5""#, ""]);
            written_at += rng.below(30 * 3_600);
            let mut body = vec![format!(
                r#"{{"type":"session_meta","timestamp":"{at}","payload":{{"id":"{fork}","forked_from_id":"{parent}"{model}}}}}"#,
                at = rfc3339(written_at)
            )];
            responses.truncate(1 + rng.below(responses.len() as u64) as usize);
            for &(total, last) in &responses {
                body.push(codex_count(written_at, total, last));
            }
            let mut total = responses[responses.len() - 1].0;
            for _ in 0..rng.below(3) {
                written_at += 5 + rng.below(4_000);
                let last = CodexUsage::random(&mut rng);
                total = total.plus(last);
                body.push(codex_count(written_at, total, last));
                responses.push((total, last));
            }
            write_file(
                &root.join(format!(
                    "codex/t{thread_index}-fork{fork_index}/rollout.jsonl"
                )),
                &lines(&body),
                written_at + rng.below(7_200),
            );
            files += 1;
            parent = fork;
        }
    }
    cfg.add_root(AgentId::Codex, root.join("codex"));
    cfg.add_root(AgentId::Codex, root.join("codex-archive"));

    for claw_index in 0..(1 + rng.below(3)) {
        let mut newest = 0u64;
        let mut body = Vec::new();
        for event_index in 0..(1 + rng.below(4)) {
            let mirrored =
                (rng.below(2) == 0).then(|| &turns[rng.below(turns.len() as u64) as usize]);
            let at_secs = match mirrored {
                Some((_, _, turn_at)) => turn_at - 1_700 + rng.below(3_400),
                None => DAY_1_NOON_SECS + rng.below(window_secs),
            };
            newest = newest.max(at_secs);
            let codex = mirrored.map_or(String::new(), |(thread, turn, _)| {
                format!(r#""codex":{{"threadId":"{thread}","turnId":"{turn}"}},"#)
            });
            body.push(format!(
                r#"{{"type":"message","id":"cw{claw_index}_{event_index}","timestamp":"{at}",{codex}"message":{{"role":"assistant","model":"{model}","usage":{{"input":{input},"output":{output},"totalTokens":{total}}}}}}}"#,
                at = rfc3339(at_secs),
                model = rng.pick(&["grok-code-fast-1", "gpt-5"]),
                input = 700,
                output = 30,
                total = 730,
            ));
        }
        write_file(
            &root.join(format!("openclaw/agents/a{claw_index}/sessions/claw.jsonl")),
            &lines(&body),
            newest + rng.below(3 * 3_600),
        );
        files += 1;
    }
    cfg.add_root(AgentId::OpenClaw, root.join("openclaw/agents"));

    RandomTree { cfg, files }
}

fn drive_to_completion(
    cfg: &ScanConfig,
    cache: &mut ScanCache,
    complete: &ScanOutput,
    context: &str,
) -> (u64, u64) {
    let mut calls = 0u64;
    let mut partial_rows = 0u64;
    let mut done_before = None;
    let mut sealed_before = None;
    loop {
        calls += 1;
        let step = scan_budgeted(cfg, cache, already_past()).unwrap();
        let context = format!("{context}, call {calls}");
        assert_partial_rows_are_final(&step, complete, &context);
        assert!(
            done_before.is_none_or(|before| step.progress.files_done == before + 1),
            "{context}: a call past its deadline still reads exactly one more file"
        );
        done_before = Some(step.progress.files_done);
        if step.progress.complete {
            assert_eq!(
                step.output.diagnostics.events_counted,
                complete.diagnostics.events_counted
            );
            assert_eq!(
                step.output.diagnostics.duplicates_dropped,
                complete.diagnostics.duplicates_dropped
            );
            return (calls, partial_rows);
        }
        let sealed = step.progress.sealed_from_hour.unwrap();
        assert!(
            sealed_before.is_none_or(|before| sealed <= before),
            "{context}: the sealed range only grows"
        );
        sealed_before = Some(sealed);
        partial_rows += step.output.hourly.len() as u64;
        assert!(calls < 1_000, "{context}");
    }
}

#[test]
fn every_row_of_a_partial_scan_equals_the_row_of_the_complete_scan_at_any_cut_point() {
    let mut partial_rows = 0u64;
    let mut partial_calls = 0u64;
    for seed in 1..=48u64 {
        let tmp = TempDir::new().unwrap();
        let tree = random_tree(tmp.path(), seed);
        let complete = scan(&tree.cfg).unwrap();
        assert!(complete.hourly.len() >= 2, "seed {seed}");

        let mut cold = ScanCache::default();
        let (calls, rows) = drive_to_completion(
            &tree.cfg,
            &mut cold,
            &complete,
            &format!("seed {seed}, cold"),
        );
        assert_eq!(calls, tree.files as u64, "seed {seed}");
        assert_eq!(cold.len(), tree.files, "seed {seed}");
        partial_rows += rows;
        partial_calls += calls - 1;

        let mut rng = Rng(seed ^ 0xDEAD_BEEF);
        let mut serialized = serde_json::to_value(&cold).unwrap();
        let entries = serialized["entries"].as_object_mut().unwrap();
        let mut keys: Vec<String> = entries.keys().cloned().collect();
        keys.sort();
        let mut removed = 0u64;
        for key in keys {
            if rng.below(2) == 0 {
                entries.remove(&key);
                removed += 1;
            }
        }
        let mut holed: ScanCache = serde_json::from_value(serialized).unwrap();
        if removed > 0 {
            let (calls, rows) = drive_to_completion(
                &tree.cfg,
                &mut holed,
                &complete,
                &format!("seed {seed}, {removed} files uncached"),
            );
            assert_eq!(calls, removed, "seed {seed}");
            partial_rows += rows;
            partial_calls += calls - 1;
        }

        let warm = scan_with_cache(&tree.cfg, &mut cold).unwrap();
        assert_eq!(warm.hourly, complete.hourly, "seed {seed}");
        assert_eq!(warm.genesis_fingerprint, complete.genesis_fingerprint);
    }
    assert!(
        partial_calls >= 400 && partial_rows >= 400,
        "the cut points must exercise sealed rows: {partial_calls} partial calls returned {partial_rows} rows"
    );
}

#[test]
fn sealed_hour_is_two_hours_after_the_hour_of_the_newest_unread_file() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("projects");
    let old_mtime = DAY_1_NOON_SECS + 30 * 60;
    write_file(
        &root.join("a/old.jsonl"),
        &lines(&[claude_event(
            "s1",
            "r1",
            "2026-12-01T12:10:00Z",
            "claude-sonnet-4-6",
            100,
            1,
        )]),
        old_mtime,
    );
    write_file(
        &root.join("b/new.jsonl"),
        &lines(&[
            claude_event(
                "s1",
                "r1",
                "2026-12-01T12:10:00Z",
                "claude-sonnet-4-6",
                100,
                9,
            ),
            claude_event(
                "s1",
                "r2",
                "2026-12-01T13:59:59Z",
                "claude-sonnet-4-6",
                200,
                2,
            ),
            claude_event(
                "s1",
                "r3",
                "2026-12-01T14:00:00Z",
                "claude-sonnet-4-6",
                300,
                3,
            ),
            claude_event(
                "s1",
                "r4",
                "2026-12-01T16:00:00Z",
                "claude-sonnet-4-6",
                400,
                4,
            ),
        ]),
        DAY_1_NOON_SECS + 5 * 3_600,
    );
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Claude, root);
    let complete = scan(&cfg).unwrap();

    let mut cache = ScanCache::default();
    let first = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
    let noon_hour = (DAY_1_NOON_SECS as i64 * 1_000).div_euclid(HOUR_MS);
    assert_eq!(first.progress.files_total, 2);
    assert_eq!(first.progress.files_done, 1);
    assert_eq!(
        first.progress.sealed_from_hour,
        Some(noon_hour + 2),
        "the newest unread file was written during the 12:00 hour"
    );
    let hours: Vec<i64> = first.output.hourly.iter().map(|r| r.hour_utc).collect();
    assert_eq!(hours, vec![noon_hour + 2, noon_hour + 4]);
    assert_eq!(first.output.diagnostics.files_scanned, 1);
    assert_partial_rows_are_final(&first, &complete, "first call");

    let second = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
    assert!(second.progress.complete);
    assert_eq!(second.progress.sealed_from_hour, None);
    assert_eq!(second.output.diagnostics.files_scanned, 1);
    assert_eq!(second.output.diagnostics.files_cached, 1);
    assert_eq!(second.output.hourly, complete.hourly);
    assert_eq!(
        second.output.hourly[0].tokens.output, 1,
        "the copy in the first file in discovery order is kept although it was read last"
    );
}

#[test]
fn hours_counted_from_a_codex_fork_are_not_sealed_before_its_parent_is_read() {
    let day_2 = DAY_1_NOON_SECS + 12 * 3_600;
    let at = |hour: u64, second: u64| day_2 + hour * 3_600 + second;
    let first = CodexUsage {
        input: 10_000,
        cached: 8_000,
        output: 1_000,
    };
    let second = CodexUsage {
        input: 15_000,
        cached: 12_000,
        output: 1_500,
    };
    let own = CodexUsage {
        input: 5_000,
        cached: 4_000,
        output: 500,
    };
    let parent = lines(&[
        format!(
            r#"{{"type":"session_meta","timestamp":"{}","payload":{{"id":"cx_parent","model":"gpt-5"}}}}"#,
            rfc3339(at(9, 0))
        ),
        codex_count(at(9, 10), first, first),
        codex_count(at(10, 10), first.plus(second), second),
    ]);
    let fork = lines(&[
        format!(
            r#"{{"type":"session_meta","timestamp":"{}","payload":{{"id":"cx_fork","forked_from_id":"cx_parent"}}}}"#,
            rfc3339(at(20, 0))
        ),
        codex_count(at(20, 0), first, first),
        codex_count(at(20, 0), first.plus(second), second),
        codex_count(at(20, 30), first.plus(second).plus(own), own),
    ]);
    let day_2_hour = (day_2 as i64 * 1_000).div_euclid(HOUR_MS);
    let hours = |out: &ScanOutput| -> Vec<(i64, String, u64)> {
        out.hourly
            .iter()
            .map(|row| {
                (
                    row.hour_utc - day_2_hour,
                    row.model.clone(),
                    row.tokens.total(),
                )
            })
            .collect()
    };

    for (parent_written, read_first) in [(at(10, 30), "the fork"), (at(23, 0), "the parent")] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("sessions");
        write_file(&root.join("a/rollout-fork.jsonl"), &fork, at(20, 60));
        write_file(
            &root.join("b/rollout-parent.jsonl"),
            &parent,
            parent_written,
        );
        let mut cfg = ScanConfig::empty();
        cfg.add_root(AgentId::Codex, root);
        let complete = scan(&cfg).unwrap();
        assert_eq!(
            hours(&complete),
            [
                (9, "gpt-5".to_string(), 11_000),
                (10, "gpt-5".to_string(), 16_500),
                (20, "unknown".to_string(), 5_500)
            ],
            "{read_first} is read first"
        );

        let mut cache = ScanCache::default();
        let first_call = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
        assert_eq!(first_call.progress.files_done, 1);
        assert_partial_rows_are_final(&first_call, &complete, read_first);
        if read_first == "the fork" {
            assert_eq!(
                first_call.progress.sealed_from_hour,
                Some(day_2_hour + 21),
                "by its modification time the parent would seal everything from 12:00, and the fork's copies of the responses of 09:00 and 10:00 would count at 20:00"
            );
            assert_eq!(hours(&first_call.output), []);
        } else {
            assert_eq!(first_call.progress.sealed_from_hour, Some(day_2_hour + 22));
        }

        let second_call = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
        assert!(second_call.progress.complete);
        assert_eq!(second_call.output.hourly, complete.hourly);
        assert_eq!(
            second_call.output.genesis_fingerprint,
            complete.genesis_fingerprint
        );
    }

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    write_file(&root.join("a/rollout-fork.jsonl"), &fork, at(20, 60));
    let unrelated = CodexUsage {
        input: 7_000,
        cached: 5_000,
        output: 700,
    };
    write_file(
        &root.join("b/rollout-other.jsonl"),
        &lines(&[
            format!(
                r#"{{"type":"session_meta","timestamp":"{}","payload":{{"id":"cx_other","model":"gpt-5"}}}}"#,
                rfc3339(at(9, 0))
            ),
            codex_count(at(9, 10), unrelated, unrelated),
        ]),
        at(10, 30),
    );
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::Codex, root);
    let mut cache = ScanCache::default();
    let first_call = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
    assert_eq!(
        first_call.progress.sealed_from_hour,
        Some(day_2_hour + 21),
        "a fork whose parent's file is gone holds its hours back until every file is read"
    );
    let second_call = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
    assert!(second_call.progress.complete);
    assert_eq!(
        hours(&second_call.output),
        [
            (9, "gpt-5".to_string(), 7_700),
            (20, "unknown".to_string(), 33_000)
        ],
        "then its copies count where the fork dates them"
    );
}

fn message_db_sql(id: &str, created_ms: u64) -> String {
    format!(
        r#"CREATE TABLE IF NOT EXISTS message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
           INSERT INTO message VALUES ('{id}', 's1', '{{"id":"{id}","role":"assistant","modelID":"gpt-5","tokens":{{"input":1000,"output":250}},"time":{{"created":{created_ms}}}}}');"#
    )
}

fn opencode_config(root: &Path) -> ScanConfig {
    let mut cfg = ScanConfig::empty();
    cfg.add_root(AgentId::OpenCode, root.join("opencode/opencode.db"));
    cfg
}

fn total_tokens(out: &ScanOutput) -> u64 {
    out.hourly.iter().map(|r| r.tokens.total()).sum()
}

#[test]
fn sqlite_database_without_a_write_ahead_log_is_read_once_and_then_served_from_the_cache() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("opencode/opencode.db");
    let created_ms = DAY_1_NOON_SECS * 1_000;
    write_db(&db, &message_db_sql("m1", created_ms), DAY_1_NOON_SECS + 60);
    let cfg = opencode_config(tmp.path());
    let mut cache = ScanCache::default();

    let first = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(first.diagnostics.files_scanned, 1);
    assert_eq!(total_tokens(&first), 1_250);
    let second = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(second.diagnostics.files_scanned, 0);
    assert_eq!(second.diagnostics.files_cached, 1);
    assert_eq!(second.hourly, first.hourly);
    assert_eq!(second.genesis_fingerprint, first.genesis_fingerprint);

    write_db(
        &db,
        &message_db_sql("m2", created_ms + 1_000),
        DAY_1_NOON_SECS + 120,
    );
    let third = scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(
        third.diagnostics.files_scanned, 1,
        "a database whose modification time moved is read again"
    );
    assert_eq!(total_tokens(&third), 2_500);
    assert_eq!(cache.len(), 1);
}

#[test]
fn sqlite_database_written_within_the_last_two_seconds_is_not_cached() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("opencode/opencode.db");
    write_db(&db, &message_db_sql("m1", DAY_1_NOON_SECS * 1_000), 0);
    let cfg = opencode_config(tmp.path());
    let mut cache = ScanCache::default();
    for _ in 0..2 {
        set_mtime(&db, support::now_unix_secs() + 1);
        let out = scan_with_cache(&cfg, &mut cache).unwrap();
        assert_eq!(out.diagnostics.files_scanned, 1);
        assert_eq!(out.diagnostics.files_cached, 0);
        assert_eq!(total_tokens(&out), 1_250);
    }
    assert!(
        cache.is_empty(),
        "a later write in the same timestamp tick would leave size and mtime unchanged"
    );
}

#[test]
fn sqlite_database_with_a_live_write_ahead_log_is_read_on_every_scan_and_holds_back_the_seal() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let db = root.join("opencode/opencode.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let writer = Connection::open(&db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    writer
        .execute_batch(&message_db_sql("m1", (DAY_1_NOON_SECS + 9 * 3_600) * 1_000))
        .unwrap();
    let wal = root.join("opencode/opencode.db-wal");
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    set_mtime(&db, DAY_1_NOON_SECS);
    let wal_mtime = DAY_1_NOON_SECS + 9 * 3_600 + 5;
    set_mtime(&wal, wal_mtime);

    let mut cfg = opencode_config(root);
    for (index, hour) in [1u64, 3, 20].into_iter().enumerate() {
        write_file(
            &root.join(format!("claude/p{index}/f.jsonl")),
            &lines(&[claude_event(
                "s1",
                &format!("r{index}"),
                &rfc3339(DAY_1_NOON_SECS + hour * 3_600),
                "claude-sonnet-4-6",
                100,
                10,
            )]),
            DAY_1_NOON_SECS + hour * 3_600 + 60,
        );
    }
    cfg.add_root(AgentId::Claude, root.join("claude"));
    let complete = scan(&cfg).unwrap();
    assert_eq!(complete.hourly.len(), 4);
    let side_files = || {
        let mut names: Vec<String> = fs::read_dir(root.join("opencode"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let before = side_files();

    let mut cache = ScanCache::default();
    let mut done = Vec::new();
    let mut sealed = Vec::new();
    let mut steps = Vec::new();
    loop {
        let step = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
        assert_partial_rows_are_final(&step, &complete, "live wal");
        done.push(step.progress.files_done);
        sealed.push(step.progress.sealed_from_hour);
        let finished = step.progress.complete;
        steps.push(step);
        if finished {
            break;
        }
        assert!(steps.len() < 10);
    }
    let wal_hour = (wal_mtime as i64 * 1_000).div_euclid(HOUR_MS);
    assert_eq!(
        done,
        vec![1, 2, 3, 4],
        "past the deadline each call stores one cacheable file; the database is read once nothing cacheable is left"
    );
    assert_eq!(
        sealed,
        vec![
            Some(wal_hour + 2),
            Some(wal_hour + 2),
            Some(wal_hour + 2),
            None
        ],
        "an unread database counts as fresh as its write-ahead log, not as old as its main file"
    );
    assert_eq!(steps[0].output.hourly.len(), 1);
    assert_eq!(steps[0].output.hourly[0].agent, AgentId::Claude);
    let last = &steps[3].output;
    assert_eq!(last.hourly, complete.hourly);
    assert_eq!(last.diagnostics.files_cached, 3);
    assert_eq!(last.diagnostics.files_scanned, 1);

    let again = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
    assert!(again.progress.complete);
    assert_eq!(again.output.diagnostics.files_scanned, 1);
    assert_eq!(again.output.hourly, complete.hourly);
    assert_eq!(cache.len(), 3);
    assert_eq!(side_files(), before);
    drop(writer);
}

#[test]
fn budget_that_has_not_run_out_reads_everything_in_one_call() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let mut cache = ScanCache::default();
    let scan = scan_budgeted(
        &cfg,
        &mut cache,
        ScanBudget::parse_for(std::time::Duration::from_secs(600)),
    )
    .unwrap();
    assert!(scan.progress.complete);
    assert_eq!(scan.progress.files_done, scan.progress.files_total);
    assert_eq!(scan.progress.files_total, golden_files());
    assert_eq!(scan.progress.sealed_from_hour, None);
    assert!(scan.output.genesis_fingerprint.is_some());
}

#[test]
fn scan_limited_to_some_agents_does_not_evict_the_other_agents_from_the_cache() {
    let tmp = TempDir::new().unwrap();
    let cfg = support::golden_tree(tmp.path());
    let mut cache = ScanCache::default();
    scan_with_cache(&cfg, &mut cache).unwrap();
    let all_entries = cache.len();
    assert_eq!(all_entries as u64, golden_files());

    let mut only_claude = cfg.clone();
    only_claude.enabled_agents = Some(vec![AgentId::Claude]);
    let out = scan_with_cache(&only_claude, &mut cache).unwrap();
    let claude_files = support::fixtures::all()
        .iter()
        .find(|fixture| fixture.agent == AgentId::Claude)
        .map(|fixture| fixture.expected.files);
    assert_eq!(Some(out.diagnostics.files_cached), claude_files);
    assert_eq!(cache.len(), all_entries);

    fs::remove_file(tmp.path().join("claude/projects/p3/c.jsonl")).unwrap();
    scan_with_cache(&cfg, &mut cache).unwrap();
    assert_eq!(
        cache.len(),
        all_entries - 1,
        "a complete scan of every agent drops the entry of a file that no longer exists"
    );
}

#[test]
fn scan_completes_when_only_unreadable_files_and_live_databases_are_left() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let db = root.join("opencode/opencode.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let writer = Connection::open(&db).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    writer
        .execute_batch(&message_db_sql("m1", DAY_1_NOON_SECS * 1_000))
        .unwrap();
    let mut cfg = opencode_config(root);

    write_file(
        &root.join("agy/damaged.db"),
        "this is not a database",
        DAY_1_NOON_SECS,
    );
    cfg.add_root(AgentId::Agy, root.join("agy"));

    let mut cache = ScanCache::default();
    for call in 1..=2 {
        let step = scan_budgeted(&cfg, &mut cache, already_past()).unwrap();
        assert!(
            step.progress.complete,
            "call {call}: nothing that could be stored is left, so the database is read past the deadline"
        );
        assert_eq!(step.progress.files_done, 2);
        assert_eq!(total_tokens(&step.output), 1_250);
        assert_eq!(step.output.diagnostics.skipped.unreadable, 1);
        assert_eq!(step.output.diagnostics.files_scanned, 1);
    }
    assert!(cache.is_empty());
    drop(writer);
}
