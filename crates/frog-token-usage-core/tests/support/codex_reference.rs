//! The rule that counts a Codex response once, as `docs/reference.md` states
//! it and as it was measured on real rollouts, written a second time: it
//! reads the rollouts directly and shares no code with the parser or the
//! fold. It covers responses that carry both a total and a
//! `last_token_usage`, and takes the first `session_meta` for the rollout's
//! own.

use super::hour_utc;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

pub type Counts = [u64; 5];

const FIELDS: [&str; 5] = [
    "input_tokens",
    "cached_input_tokens",
    "cache_write_input_tokens",
    "output_tokens",
    "reasoning_output_tokens",
];

struct Response {
    file: usize,
    line: usize,
    at_ms: i64,
    is_first_of_an_unforked_thread: bool,
    counted: Counts,
}

fn raw(usage: &Value) -> Counts {
    FIELDS.map(|field| usage[field].as_u64().unwrap_or(0))
}

fn at_ms(timestamp: &str) -> i64 {
    let field = |range: std::ops::Range<usize>| timestamp[range].parse::<i64>().unwrap();
    let millis = match timestamp.as_bytes()[19] {
        b'.' => field(20..23),
        _ => 0,
    };
    hour_utc(&format!("{}Z", &timestamp[..19])) * 3_600_000
        + field(14..16) * 60_000
        + field(17..19) * 1_000
        + millis
}

fn counted(last: Counts) -> Counts {
    let [input, cached, written, output, reasoning] = last;
    let uncached = input.max(cached) - cached;
    let written = written.min(uncached);
    let reasoning = reasoning.min(output);
    [
        uncached - written,
        written,
        cached,
        output - reasoning,
        reasoning,
    ]
}

/// Per UTC hour, the five counts and the number of responses the rule
/// counts in the rollouts at `paths`.
pub fn hours(paths: &[PathBuf]) -> BTreeMap<i64, (Counts, u32)> {
    let mut by_usage: BTreeMap<(Counts, Counts), Vec<Response>> = BTreeMap::new();
    for (file, path) in paths.iter().enumerate() {
        let mut names_its_parent: Option<bool> = None;
        let mut previous_total: Option<Counts> = None;
        for (line, text) in fs::read_to_string(path).unwrap().lines().enumerate() {
            let record: Value = serde_json::from_str(text).unwrap();
            let payload = &record["payload"];
            if record["type"] == "session_meta" {
                names_its_parent.get_or_insert(payload["forked_from_id"].is_string());
            }
            if payload["type"] != "token_count" {
                continue;
            }
            let (total, last) = (
                raw(&payload["info"]["total_token_usage"]),
                raw(&payload["info"]["last_token_usage"]),
            );
            assert!(
                total != [0; 5] && payload["info"]["last_token_usage"].is_object(),
                "the reference covers responses with a total and a last usage"
            );
            if previous_total.replace(total) == Some(total) {
                continue;
            }
            if counted(last) == [0; 5] {
                continue;
            }
            by_usage.entry((total, last)).or_default().push(Response {
                file,
                line,
                at_ms: at_ms(record["timestamp"].as_str().unwrap()),
                is_first_of_an_unforked_thread: total == last && names_its_parent != Some(true),
                counted: counted(last),
            });
        }
    }

    let mut hours: BTreeMap<i64, (Counts, u32)> = BTreeMap::new();
    for mut same_usage in by_usage.into_values() {
        same_usage.sort_by_key(|response| (response.at_ms, response.file, response.line));
        let original_at_ms = same_usage[0].at_ms;
        for (position, response) in same_usage.iter().enumerate() {
            let is_counted = position == 0
                || (response.is_first_of_an_unforked_thread && response.at_ms != original_at_ms);
            if is_counted {
                let (counts, responses) = hours
                    .entry(response.at_ms.div_euclid(3_600_000))
                    .or_default();
                for (sum, count) in counts.iter_mut().zip(response.counted) {
                    *sum += count;
                }
                *responses += 1;
            }
        }
    }
    hours
}
