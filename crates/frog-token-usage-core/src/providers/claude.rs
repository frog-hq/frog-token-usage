use crate::model::{AgentId, ScanConfig, TokenCounts, UsageRecord};
use crate::util::{for_each_complete_jsonl_line, json_u64, parse_timestamp_ms};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

pub fn parse_file(path: &Path, config: &ScanConfig) -> Vec<UsageRecord> {
    let fallback_session = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("claude-session")
        .to_string();

    let mut by_turn: BTreeMap<String, (usize, UsageRecord)> = BTreeMap::new();
    let mut seq = 0usize;

    let _ = for_each_complete_jsonl_line(
        path,
        config.max_line_bytes,
        config.max_zstd_decoded_bytes,
        |line_idx, line| {
            if !line.contains("\"usage\"") {
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                return;
            };
            let Some(msg) = v.get("message") else {
                return;
            };
            let Some(usage) = msg.get("usage") else {
                return;
            };
            let Some(ts_ms) = v
                .get("timestamp")
                .and_then(parse_timestamp_ms)
                .or_else(|| msg.get("timestamp").and_then(parse_timestamp_ms))
            else {
                return;
            };

            let model = msg
                .get("model")
                .and_then(Value::as_str)
                .or_else(|| v.get("model").and_then(Value::as_str))
                .unwrap_or("unknown");
            if model == "<synthetic>" {
                return;
            }

            let input = json_u64(usage, "input_tokens");
            let cache_write = json_u64(usage, "cache_creation_input_tokens")
                .max(json_u64(usage, "cache_write_input_tokens"));
            let cache_read = json_u64(usage, "cache_read_input_tokens");
            let total_out = json_u64(usage, "output_tokens");
            let reasoning = json_u64(usage, "reasoning_output_tokens")
                .max(json_u64(usage, "thinking_tokens"))
                .min(total_out);
            let output = total_out.saturating_sub(reasoning);

            let tokens = TokenCounts {
                input,
                cache_write,
                cache_read,
                output,
                reasoning,
            };
            if tokens.total() == 0 {
                return;
            }

            let session_id = v
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&fallback_session)
                .to_string();

            let msg_id = msg.get("id").and_then(Value::as_str).unwrap_or("");
            let req_id = v.get("requestId").and_then(Value::as_str).unwrap_or("");
            let uuid = v.get("uuid").and_then(Value::as_str).unwrap_or("");

            let turn_key = if !msg_id.is_empty() || !req_id.is_empty() {
                format!("claude:{msg_id}:{req_id}")
            } else if !uuid.is_empty() {
                format!("claude:uuid:{uuid}")
            } else {
                format!("claude:line:{session_id}:{ts_ms}:{line_idx}")
            };

            let record = UsageRecord {
                agent: AgentId::Claude,
                session_id,
                dedup_key: turn_key.clone(),
                codex_mirror_turn: None,
                model: model.to_string(),
                timestamp_ms: ts_ms,
                tokens,
                reported_cost_micros: v
                    .get("costUSD")
                    .and_then(Value::as_f64)
                    .and_then(crate::util::cost_usd_to_micros),
            };

            match by_turn.get_mut(&turn_key) {
                Some((order, existing)) => {
                    let _ = order;
                    if record.tokens.total() >= existing.tokens.total() {
                        *existing = record;
                    }
                }
                None => {
                    by_turn.insert(turn_key, (seq, record));
                    seq = seq.saturating_add(1);
                }
            }
        },
    );

    let mut ordered: Vec<(usize, UsageRecord)> = by_turn.into_values().collect();
    ordered.sort_by_key(|(idx, _)| *idx);
    ordered.into_iter().map(|(_, rec)| rec).collect()
}
