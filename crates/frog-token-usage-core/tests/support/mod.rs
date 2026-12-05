#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

pub mod codex_reference;
pub mod fixtures;

use frog_token_usage_core::{AgentId, ScanConfig, ScanOutput, SkipCounts};
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DAY_1_NOON_SECS: u64 = 1_796_126_400;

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

pub fn write_lines(path: &Path, lines: &[String]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

pub fn write_jsonl(path: &Path, lines: &[serde_json::Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    fs::write(path, body).unwrap();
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

pub fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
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

pub fn push_bytes_field(buf: &mut Vec<u8>, field_no: u64, payload: &[u8]) {
    push_varint(buf, (field_no << 3) | 2);
    push_varint(buf, payload.len() as u64);
    buf.extend_from_slice(payload);
}

pub fn push_varint_field(buf: &mut Vec<u8>, field_no: u64, val: u64) {
    push_varint(buf, field_no << 3);
    push_varint(buf, val);
}

pub fn hour_utc(rfc3339: &str) -> i64 {
    let field = |range: std::ops::Range<usize>| rfc3339[range].parse::<i64>().unwrap();
    assert!(
        rfc3339.len() == 20 && rfc3339.ends_with('Z'),
        "{rfc3339} is not YYYY-MM-DDTHH:MM:SSZ"
    );
    let (year, month, day, hour) = (field(0..4), field(5..7), field(8..10), field(11..13));
    let shifted_year = year - i64::from(month <= 2);
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year.rem_euclid(400);
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * 146_097 + day_of_era - 719_468) * 24 + hour
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub fn agent_tokens(out: &ScanOutput, agent: AgentId) -> u64 {
    out.hourly
        .iter()
        .filter(|row| row.agent == agent)
        .map(|row| row.tokens.total())
        .sum()
}

pub fn agent_hours(out: &ScanOutput, agent: AgentId) -> Vec<(i64, u64)> {
    out.hourly
        .iter()
        .filter(|row| row.agent == agent)
        .map(|row| (row.hour_utc, row.tokens.total()))
        .collect()
}

pub fn agent_skips(out: &ScanOutput, agent: AgentId) -> SkipCounts {
    out.diagnostics
        .agents
        .iter()
        .find(|a| a.agent == agent)
        .map(|a| a.skipped)
        .unwrap_or_default()
}

pub fn files_below(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

pub fn tree_state(root: &Path) -> Vec<(PathBuf, Vec<u8>, SystemTime)> {
    files_below(root)
        .into_iter()
        .map(|path| {
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            let bytes = fs::read(&path).unwrap();
            (
                path.strip_prefix(root).unwrap().to_path_buf(),
                bytes,
                modified,
            )
        })
        .collect()
}

pub fn settle(root: &Path) {
    for file in files_below(root) {
        set_mtime(&file, DAY_1_NOON_SECS);
    }
}

pub fn copy_tree(from: &Path, to: &Path) {
    for file in files_below(from) {
        let target = to.join(file.strip_prefix(from).unwrap());
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(&file, &target).unwrap();
    }
}

pub fn golden_tree(root: &Path) -> ScanConfig {
    let mut cfg = ScanConfig::empty();
    for fixture in fixtures::all() {
        (fixture.store)(root, &mut cfg);
    }
    cfg
}

pub fn golden_files() -> u64 {
    fixtures::all().iter().map(|f| f.expected.files).sum()
}
