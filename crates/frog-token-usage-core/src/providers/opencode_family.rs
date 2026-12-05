use super::{decode_json, AgentId, AgentSpec, Env, ParsedFile, TimeAnchor};
use crate::model::{ScanConfig, SkipReason, TokenCounts, UsageRecord};
use crate::util::{
    cost_usd_to_micros, json_u64, normalize_epoch_to_ms, open_sqlite_snapshot, parse_timestamp_ms,
    sqlite_table_exists,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) const OPENCODE: AgentSpec = AgentSpec {
    id: AgentId::OpenCode,
    slug: "opencode",
    aliases: &["open-code"],
    title: "OpenCode",
    env: &["OPENCODE_DATA_DIR", "XDG_DATA_HOME"],
    default_roots: opencode_roots,
    extra_roots: None,
    files: "`*.json`",
    is_candidate: is_opencode_candidate,
    holds_whole_history: is_opencode_db,
    parse: parse_opencode_file,
};

pub(super) const KILO: AgentSpec = AgentSpec {
    id: AgentId::Kilo,
    slug: "kilo",
    aliases: &["kilocode", "kilo-code"],
    title: "Kilo Code",
    env: &["XDG_DATA_HOME", "XDG_CONFIG_HOME"],
    default_roots: kilo_roots,
    extra_roots: None,
    files: "`ui_messages.json`",
    is_candidate: is_kilo_candidate,
    holds_whole_history: is_kilo_db,
    parse: parse_kilo_file,
};

fn opencode_roots(env: &Env) -> Vec<PathBuf> {
    env.dir("OPENCODE_DATA_DIR")
        .or_else(|| env.xdg_data().map(|data| data.join("opencode")))
        .map(|dir| vec![dir.join("opencode.db"), dir.join("storage/message")])
        .unwrap_or_default()
}

const KILO_VSCODE_TASKS: [&str; 2] = [
    "Code/User/globalStorage/kilocode.kilo-code/tasks",
    "Cursor/User/globalStorage/kilocode.kilo-code/tasks",
];

fn kilo_roots(env: &Env) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = env.xdg_data() {
        roots.push(data.join("kilo/kilo.db"));
    }
    let editor_storage = [
        env.xdg_config(),
        env.home()
            .map(|home| home.join("Library/Application Support")),
    ];
    for storage in editor_storage.into_iter().flatten() {
        for tasks in KILO_VSCODE_TASKS {
            roots.push(storage.join(tasks));
        }
    }
    roots
}

enum Row {
    Usage(Box<UsageRecord>),
    Untimestamped,
    NoUsage,
}

fn is_named(path: &Path, name: &str) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some(name)
}

fn is_opencode_db(path: &Path) -> bool {
    is_named(path, "opencode.db")
}

fn is_kilo_db(path: &Path) -> bool {
    is_named(path, "kilo.db")
}

fn is_opencode_candidate(path: &Path) -> bool {
    if is_opencode_db(path) {
        return true;
    }
    super::has_ext(path, "json")
        && path
            .to_string_lossy()
            .replace('\\', "/")
            .contains("/message/")
}

fn is_kilo_candidate(path: &Path) -> bool {
    is_kilo_db(path) || is_named(path, "ui_messages.json")
}

fn parse_opencode_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    if is_opencode_db(path) {
        return parse_opencode_sqlite(AgentId::OpenCode, path, config);
    }
    let Ok(bytes) = std::fs::read(path) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };
    let fallback_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("opencode-msg");
    let mut parsed = ParsedFile::default();
    match parse_opencode_json_row(AgentId::OpenCode, fallback_id, None, &v, None) {
        Row::Usage(rec) => parsed.records.push(*rec),
        Row::Untimestamped => parsed.skipped.add(SkipReason::UntimestampedEvent, 1),
        Row::NoUsage => {}
    }
    parsed
}

fn parse_kilo_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    if is_kilo_db(path) {
        return parse_opencode_sqlite(AgentId::Kilo, path, config);
    }
    parse_kilocode_ui_messages(path)
}

const MESSAGE_QUERIES: [(&str, &str, &str); 2] = [
    (
        "message",
        "SELECT id, session_id, data, time_created FROM message ORDER BY rowid ASC",
        "SELECT id, session_id, data, NULL FROM message ORDER BY rowid ASC",
    ),
    (
        "session_message",
        "SELECT id, session_id, data, time_created FROM session_message WHERE type = 'assistant' ORDER BY rowid ASC",
        "SELECT id, session_id, data, NULL FROM session_message WHERE type = 'assistant' ORDER BY rowid ASC",
    ),
];

fn parse_opencode_sqlite(agent: AgentId, path: &Path, config: &ScanConfig) -> ParsedFile {
    let conn = match open_sqlite_snapshot(path, config.max_file_bytes) {
        Ok(conn) => conn,
        Err(reason) => return ParsedFile::skipped_for(reason),
    };
    let mut parsed = ParsedFile::default();
    let mut session_anchors: HashMap<String, TimeAnchor> = HashMap::new();

    for (table, sql_with_time, sql_without_time) in MESSAGE_QUERIES {
        if !sqlite_table_exists(&conn, table) {
            continue;
        }
        let Ok(mut stmt) = conn
            .prepare(sql_with_time)
            .or_else(|_| conn.prepare(sql_without_time))
        else {
            parsed.skipped.add(SkipReason::Unreadable, 1);
            continue;
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0).unwrap_or_default(),
                r.get::<_, String>(1).unwrap_or_default(),
                r.get::<_, String>(2).unwrap_or_default(),
                r.get::<_, Option<i64>>(3).ok().flatten(),
            ))
        }) else {
            parsed.skipped.add(SkipReason::Unreadable, 1);
            continue;
        };
        for row in rows {
            let Ok((row_id, sess_id, data_str, time_created)) = row else {
                parsed.skipped.add(SkipReason::Unreadable, 1);
                break;
            };
            let Some(v) = decode_json(&data_str, &mut parsed.skipped) else {
                continue;
            };
            let anchor = session_anchors.entry(sess_id.clone()).or_default();
            let row_ts = message_timestamp(&v).or(time_created.and_then(normalize_epoch_to_ms));
            match parse_opencode_json_row(
                agent,
                &row_id,
                Some(sess_id.as_str()).filter(|s| !s.is_empty()),
                &v,
                anchor.stamp(row_ts),
            ) {
                Row::Usage(rec) => parsed.records.push(*rec),
                Row::Untimestamped => parsed.skipped.add(SkipReason::UntimestampedEvent, 1),
                Row::NoUsage => {}
            }
        }
    }

    parsed
}

fn message_timestamp(v: &Value) -> Option<i64> {
    v.get("time").and_then(|t| {
        t.get("created")
            .and_then(parse_timestamp_ms)
            .or_else(|| t.get("completed").and_then(parse_timestamp_ms))
    })
}

fn parse_opencode_json_row(
    agent: AgentId,
    row_id: &str,
    col_session_id: Option<&str>,
    v: &Value,
    anchor_ts: Option<i64>,
) -> Row {
    if let Some(role) = v.get("role").and_then(Value::as_str) {
        if role != "assistant" {
            return Row::NoUsage;
        }
    }
    let Some(tokens_obj) = v.get("tokens") else {
        return Row::NoUsage;
    };
    let input = json_u64(tokens_obj, "input");
    let output = json_u64(tokens_obj, "output");
    let below_zero_output = tokens_obj
        .get("output")
        .and_then(Value::as_i64)
        .filter(|&signed| signed < 0)
        .map_or(0, i64::unsigned_abs);
    let reasoning = json_u64(tokens_obj, "reasoning").saturating_sub(below_zero_output);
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
        return Row::NoUsage;
    }
    let Some(ts_ms) = message_timestamp(v).or(anchor_ts) else {
        return Row::Untimestamped;
    };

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

    let cost_micros = v
        .get("cost")
        .and_then(Value::as_f64)
        .and_then(cost_usd_to_micros);

    Row::Usage(Box::new(UsageRecord {
        agent,
        session_id: session_id.clone(),
        dedup_key: format!("{}:{session_id}:{msg_id}", agent.slug()),
        codex_mirror_turn: None,
        model,
        timestamp_ms: ts_ms,
        tokens,
        cache_write_1h: 0,
        reported_cost_micros: cost_micros,
        restamped_copies: None,
    }))
}

fn parse_kilocode_ui_messages(path: &Path) -> ParsedFile {
    let Ok(bytes) = std::fs::read(path) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };
    let Ok(arr) = serde_json::from_slice::<Vec<Value>>(&bytes) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };

    let task_dir = path.parent();
    let session_id = task_dir
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("kilo-task")
        .to_string();

    let mut parsed = ParsedFile::default();
    let mut anchor = TimeAnchor::default();
    for (idx, entry) in arr.iter().enumerate() {
        let stamped = anchor.stamp(entry.get("ts").and_then(parse_timestamp_ms));
        let say = entry.get("say").and_then(Value::as_str).unwrap_or("");
        if say != "api_req_started" {
            continue;
        }
        let Some(text) = entry.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Some(payload) = decode_json(text, &mut parsed.skipped) else {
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
        let Some(ts_ms) = stamped else {
            parsed.skipped.add(SkipReason::UntimestampedEvent, 1);
            continue;
        };

        let model = payload
            .get("model")
            .or_else(|| payload.get("modelId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let cost_micros = payload
            .get("cost")
            .and_then(Value::as_f64)
            .and_then(cost_usd_to_micros);

        parsed.records.push(UsageRecord {
            agent: AgentId::Kilo,
            session_id: session_id.clone(),
            dedup_key: format!("kilo:ui:{session_id}:{idx}:{ts_ms}"),
            codex_mirror_turn: None,
            model,
            timestamp_ms: ts_ms,
            tokens,
            cache_write_1h: 0,
            reported_cost_micros: cost_micros,
            restamped_copies: None,
        });
    }

    parsed
}
