use crate::model::{AgentId, ScanConfig, TokenCounts, UsageRecord};
use crate::util::{file_mtime_ms, for_each_complete_jsonl_line, json_u64, parse_timestamp_ms};
use serde_json::Value;
use std::fs::Metadata;
use std::path::Path;

#[derive(Default, Clone, Copy)]
struct CumulativeTotals {
    input: u64,
    cached_input: u64,
    output: u64,
    reasoning: u64,
}

impl CumulativeTotals {
    fn total(self) -> u64 {
        self.input
            .saturating_add(self.cached_input)
            .saturating_add(self.output)
    }
}

pub fn parse_file(path: &Path, metadata: &Metadata, config: &ScanConfig) -> Vec<UsageRecord> {
    let fallback_ts = file_mtime_ms(metadata);
    let mut session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("codex-session")
        .to_string();
    let mut current_model = "gpt-5-codex".to_string();
    let mut current_turn_id: Option<String> = None;
    let mut prev_totals: Option<CumulativeTotals> = None;
    let mut baseline_resets = 0u32;
    let mut session_meta_seen = false;
    let mut out = Vec::new();

    let _ = for_each_complete_jsonl_line(
        path,
        config.max_line_bytes,
        config.max_zstd_decoded_bytes,
        |line_idx, line| {
            if !line.contains("\"token_count\"")
                && !line.contains("\"session_meta\"")
                && !line.contains("\"turn_context\"")
                && !line.contains("\"task_started\"")
            {
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                return;
            };
            let entry_type = v.get("type").and_then(Value::as_str).unwrap_or("");
            let ts_ms = v
                .get("timestamp")
                .and_then(parse_timestamp_ms)
                .unwrap_or(fallback_ts);
            let payload = v.get("payload").unwrap_or(&Value::Null);

            match entry_type {
                "session_meta" => {
                    if session_meta_seen {
                        return;
                    }
                    session_meta_seen = true;
                    if let Some(id) = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        session_id = id.to_string();
                    }
                    if let Some(m) = extract_model(payload) {
                        current_model = m;
                    }
                }
                "turn_context" => {
                    if let Some(m) = extract_model(payload) {
                        current_model = m;
                    }
                    if let Some(tid) = payload
                        .get("turn_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        current_turn_id = Some(tid.to_string());
                    }
                }
                "event_msg" => {
                    if let Some(m) = extract_model(payload) {
                        current_model = m;
                    }
                    let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
                    if ptype == "task_started" {
                        if let Some(tid) = payload
                            .get("turn_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            current_turn_id = Some(tid.to_string());
                        }
                        return;
                    }
                    if ptype != "token_count" {
                        return;
                    }
                    let Some(info) = payload.get("info") else {
                        return;
                    };
                    if info.is_null() {
                        return;
                    }
                    if let Some(m) = extract_model(info) {
                        current_model = m;
                    }

                    let total_obj = info.get("total_token_usage");
                    let last_obj = info.get("last_token_usage");

                    let new_cum = total_obj.and_then(parse_codex_usage_raw);
                    let delta = match (prev_totals, new_cum) {
                        (Some(prev), Some(curr)) if curr.total() == prev.total() => return,
                        (Some(prev), Some(curr)) if curr.total() < prev.total() => {
                            baseline_resets = baseline_resets.saturating_add(1);
                            curr
                        }
                        (Some(prev), Some(curr)) => CumulativeTotals {
                            input: curr.input.saturating_sub(prev.input),
                            cached_input: curr.cached_input.saturating_sub(prev.cached_input),
                            output: curr.output.saturating_sub(prev.output),
                            reasoning: curr.reasoning.saturating_sub(prev.reasoning),
                        },
                        (_, curr) => match last_obj.and_then(parse_codex_usage_raw).or(curr) {
                            Some(first) => first,
                            None => return,
                        },
                    };

                    if let Some(curr) = new_cum {
                        prev_totals = Some(curr);
                    }

                    let uncached_input = delta.input.saturating_sub(delta.cached_input);
                    let reasoning = delta.reasoning.min(delta.output);
                    let plain_output = delta.output.saturating_sub(reasoning);
                    let tokens = TokenCounts {
                        input: uncached_input,
                        cache_write: 0,
                        cache_read: delta.cached_input,
                        output: plain_output,
                        reasoning,
                    };
                    if tokens.total() == 0 {
                        return;
                    }

                    let watermark = new_cum.map_or(line_idx as u64, CumulativeTotals::total);
                    let baseline = if baseline_resets == 0 {
                        String::new()
                    } else {
                        format!("reset{baseline_resets}:")
                    };
                    let dedup_key = format!(
                        "codex:{session_id}:{baseline}{watermark}:{}:{}",
                        tokens.context_input_total(),
                        tokens.billed_output_total()
                    );
                    let mirror_pair = current_turn_id
                        .as_ref()
                        .map(|tid| (session_id.clone(), tid.clone()));

                    out.push(UsageRecord {
                        agent: AgentId::Codex,
                        session_id: session_id.clone(),
                        dedup_key,
                        codex_mirror_turn: mirror_pair,
                        model: current_model.clone(),
                        timestamp_ms: ts_ms,
                        tokens,
                        reported_cost_micros: None,
                    });
                }
                _ => {}
            }
        },
    );

    out
}

fn extract_model(v: &Value) -> Option<String> {
    v.get("model")
        .and_then(Value::as_str)
        .or_else(|| v.get("model_name").and_then(Value::as_str))
        .or_else(|| {
            v.get("model_info")
                .and_then(|mi| mi.get("slug").or_else(|| mi.get("model")))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn parse_codex_usage_raw(u: &Value) -> Option<CumulativeTotals> {
    if !u.is_object() {
        return None;
    }
    let input = json_u64(u, "input_tokens");
    let cached_input =
        json_u64(u, "cached_input_tokens").max(json_u64(u, "cache_read_input_tokens"));
    let output = json_u64(u, "output_tokens");
    let reasoning = json_u64(u, "reasoning_output_tokens");
    if input == 0 && cached_input == 0 && output == 0 && reasoning == 0 {
        return None;
    }
    Some(CumulativeTotals {
        input: input.max(cached_input),
        cached_input,
        output,
        reasoning,
    })
}
