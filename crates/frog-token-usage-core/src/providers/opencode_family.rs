use crate::model::{AgentId, TokenCounts, UsageRecord};
use crate::util::{
    cost_usd_to_micros, file_mtime_ms, json_u64, open_readonly_sqlite, parse_timestamp_ms,
    sqlite_table_exists,
};
use serde_json::Value;
use std::fs::Metadata;
use std::path::Path;

pub fn is_opencode_candidate(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name == "opencode.db" {
        return true;
    }
    super::has_ext(path, "json")
        && path
            .to_string_lossy()
            .replace('\\', "/")
            .contains("/message/")
}

pub fn is_kilo_candidate(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "kilo.db" || name == "ui_messages.json"
}

pub fn parse_opencode_file(path: &Path, metadata: &Metadata) -> Vec<UsageRecord> {
    let fallback_ts = file_mtime_ms(metadata);
    if path.file_name().and_then(|n| n.to_str()) == Some("opencode.db") {
        return parse_opencode_sqlite(AgentId::OpenCode, path, fallback_ts);
    }
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let fallback_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("opencode-msg");
    parse_opencode_json_row(AgentId::OpenCode, fallback_id, None, &v, fallback_ts)
        .into_iter()
        .collect()
}

pub fn parse_kilo_file(path: &Path, metadata: &Metadata) -> Vec<UsageRecord> {
    let fallback_ts = file_mtime_ms(metadata);
    if path.file_name().and_then(|n| n.to_str()) == Some("kilo.db") {
        return parse_opencode_sqlite(AgentId::Kilo, path, fallback_ts);
    }
    parse_kilocode_ui_messages(path, fallback_ts)
}

fn parse_opencode_sqlite(agent: AgentId, path: &Path, fallback_ts: i64) -> Vec<UsageRecord> {
    let Some(conn) = open_readonly_sqlite(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    for (table, sql) in [
        (
            "message",
            "SELECT id, session_id, data FROM message ORDER BY rowid ASC",
        ),
        (
            "session_message",
            "SELECT id, session_id, data FROM session_message WHERE type = 'assistant' ORDER BY rowid ASC",
        ),
    ] {
        if !sqlite_table_exists(&conn, table) {
            continue;
        }
        let Ok(mut stmt) = conn.prepare(sql) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
            ))
        }) else {
            continue;
        };
        for row in rows.flatten() {
            let (row_id, sess_id, data_str) = row;
            let Ok(v) = serde_json::from_str::<Value>(&data_str) else {
                continue;
            };
            if let Some(rec) = parse_opencode_json_row(
                agent,
                &row_id,
                Some(sess_id.as_str()).filter(|s| !s.is_empty()),
                &v,
                fallback_ts,
            ) {
                out.push(rec);
            }
        }
    }

    out
}

fn parse_opencode_json_row(
    agent: AgentId,
    row_id: &str,
    col_session_id: Option<&str>,
    v: &Value,
    fallback_ts: i64,
) -> Option<UsageRecord> {
    if let Some(role) = v.get("role").and_then(Value::as_str) {
        if role != "assistant" {
            return None;
        }
    }
    let tokens_obj = v.get("tokens")?;
    let input = json_u64(tokens_obj, "input");
    let output = json_u64(tokens_obj, "output");
    let reasoning = json_u64(tokens_obj, "reasoning");
    let cache_obj = tokens_obj.get("cache");
    let cache_read = cache_obj.map_or(0, |c| json_u64(c, "read"));
    let cache_write = cache_obj.map_or(0, |c| json_u64(c, "write"));

    let tokens = TokenCounts {
        input,
        cache_write,
        cache_read,
        output,
        reasoning,
    };
    if tokens.total() == 0 {
        return None;
    }

    let model = v
        .get("modelID")
        .and_then(Value::as_str)
        .or_else(|| {
            v.get("model")
                .and_then(|m| m.as_str().or_else(|| m.get("id").and_then(Value::as_str)))
        })
        .unwrap_or("unknown")
        .to_string();

    let session_id = col_session_id
        .or_else(|| v.get("sessionID").and_then(Value::as_str))
        .or_else(|| v.get("session_id").and_then(Value::as_str))
        .unwrap_or("opencode-session")
        .to_string();

    let msg_id = v
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(row_id);

    let ts_ms = v
        .get("time")
        .and_then(|t| {
            t.get("created")
                .and_then(parse_timestamp_ms)
                .or_else(|| t.get("completed").and_then(parse_timestamp_ms))
        })
        .unwrap_or(fallback_ts);

    let cost_micros = v
        .get("cost")
        .and_then(Value::as_f64)
        .and_then(cost_usd_to_micros);

    Some(UsageRecord {
        agent,
        session_id: session_id.clone(),
        dedup_key: format!("{}:{session_id}:{msg_id}", agent.slug()),
        codex_mirror_turn: None,
        model,
        timestamp_ms: ts_ms,
        tokens,
        reported_cost_micros: cost_micros,
    })
}

fn parse_kilocode_ui_messages(path: &Path, fallback_ts: i64) -> Vec<UsageRecord> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_slice::<Vec<Value>>(&bytes) else {
        return Vec::new();
    };

    let task_dir = path.parent();
    let session_id = task_dir
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("kilo-task")
        .to_string();

    let task_model = task_dir
        .and_then(|d| std::fs::read_to_string(d.join("api_conversation_history.json")).ok())
        .and_then(|text| extract_xml_tag(&text, "model"))
        .unwrap_or_else(|| "unknown".to_string());

    let mut out = Vec::new();
    for (idx, entry) in arr.iter().enumerate() {
        let say = entry.get("say").and_then(Value::as_str).unwrap_or("");
        if say != "api_req_started" {
            continue;
        }
        let Some(text) = entry.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(text) else {
            continue;
        };

        let input = json_u64(&payload, "tokensIn");
        let output = json_u64(&payload, "tokensOut");
        let cache_read = json_u64(&payload, "cacheReads");
        let cache_write = json_u64(&payload, "cacheWrites");
        let reasoning = json_u64(&payload, "reasoningTokens");

        let tokens = TokenCounts {
            input,
            cache_write,
            cache_read,
            output,
            reasoning,
        };
        if tokens.total() == 0 {
            continue;
        }

        let ts_ms = entry
            .get("ts")
            .and_then(parse_timestamp_ms)
            .unwrap_or(fallback_ts);
        let model = payload
            .get("model")
            .or_else(|| payload.get("modelId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&task_model)
            .to_string();
        let cost_micros = payload
            .get("cost")
            .and_then(Value::as_f64)
            .and_then(cost_usd_to_micros);

        out.push(UsageRecord {
            agent: AgentId::Kilo,
            session_id: session_id.clone(),
            dedup_key: format!("kilo:ui:{session_id}:{idx}:{ts_ms}"),
            codex_mirror_turn: None,
            model,
            timestamp_ms: ts_ms,
            tokens,
            reported_cost_micros: cost_micros,
        });
    }

    out
}

fn extract_xml_tag(haystack: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = haystack.find(&open)? + open.len();
    let end = haystack[start..].find(&close)? + start;
    let val = haystack[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}
