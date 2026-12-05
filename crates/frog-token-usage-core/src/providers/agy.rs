use super::{has_ext, no_file, AgentId, AgentSpec, Env, ParsedFile, TimeAnchor};
use crate::model::{ScanConfig, SkipReason, TokenCounts, UsageRecord};
use crate::util::{json_u64, open_sqlite_snapshot, parse_timestamp_ms, sqlite_table_exists};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) const SPEC: AgentSpec = AgentSpec {
    id: AgentId::Agy,
    slug: "agy",
    aliases: &["antigravity", "antigravity-cli"],
    title: "Antigravity",
    env: &[],
    default_roots,
    extra_roots: None,
    files: "`*.db`, `*.json`",
    is_candidate,
    holds_whole_history: no_file,
    parse: parse_file,
};

fn default_roots(env: &Env) -> Vec<PathBuf> {
    env.home()
        .map(|home| {
            vec![
                home.join(".gemini/antigravity-cli/conversations"),
                home.join(".gemini/antigravity/conversations"),
            ]
        })
        .unwrap_or_default()
}

fn is_candidate(path: &Path) -> bool {
    has_ext(path, "db") || has_ext(path, "json")
}

const MIN_PLAUSIBLE_GENERATION_MS: i64 = 1_600_000_000_000;
const PLANNER_RESPONSE_STEP_TYPE: i64 = 15;

enum Generation {
    Usage(Box<UsageRecord>),
    Untimestamped,
    InvalidJson,
    NoUsage,
}

#[derive(Default)]
struct StepTimestamps {
    by_response_id: HashMap<Vec<u8>, i64>,
    by_generation_index: HashMap<u64, i64>,
}

impl StepTimestamps {
    fn lookup(&self, response_id: Option<&[u8]>, generation_index: i64) -> Option<i64> {
        response_id
            .and_then(|rid| self.by_response_id.get(rid))
            .or_else(|| {
                u64::try_from(generation_index)
                    .ok()
                    .and_then(|idx| self.by_generation_index.get(&idx))
            })
            .copied()
    }
}

fn read_step_timestamps(conn: &rusqlite::Connection) -> StepTimestamps {
    let mut found = StepTimestamps::default();
    if !sqlite_table_exists(conn, "steps") {
        return found;
    }
    let Ok(mut stmt) =
        conn.prepare("SELECT metadata FROM steps WHERE step_type = ?1 ORDER BY rowid ASC")
    else {
        return found;
    };
    let Ok(rows) = stmt.query_map([PLANNER_RESPONSE_STEP_TYPE], |row| {
        row.get::<_, Option<Vec<u8>>>(0)
    }) else {
        return found;
    };
    for metadata in rows.flatten().flatten() {
        let Some(created_ms) = extract_proto_timestamp_field(&metadata, 1)
            .filter(|&t| t > MIN_PLAUSIBLE_GENERATION_MS)
        else {
            continue;
        };
        if let Some(response_id) = find_length_delimited_field(&metadata, 9)
            .and_then(|usage| find_length_delimited_field(usage, 11))
            .filter(|rid| !rid.is_empty())
        {
            found
                .by_response_id
                .entry(response_id.to_vec())
                .or_insert(created_ms);
        }
        if let Some(generation_index) =
            find_length_delimited_field(&metadata, 20).and_then(|r| find_varint_field(r, 3))
        {
            found
                .by_generation_index
                .entry(generation_index)
                .or_insert(created_ms);
        }
    }
    found
}

fn parse_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    let session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("agy-session")
        .to_string();

    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        return parse_json_export(path, &session_id);
    }

    let conn = match open_sqlite_snapshot(path, config.max_file_bytes) {
        Ok(conn) => conn,
        Err(reason) => return ParsedFile::skipped_for(reason),
    };
    if !sqlite_table_exists(&conn, "gen_metadata") {
        return ParsedFile::default();
    }

    let session_created_ms = read_trajectory_created_ms(&conn);
    let step_timestamps = read_step_timestamps(&conn);
    let Ok(mut stmt) = conn.prepare("SELECT rowid, data FROM gen_metadata ORDER BY rowid ASC")
    else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };
    let Ok(rows) = stmt.query_map([], |row| {
        let rowid: i64 = row.get(0)?;
        let bytes = match row.get_ref(1)? {
            rusqlite::types::ValueRef::Blob(b) => b.to_vec(),
            rusqlite::types::ValueRef::Text(t) => t.to_vec(),
            _ => Vec::new(),
        };
        Ok((rowid, bytes))
    }) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };

    let mut parsed = ParsedFile::default();
    let mut last_known_model: Option<String> = None;

    for row in rows {
        let Ok((rowid, blob)) = row else {
            parsed.skipped.add(SkipReason::Unreadable, 1);
            break;
        };
        if blob.is_empty() {
            continue;
        }
        match decode_gen_metadata_blob(
            &blob,
            &session_id,
            rowid,
            &step_timestamps,
            session_created_ms,
        ) {
            Generation::Usage(mut rec) => {
                if rec.model == "unknown" {
                    if let Some(prev) = &last_known_model {
                        rec.model.clone_from(prev);
                    }
                } else {
                    last_known_model = Some(rec.model.clone());
                }
                parsed.records.push(*rec);
            }
            Generation::Untimestamped => parsed.skipped.add(SkipReason::UntimestampedEvent, 1),
            Generation::InvalidJson => parsed.skipped.add(SkipReason::InvalidJson, 1),
            Generation::NoUsage => {}
        }
    }

    parsed
}

fn read_trajectory_created_ms(conn: &rusqlite::Connection) -> Option<i64> {
    for table in ["trajectory_metadata_blob", "metadata"] {
        if !sqlite_table_exists(conn, table) {
            continue;
        }
        let sql = format!("SELECT data FROM {table} LIMIT 1");
        if let Ok(blob) = conn.query_row(&sql, [], |r| r.get::<_, Vec<u8>>(0)) {
            if let Some(ts) =
                extract_proto_timestamp_field(&blob, 2).filter(|&t| t > MIN_PLAUSIBLE_GENERATION_MS)
            {
                return Some(ts);
            }
        }
    }
    None
}

fn decode_gen_metadata_blob(
    blob: &[u8],
    session_id: &str,
    rowid: i64,
    step_timestamps: &StepTimestamps,
    session_created_ms: Option<i64>,
) -> Generation {
    if blob.first().copied() == Some(b'{') {
        return match serde_json::from_slice::<Value>(blob) {
            Ok(v) => parse_gen_json_value(&v, session_id, rowid, session_created_ms),
            Err(_) => Generation::InvalidJson,
        };
    }

    let Some(chat_model) = find_length_delimited_field(blob, 1) else {
        return Generation::NoUsage;
    };
    let mut response_model: Option<String> = None;
    let mut display_label: Option<String> = None;
    let mut gen_ts_ms: Option<i64> = None;
    let mut usage_msg: Option<&[u8]> = None;

    for_each_proto_field(chat_model, |field_no, wire_type, payload| {
        match (field_no, wire_type) {
            (19, 2) => {
                if let Ok(s) = std::str::from_utf8(payload) {
                    if !s.trim().is_empty() {
                        response_model = Some(s.trim().to_string());
                    }
                }
            }
            (21, 2) => {
                if let Ok(s) = std::str::from_utf8(payload) {
                    if !s.trim().is_empty() {
                        display_label = Some(s.trim().to_string());
                    }
                }
            }
            (9, 2) => {
                if let Some(ts) = extract_proto_timestamp_field(payload, 4) {
                    gen_ts_ms = Some(ts);
                }
            }
            (4, 2) => {
                usage_msg = Some(payload);
            }
            _ => {}
        }
    });

    let Some(usage_bytes) = usage_msg else {
        return Generation::NoUsage;
    };
    let mut input = 0u64;
    let mut total_output = 0u64;
    let mut cache_write = 0u64;
    let mut cache_read = 0u64;
    let mut thinking = 0u64;
    let mut response_id: Option<&[u8]> = None;

    for_each_proto_field(usage_bytes, |field_no, wire_type, payload| {
        match (field_no, wire_type) {
            (2, 0) => input = decode_varint_payload(payload),
            (3, 0) => total_output = decode_varint_payload(payload),
            (4, 0) => cache_write = decode_varint_payload(payload),
            (5, 0) => cache_read = decode_varint_payload(payload),
            (9, 0) => thinking = decode_varint_payload(payload),
            (11, 2) => response_id = Some(payload).filter(|rid| !rid.is_empty()),
            _ => {}
        }
    });

    let reasoning = thinking.min(total_output);
    let output = total_output.saturating_sub(reasoning);
    let tokens = TokenCounts {
        input,
        cache_write,
        cache_read,
        output,
        reasoning,
    };
    if tokens.total() == 0 {
        return Generation::NoUsage;
    }

    let model = response_model
        .or_else(|| display_label.map(|l| normalize_agy_label(&l)))
        .unwrap_or_else(|| "unknown".to_string());

    let Some(timestamp_ms) = step_timestamps
        .lookup(response_id, rowid)
        .or(gen_ts_ms.filter(|&t| t > MIN_PLAUSIBLE_GENERATION_MS))
        .or(session_created_ms)
    else {
        return Generation::Untimestamped;
    };

    let response_text = response_id
        .and_then(|rid| std::str::from_utf8(rid).ok())
        .map(str::trim)
        .filter(|rid| !rid.is_empty());
    let dedup_key = match response_text {
        Some(rid) => format!("agy:resp:{rid}"),
        None => format!(
            "agy:row:{session_id}:{rowid}:{}:{}",
            tokens.context_input_total(),
            tokens.billed_output_total()
        ),
    };

    Generation::Usage(Box::new(UsageRecord {
        agent: AgentId::Agy,
        session_id: session_id.to_string(),
        dedup_key,
        codex_mirror_turn: None,
        model,
        timestamp_ms,
        tokens,
        cache_write_1h: 0,
        reported_cost_micros: None,
        restamped_copies: None,
    }))
}

fn normalize_agy_label(label: &str) -> String {
    let base = label.split('(').next().unwrap_or(label).trim();
    base.to_ascii_lowercase().replace(' ', "-")
}

fn parse_json_export(path: &Path, session_id: &str) -> ParsedFile {
    let Ok(bytes) = std::fs::read(path) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return ParsedFile::skipped_for(SkipReason::Unreadable);
    };
    let mut parsed = ParsedFile::default();
    let mut anchor = TimeAnchor::default();
    anchor.observe(
        v.get("createdAt")
            .or_else(|| v.get("timestamp"))
            .and_then(parse_timestamp_ms),
    );
    let items = v
        .get("steps")
        .or_else(|| v.get("messages"))
        .and_then(Value::as_array)
        .map_or(std::slice::from_ref(&v), Vec::as_slice);
    for (idx, item) in items.iter().enumerate() {
        let stamped = anchor.stamp(item.get("timestamp").and_then(parse_timestamp_ms));
        match parse_gen_json_value(item, session_id, idx as i64, stamped) {
            Generation::Usage(rec) => parsed.records.push(*rec),
            Generation::Untimestamped => parsed.skipped.add(SkipReason::UntimestampedEvent, 1),
            Generation::InvalidJson | Generation::NoUsage => {}
        }
    }
    parsed
}

fn parse_gen_json_value(
    v: &Value,
    session_id: &str,
    rowid: i64,
    anchor_ts: Option<i64>,
) -> Generation {
    let Some(usage) = v.get("usage").or_else(|| v.get("modelUsage")) else {
        return Generation::NoUsage;
    };
    let input = json_u64(usage, "inputTokens").max(json_u64(usage, "input_tokens"));
    let total_out = json_u64(usage, "outputTokens").max(json_u64(usage, "output_tokens"));
    let cache_write =
        json_u64(usage, "cacheWriteTokens").max(json_u64(usage, "cache_write_tokens"));
    let cache_read = json_u64(usage, "cacheReadTokens").max(json_u64(usage, "cache_read_tokens"));
    let thinking = json_u64(usage, "thinkingOutputTokens")
        .max(json_u64(usage, "reasoning_tokens"))
        .min(total_out);
    let tokens = TokenCounts {
        input,
        cache_write,
        cache_read,
        output: total_out.saturating_sub(thinking),
        reasoning: thinking,
    };
    if tokens.total() == 0 {
        return Generation::NoUsage;
    }
    let model = v
        .get("responseModel")
        .or_else(|| v.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let Some(ts) = v
        .get("timestamp")
        .and_then(parse_timestamp_ms)
        .or(anchor_ts)
    else {
        return Generation::Untimestamped;
    };
    let rid = usage
        .get("responseId")
        .or_else(|| v.get("responseId"))
        .and_then(Value::as_str);
    let dedup_key = match rid {
        Some(r) if !r.is_empty() => format!("agy:resp:{r}"),
        _ => format!("agy:json:{session_id}:{rowid}"),
    };
    Generation::Usage(Box::new(UsageRecord {
        agent: AgentId::Agy,
        session_id: session_id.to_string(),
        dedup_key,
        codex_mirror_turn: None,
        model,
        timestamp_ms: ts,
        tokens,
        cache_write_1h: 0,
        reported_cost_micros: None,
        restamped_copies: None,
    }))
}

fn find_length_delimited_field(buf: &[u8], target_field: u64) -> Option<&[u8]> {
    let mut found = None;
    for_each_proto_field(buf, |field_no, wire_type, payload| {
        if field_no == target_field && wire_type == 2 && found.is_none() {
            found = Some(payload);
        }
    });
    found
}

fn find_varint_field(buf: &[u8], target_field: u64) -> Option<u64> {
    let mut found = None;
    for_each_proto_field(buf, |field_no, wire_type, payload| {
        if field_no == target_field && wire_type == 0 && found.is_none() {
            found = Some(decode_varint_payload(payload));
        }
    });
    found
}

fn extract_proto_timestamp_field(buf: &[u8], field_no: u64) -> Option<i64> {
    let ts_msg = find_length_delimited_field(buf, field_no)?;
    let mut secs = 0u64;
    let mut nanos = 0u64;
    for_each_proto_field(ts_msg, |fno, wtype, payload| {
        if wtype == 0 {
            if fno == 1 {
                secs = decode_varint_payload(payload);
            } else if fno == 2 {
                nanos = decode_varint_payload(payload);
            }
        }
    });
    if secs == 0 || secs == u64::MAX {
        return None;
    }
    i64::try_from(secs)
        .ok()?
        .checked_mul(1_000)?
        .checked_add(i64::try_from(nanos / 1_000_000).unwrap_or(0))
}

fn for_each_proto_field<'a, F>(buf: &'a [u8], mut f: F)
where
    F: FnMut(u64, u8, &'a [u8]),
{
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some((tag, next)) = read_varint(buf, pos) else {
            break;
        };
        pos = next;
        let field_no = tag >> 3;
        let wire_type = (tag & 0x07) as u8;
        if field_no == 0 {
            break;
        }
        match wire_type {
            0 => {
                let start = pos;
                let Some((_, after)) = read_varint(buf, pos) else {
                    break;
                };
                f(field_no, 0, &buf[start..after]);
                pos = after;
            }
            1 => {
                let Some(end) = pos.checked_add(8).filter(|&e| e <= buf.len()) else {
                    break;
                };
                f(field_no, 1, &buf[pos..end]);
                pos = end;
            }
            2 => {
                let Some((len_u64, after_len)) = read_varint(buf, pos) else {
                    break;
                };
                let Ok(len) = usize::try_from(len_u64) else {
                    break;
                };
                let Some(end) = after_len.checked_add(len).filter(|&e| e <= buf.len()) else {
                    break;
                };
                f(field_no, 2, &buf[after_len..end]);
                pos = end;
            }
            5 => {
                let Some(end) = pos.checked_add(4).filter(|&e| e <= buf.len()) else {
                    break;
                };
                f(field_no, 5, &buf[pos..end]);
                pos = end;
            }
            _ => break,
        }
    }
}

fn read_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while pos < buf.len() && shift < 64 {
        let byte = buf[pos];
        pos += 1;
        val |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Some((val, pos));
        }
        shift += 7;
    }
    None
}

fn decode_varint_payload(payload: &[u8]) -> u64 {
    read_varint(payload, 0).map_or(0, |(v, _)| v)
}
