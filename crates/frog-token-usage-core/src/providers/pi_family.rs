use super::{decode_json, read_jsonl, ParsedFile, TimeAnchor};
use crate::model::{AgentId, ScanConfig, SkipCounts, SkipReason, TokenCounts, UsageRecord};
use crate::util::{json_u64, parse_timestamp_ms};
use serde_json::Value;
use std::path::Path;

pub fn parse_file(agent: AgentId, path: &Path, config: &ScanConfig) -> ParsedFile {
    let mut session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("pi-session")
        .to_string();
    let mut anchor = TimeAnchor::default();
    let mut untimestamped = 0u64;
    let mut undecodable = SkipCounts::default();
    let mut out = Vec::new();

    let mut skipped = read_jsonl(path, config, |line_idx, line| {
        if !line.contains("\"usage\"") && !line.contains("\"session\"") {
            return;
        }
        let Some(v) = decode_json(line, &mut undecodable) else {
            return;
        };
        let entry_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        if entry_type == "session" {
            if let Some(id) = v
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                session_id = id.to_string();
            }
            anchor.observe(v.get("timestamp").and_then(parse_timestamp_ms));
            return;
        }
        if entry_type != "message" && entry_type != "operation" && entry_type != "compaction" {
            return;
        }

        let msg = v.get("message").unwrap_or(&v);
        let own_ts = msg
            .get("timestamp")
            .and_then(parse_timestamp_ms)
            .or_else(|| v.get("timestamp").and_then(parse_timestamp_ms));
        let stamped = anchor.stamp(own_ts);
        if entry_type == "message" {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role != "assistant" {
                return;
            }
        }

        let Some(usage) = msg.get("usage").or_else(|| v.get("usage")) else {
            return;
        };

        let input = json_u64(usage, "input").max(json_u64(usage, "inputTokens"));
        let cache_read = json_u64(usage, "cacheRead").max(json_u64(usage, "cache_read"));
        let cache_write = json_u64(usage, "cacheWrite").max(json_u64(usage, "cache_write"));
        let raw_out = json_u64(usage, "output").max(json_u64(usage, "outputTokens"));
        let reasoning = json_u64(usage, "reasoning")
            .max(json_u64(usage, "reasoningTokens"))
            .max(json_u64(usage, "thinking"));
        let output_includes_reasoning = usage
            .get("totalTokens")
            .and_then(Value::as_u64)
            .is_some_and(|tot| {
                tot > 0
                    && input
                        .saturating_add(cache_read)
                        .saturating_add(cache_write)
                        .saturating_add(raw_out)
                        == tot
            });
        let (output, norm_reasoning) = if output_includes_reasoning && reasoning <= raw_out {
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
            return;
        }
        let Some(ts_ms) = stamped else {
            untimestamped = untimestamped.saturating_add(1);
            return;
        };

        let model = msg
            .get("model")
            .or_else(|| v.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();

        let cost_micros = usage
            .get("cost")
            .and_then(|c| {
                c.as_f64()
                    .or_else(|| c.get("total").and_then(Value::as_f64))
            })
            .and_then(crate::util::cost_usd_to_micros);

        let msg_id = v
            .get("id")
            .or_else(|| msg.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let usage_key = format!(
            "{}:{}:{}:{}:{}",
            tokens.input, tokens.cache_write, tokens.cache_read, tokens.output, tokens.reasoning
        );
        let dedup_key = match (msg_id.is_empty(), own_ts) {
            (false, Some(own_ts)) => {
                format!("pi-family:entry:{entry_type}:{own_ts}:{usage_key}:{msg_id}")
            }
            (false, None) => {
                format!("pi-family:session-entry:{entry_type}:{usage_key}:{session_id}:{msg_id}")
            }
            (true, _) => format!("pi-family:line:{ts_ms}:{line_idx}:{usage_key}:{session_id}"),
        };

        out.push(UsageRecord {
            agent,
            session_id: session_id.clone(),
            dedup_key,
            codex_mirror_turn: None,
            model,
            timestamp_ms: ts_ms,
            tokens,
            cache_write_1h: 0,
            reported_cost_micros: cost_micros,
        });
    });
    skipped.add(SkipReason::UntimestampedEvent, untimestamped);
    skipped.merge(&undecodable);

    ParsedFile {
        records: out,
        skipped,
    }
}
