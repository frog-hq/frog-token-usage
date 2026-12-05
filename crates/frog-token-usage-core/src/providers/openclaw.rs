use super::{decode_json, no_file, read_jsonl, AgentId, AgentSpec, Env, ParsedFile, TimeAnchor};
use crate::model::{ScanConfig, SkipCounts, SkipReason, TokenCounts, UsageRecord};
use crate::util::{
    cost_usd_to_micros, decode_zstd_slice, json_u64, open_sqlite_snapshot, parse_timestamp_ms,
    sqlite_table_exists,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) const SPEC: AgentSpec = AgentSpec {
    id: AgentId::OpenClaw,
    slug: "openclaw",
    aliases: &["open-claw"],
    title: "OpenClaw",
    env: &[],
    default_roots,
    extra_roots: None,
    files: "`openclaw-agent.sqlite`, `*.jsonl` and their archived copies",
    is_candidate: is_openclaw_candidate,
    holds_whole_history: no_file,
    parse: parse_file,
};

fn default_roots(env: &Env) -> Vec<PathBuf> {
    env.home()
        .map(|home| vec![home.join(".openclaw/agents")])
        .unwrap_or_default()
}

enum Event {
    Usage(Box<UsageRecord>),
    Untimestamped,
    NoUsage,
}

fn is_openclaw_candidate(path: &Path) -> bool {
    let path_str = path.to_string_lossy();
    if path_str.contains("/codex-home/") || path_str.contains("\\codex-home\\") {
        return false;
    }
    if path_str.contains("session-sqlite-import-archive") && !path_str.contains("archive-tier.") {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name == "incognito-openclaw-agent.sqlite" {
        return false;
    }
    if name == "openclaw-agent.sqlite" {
        return true;
    }
    name.ends_with(".jsonl")
        || name.contains(".jsonl.deleted.")
        || name.contains(".jsonl.reset.")
        || name.contains(".jsonl.imported-")
}

fn parse_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    if path.file_name().and_then(|n| n.to_str()) == Some("openclaw-agent.sqlite") {
        return parse_openclaw_sqlite(path, config);
    }
    let session_id = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split(".jsonl").next())
        .unwrap_or("openclaw-session")
        .to_string();

    let mut records = Vec::new();
    let mut anchor = TimeAnchor::default();
    let mut rejected = SkipCounts::default();
    let mut skipped = read_jsonl(path, config, |idx, line| {
        match parse_openclaw_event_json(&session_id, idx as i64, line, &mut anchor, &mut rejected) {
            Event::Usage(rec) => records.push(*rec),
            Event::Untimestamped => rejected.add(SkipReason::UntimestampedEvent, 1),
            Event::NoUsage => {}
        }
    });
    skipped.merge(&rejected);
    ParsedFile { records, skipped }
}

fn parse_openclaw_sqlite(path: &Path, config: &ScanConfig) -> ParsedFile {
    let conn = match open_sqlite_snapshot(path, config.max_file_bytes) {
        Ok(conn) => conn,
        Err(reason) => return ParsedFile::skipped_for(reason),
    };
    let mut parsed = ParsedFile::default();
    if !sqlite_table_exists(&conn, "transcript_events") {
        return parsed;
    }

    let sql = "SELECT rowid, COALESCE(session_key, 'openclaw'), event_json, event_zstd FROM transcript_events ORDER BY rowid ASC";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0).unwrap_or(0),
            r.get::<_, String>(1).unwrap_or_default(),
            r.get::<_, Option<String>>(2).ok().flatten(),
            r.get::<_, Option<Vec<u8>>>(3).ok().flatten(),
        ))
    }) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };

    let mut session_anchors: HashMap<String, TimeAnchor> = HashMap::new();
    for row in rows {
        let Ok((rowid, session_key, ev_json, ev_zstd)) = row else {
            parsed.skipped.add(SkipReason::Unreadable, 1);
            break;
        };
        let text = match (ev_json, ev_zstd) {
            (Some(text), _) => text,
            (None, Some(blob)) => {
                let Some(decoded) = decode_zstd_slice(&blob, config.max_zstd_decoded_bytes) else {
                    parsed.skipped.add(SkipReason::TruncatedZstd, 1);
                    continue;
                };
                match String::from_utf8(decoded) {
                    Ok(text) => text,
                    Err(_) => {
                        parsed.skipped.add(SkipReason::InvalidUtf8, 1);
                        continue;
                    }
                }
            }
            (None, None) => continue,
        };
        let anchor = session_anchors.entry(session_key.clone()).or_default();
        match parse_openclaw_event_json(&session_key, rowid, &text, anchor, &mut parsed.skipped) {
            Event::Usage(rec) => parsed.records.push(*rec),
            Event::Untimestamped => parsed.skipped.add(SkipReason::UntimestampedEvent, 1),
            Event::NoUsage => {}
        }
    }

    parsed
}

fn parse_openclaw_event_json(
    session_id: &str,
    rowid: i64,
    line: &str,
    anchor: &mut TimeAnchor,
    skipped: &mut SkipCounts,
) -> Event {
    if !line.contains("\"usage\"") {
        return Event::NoUsage;
    }
    let Some(v) = decode_json(line, skipped) else {
        return Event::NoUsage;
    };
    let msg = v.get("message");
    let explicit_ts = v.get("timestamp").and_then(parse_timestamp_ms).or_else(|| {
        msg.and_then(|m| m.get("timestamp"))
            .and_then(parse_timestamp_ms)
    });
    let stamped = anchor.stamp(explicit_ts);

    if v.get("type").and_then(Value::as_str) != Some("message") {
        return Event::NoUsage;
    }
    let Some(msg) = msg else {
        return Event::NoUsage;
    };
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return Event::NoUsage;
    }
    let Some(usage) = msg.get("usage") else {
        return Event::NoUsage;
    };

    let input = json_u64(usage, "input").max(json_u64(usage, "inputTokens"));
    let cache_read = json_u64(usage, "cacheRead").max(json_u64(usage, "cacheReadTokens"));
    let cache_write = json_u64(usage, "cacheWrite").max(json_u64(usage, "cacheWriteTokens"));
    let raw_out = json_u64(usage, "output").max(json_u64(usage, "outputTokens"));
    let reasoning = json_u64(usage, "reasoning").max(json_u64(usage, "reasoningTokens"));
    let total_reported = json_u64(usage, "totalTokens");
    let (output, norm_reasoning) = if total_reported > 0
        && input
            .saturating_add(cache_read)
            .saturating_add(cache_write)
            .saturating_add(raw_out)
            == total_reported
        && reasoning <= raw_out
    {
        (raw_out.saturating_sub(reasoning), reasoning)
    } else {
        (raw_out, reasoning)
    };

    let tokens = TokenCounts {
        input,
        cache_write,
        cache_read,
        output,
        reasoning: norm_reasoning,
    };
    if tokens.total() == 0 {
        return Event::NoUsage;
    }
    let Some(ts_ms) = stamped else {
        return Event::Untimestamped;
    };

    let model = msg
        .get("model")
        .or_else(|| v.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let codex_mirror_turn = extract_codex_mirror_ids(&v, msg);

    let ev_id = v
        .get("id")
        .or_else(|| msg.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let dedup_key = if let Some((ref th, ref tu)) = codex_mirror_turn {
        format!("openclaw:codex-mirror:{th}:{tu}")
    } else if !ev_id.is_empty() {
        match explicit_ts {
            Some(t) => format!(
                "openclaw:{ev_id}:{t}:{}:{}",
                tokens.context_input_total(),
                tokens.billed_output_total()
            ),
            None => format!(
                "openclaw:{ev_id}:{}:{}",
                tokens.context_input_total(),
                tokens.billed_output_total()
            ),
        }
    } else {
        format!(
            "openclaw:row:{session_id}:{rowid}:{ts_ms}:{}:{}",
            tokens.context_input_total(),
            tokens.billed_output_total()
        )
    };

    let cost_micros = usage
        .get("cost")
        .and_then(|c| {
            c.as_f64()
                .or_else(|| c.get("total").and_then(Value::as_f64))
        })
        .and_then(cost_usd_to_micros);

    Event::Usage(Box::new(UsageRecord {
        agent: AgentId::OpenClaw,
        session_id: session_id.to_string(),
        dedup_key,
        codex_mirror_turn,
        model,
        timestamp_ms: ts_ms,
        tokens,
        cache_write_1h: 0,
        reported_cost_micros: cost_micros,
        restamped_copies: None,
    }))
}

fn extract_codex_mirror_ids(root: &Value, msg: &Value) -> Option<(String, String)> {
    for candidate in [
        msg.get("codex"),
        root.get("codex"),
        msg.get("meta").and_then(|m| m.get("codex")),
        root.get("meta").and_then(|m| m.get("codex")),
    ]
    .into_iter()
    .flatten()
    {
        let th = candidate
            .get("threadId")
            .or_else(|| candidate.get("thread_id"))
            .and_then(Value::as_str)?;
        let tu = candidate
            .get("turnId")
            .or_else(|| candidate.get("turn_id"))
            .and_then(Value::as_str)?;
        if !th.is_empty() && !tu.is_empty() {
            return Some((th.to_string(), tu.to_string()));
        }
    }
    None
}
