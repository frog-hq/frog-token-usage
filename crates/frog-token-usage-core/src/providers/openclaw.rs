use crate::model::{AgentId, ScanConfig, TokenCounts, UsageRecord};
use crate::util::{
    cost_usd_to_micros, decode_zstd_slice, file_mtime_ms, for_each_complete_jsonl_line, json_u64,
    open_readonly_sqlite, parse_timestamp_ms, sqlite_table_exists,
};
use serde_json::Value;
use std::fs::Metadata;
use std::path::Path;

pub fn is_openclaw_candidate(path: &Path) -> bool {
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

pub fn parse_file(path: &Path, metadata: &Metadata, config: &ScanConfig) -> Vec<UsageRecord> {
    let fallback_ts = file_mtime_ms(metadata);
    if path.file_name().and_then(|n| n.to_str()) == Some("openclaw-agent.sqlite") {
        return parse_openclaw_sqlite(path, fallback_ts, config);
    }
    let session_id = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split(".jsonl").next())
        .unwrap_or("openclaw-session")
        .to_string();

    let mut out = Vec::new();
    let _ = for_each_complete_jsonl_line(
        path,
        config.max_line_bytes,
        config.max_zstd_decoded_bytes,
        |idx, line| {
            if let Some(rec) = parse_openclaw_event_json(&session_id, idx as i64, line, fallback_ts)
            {
                out.push(rec);
            }
        },
    );
    out
}

fn parse_openclaw_sqlite(path: &Path, fallback_ts: i64, config: &ScanConfig) -> Vec<UsageRecord> {
    let Some(conn) = open_readonly_sqlite(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    if sqlite_table_exists(&conn, "transcript_events") {
        let sql = "SELECT rowid, COALESCE(session_key, 'openclaw'), event_json, event_zstd FROM transcript_events ORDER BY rowid ASC";
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0).unwrap_or(0),
                    r.get::<_, String>(1).unwrap_or_default(),
                    r.get::<_, Option<String>>(2).ok().flatten(),
                    r.get::<_, Option<Vec<u8>>>(3).ok().flatten(),
                ))
            }) {
                for row in rows.flatten() {
                    let (rowid, session_key, ev_json, ev_zstd) = row;
                    if let Some(text) = ev_json {
                        if let Some(rec) =
                            parse_openclaw_event_json(&session_key, rowid, &text, fallback_ts)
                        {
                            out.push(rec);
                        }
                    } else if let Some(blob) = ev_zstd {
                        if let Some(decoded) =
                            decode_zstd_slice(&blob, config.max_zstd_decoded_bytes)
                        {
                            if let Ok(text) = std::str::from_utf8(&decoded) {
                                if let Some(rec) = parse_openclaw_event_json(
                                    &session_key,
                                    rowid,
                                    text,
                                    fallback_ts,
                                ) {
                                    out.push(rec);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    out
}

fn parse_openclaw_event_json(
    session_id: &str,
    rowid: i64,
    line: &str,
    fallback_ts: i64,
) -> Option<UsageRecord> {
    if !line.contains("\"usage\"") {
        return None;
    }
    let v = serde_json::from_str::<Value>(line).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let msg = v.get("message")?;
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let usage = msg.get("usage")?;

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
        return None;
    }

    let explicit_ts = v
        .get("timestamp")
        .and_then(parse_timestamp_ms)
        .or_else(|| msg.get("timestamp").and_then(parse_timestamp_ms));
    let ts_ms = explicit_ts.unwrap_or(fallback_ts);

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

    Some(UsageRecord {
        agent: AgentId::OpenClaw,
        session_id: session_id.to_string(),
        dedup_key,
        codex_mirror_turn,
        model,
        timestamp_ms: ts_ms,
        tokens,
        reported_cost_micros: cost_micros,
    })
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
