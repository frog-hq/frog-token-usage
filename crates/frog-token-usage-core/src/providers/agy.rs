use crate::model::{AgentId, TokenCounts, UsageRecord};
use crate::util::{file_mtime_ms, open_readonly_sqlite, sqlite_table_exists};
use std::collections::HashMap;
use std::fs::Metadata;
use std::path::Path;

const MIN_PLAUSIBLE_GENERATION_MS: i64 = 1_600_000_000_000;
const PLANNER_RESPONSE_STEP_TYPE: i64 = 15;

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

pub fn parse_file(path: &Path, metadata: &Metadata) -> Vec<UsageRecord> {
    let fallback_ts = file_mtime_ms(metadata);
    let session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("agy-session")
        .to_string();

    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        return parse_json_export(path, &session_id, fallback_ts);
    }

    let Some(conn) = open_readonly_sqlite(path) else {
        return Vec::new();
    };
    if !sqlite_table_exists(&conn, "gen_metadata") {
        return Vec::new();
    }

    let session_created_ms = read_trajectory_created_ms(&conn).unwrap_or(fallback_ts);
    let step_timestamps = read_step_timestamps(&conn);
    let mut stmt = match conn.prepare("SELECT rowid, data FROM gen_metadata ORDER BY rowid ASC") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let mut rows_out = Vec::new();
    let mut last_known_model: Option<String> = None;

    let iter = stmt.query_map([], |row| {
        let rowid: i64 = row.get(0)?;
        let val: rusqlite::types::ValueRef<'_> = row.get_ref(1)?;
        let bytes = match val {
            rusqlite::types::ValueRef::Blob(b) => b.to_vec(),
            rusqlite::types::ValueRef::Text(t) => t.to_vec(),
            _ => Vec::new(),
        };
        Ok((rowid, bytes))
    });

    let Ok(mapped) = iter else {
        return Vec::new();
    };

    for item in mapped.flatten() {
        let (rowid, blob) = item;
        if blob.is_empty() {
            continue;
        }
        if let Some(mut rec) = decode_gen_metadata_blob(
            &blob,
            &session_id,
            rowid,
            &step_timestamps,
            session_created_ms,
            fallback_ts,
        ) {
            if rec.model == "unknown" {
                if let Some(prev) = &last_known_model {
                    rec.model.clone_from(prev);
                }
            } else {
                last_known_model = Some(rec.model.clone());
            }
            rows_out.push(rec);
        }
    }

    rows_out
}

fn read_trajectory_created_ms(conn: &rusqlite::Connection) -> Option<i64> {
    for table in ["trajectory_metadata_blob", "metadata"] {
        if !sqlite_table_exists(conn, table) {
            continue;
        }
        let sql = format!("SELECT data FROM {table} LIMIT 1");
        if let Ok(blob) = conn.query_row(&sql, [], |r| r.get::<_, Vec<u8>>(0)) {
            if let Some(ts) = extract_proto_timestamp_field(&blob, 2) {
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
    session_created_ms: i64,
    file_mtime: i64,
) -> Option<UsageRecord> {
    if blob.first().copied() == Some(b'{') {
        return parse_gen_json_slice(blob, session_id, rowid, file_mtime);
    }

    let chat_model = find_length_delimited_field(blob, 1)?;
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

    let usage_bytes = usage_msg?;
    let mut input = 0u64;
    let mut total_output = 0u64;
    let mut cache_write = 0u64;
    let mut cache_read = 0u64;
    let mut thinking = 0u64;
    let mut response_id: Option<String> = None;
    let mut response_id_bytes: Option<&[u8]> = None;

    for_each_proto_field(usage_bytes, |field_no, wire_type, payload| {
        match (field_no, wire_type) {
            (2, 0) => input = decode_varint_payload(payload),
            (3, 0) => total_output = decode_varint_payload(payload),
            (4, 0) => cache_write = decode_varint_payload(payload),
            (5, 0) => cache_read = decode_varint_payload(payload),
            (9, 0) => thinking = decode_varint_payload(payload),
            (11, 2) => {
                response_id_bytes = Some(payload).filter(|rid| !rid.is_empty());
                if let Ok(s) = std::str::from_utf8(payload) {
                    if !s.trim().is_empty() {
                        response_id = Some(s.trim().to_string());
                    }
                }
            }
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
        return None;
    }

    let model = response_model
        .or_else(|| display_label.map(|l| normalize_agy_label(&l)))
        .unwrap_or_else(|| "unknown".to_string());

    let timestamp_ms = step_timestamps
        .lookup(response_id_bytes, rowid)
        .or(gen_ts_ms.filter(|&t| t > MIN_PLAUSIBLE_GENERATION_MS))
        .unwrap_or(if session_created_ms > 0 {
            session_created_ms
        } else {
            file_mtime
        });

    let dedup_key = match response_id {
        Some(rid) => format!("agy:resp:{rid}"),
        None => format!(
            "agy:row:{session_id}:{rowid}:{}:{}",
            tokens.context_input_total(),
            tokens.billed_output_total()
        ),
    };

    Some(UsageRecord {
        agent: AgentId::Agy,
        session_id: session_id.to_string(),
        dedup_key,
        codex_mirror_turn: None,
        model,
        timestamp_ms,
        tokens,
        reported_cost_micros: None,
    })
}

fn normalize_agy_label(label: &str) -> String {
    let base = label.split('(').next().unwrap_or(label).trim();
    base.to_ascii_lowercase().replace(' ', "-")
}

fn parse_json_export(path: &Path, session_id: &str, fallback_ts: i64) -> Vec<UsageRecord> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(arr) = v
        .get("steps")
        .or_else(|| v.get("messages"))
        .and_then(serde_json::Value::as_array)
    {
        for (idx, item) in arr.iter().enumerate() {
            if let Some(rec) = parse_gen_json_value(item, session_id, idx as i64, fallback_ts) {
                out.push(rec);
            }
        }
    } else if let Some(rec) = parse_gen_json_value(&v, session_id, 0, fallback_ts) {
        out.push(rec);
    }
    out
}

fn parse_gen_json_slice(
    blob: &[u8],
    session_id: &str,
    rowid: i64,
    fallback_ts: i64,
) -> Option<UsageRecord> {
    let v = serde_json::from_slice::<serde_json::Value>(blob).ok()?;
    parse_gen_json_value(&v, session_id, rowid, fallback_ts)
}

fn parse_gen_json_value(
    v: &serde_json::Value,
    session_id: &str,
    rowid: i64,
    fallback_ts: i64,
) -> Option<UsageRecord> {
    let usage = v.get("usage").or_else(|| v.get("modelUsage"))?;
    let input = crate::util::json_u64(usage, "inputTokens")
        .max(crate::util::json_u64(usage, "input_tokens"));
    let total_out = crate::util::json_u64(usage, "outputTokens")
        .max(crate::util::json_u64(usage, "output_tokens"));
    let cache_write = crate::util::json_u64(usage, "cacheWriteTokens")
        .max(crate::util::json_u64(usage, "cache_write_tokens"));
    let cache_read = crate::util::json_u64(usage, "cacheReadTokens")
        .max(crate::util::json_u64(usage, "cache_read_tokens"));
    let thinking = crate::util::json_u64(usage, "thinkingOutputTokens")
        .max(crate::util::json_u64(usage, "reasoning_tokens"))
        .min(total_out);
    let tokens = TokenCounts {
        input,
        cache_write,
        cache_read,
        output: total_out.saturating_sub(thinking),
        reasoning: thinking,
    };
    if tokens.total() == 0 {
        return None;
    }
    let model = v
        .get("responseModel")
        .or_else(|| v.get("model"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("gemini-3-pro")
        .to_string();
    let ts = v
        .get("timestamp")
        .and_then(crate::util::parse_timestamp_ms)
        .unwrap_or(fallback_ts);
    let rid = usage
        .get("responseId")
        .or_else(|| v.get("responseId"))
        .and_then(serde_json::Value::as_str);
    let dedup_key = match rid {
        Some(r) if !r.is_empty() => format!("agy:resp:{r}"),
        _ => format!("agy:json:{session_id}:{rowid}"),
    };
    Some(UsageRecord {
        agent: AgentId::Agy,
        session_id: session_id.to_string(),
        dedup_key,
        codex_mirror_turn: None,
        model,
        timestamp_ms: ts,
        tokens,
        reported_cost_micros: None,
    })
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
    let ms = i64::try_from(secs)
        .ok()?
        .saturating_mul(1_000)
        .saturating_add(i64::try_from(nanos / 1_000_000).unwrap_or(0));
    Some(ms)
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
