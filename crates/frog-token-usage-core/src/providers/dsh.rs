use super::{decode_json, no_file, read_jsonl, AgentId, AgentSpec, Env, ParsedFile, TimeAnchor};
use crate::model::{ScanConfig, SkipCounts, SkipReason, TokenCounts, UsageRecord};
use crate::util::{json_u64, parse_timestamp_ms};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) const SPEC: AgentSpec = AgentSpec {
    id: AgentId::Dsh,
    slug: "dsh",
    aliases: &["deepseek-harness"],
    title: "DeepSeek Harness",
    env: &["DSH_HOME"],
    default_roots,
    extra_roots: None,
    files: "`session.jsonl`, `session.jsonl.zst`, `*.jsonl.zstd`",
    is_candidate: is_dsh_session_file,
    holds_whole_history: no_file,
    parse: parse_file,
};

fn default_roots(env: &Env) -> Vec<PathBuf> {
    env.dir_or_home("DSH_HOME", ".dsh")
        .map(|home| vec![home.join("sessions")])
        .unwrap_or_default()
}

fn is_dsh_session_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "session.jsonl"
        || name == "session.jsonl.zstd"
        || name == "session.jsonl.zst"
        || name.ends_with(".jsonl.zstd")
}

fn event_timestamp(v: &Value, data: &Value) -> Option<i64> {
    v.get("timestamp")
        .or_else(|| v.get("createdAt"))
        .or_else(|| data.get("timestamp"))
        .or_else(|| data.get("createdAt"))
        .and_then(parse_timestamp_ms)
}

fn parse_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    let mut session_id = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("dsh-session")
        .to_string();
    let mut current_model = "unknown".to_string();
    let mut anchor = TimeAnchor::default();
    let mut untimestamped = 0u64;
    let mut undecodable = SkipCounts::default();
    let mut out = Vec::new();

    let mut skipped = read_jsonl(path, config, |line_idx, line| {
        if !line.contains("\"usage\"")
            && !line.contains("\"session\"")
            && !line.contains("\"request/header\"")
        {
            return;
        }
        let Some(v) = decode_json(line, &mut undecodable) else {
            return;
        };
        let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        let data = v.get("data").unwrap_or(&v);
        let stamped = anchor.stamp(event_timestamp(&v, data));

        match ev_type {
            "session" => {
                if let Some(id) = data
                    .get("id")
                    .or_else(|| v.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    session_id = id.to_string();
                }
            }
            "request/header" => {
                if let Some(m) = extract_dsh_model(data) {
                    current_model = m;
                }
            }
            "assistant/message" | "assistant/attempt" | "compaction/summary" => {
                if let Some(m) = extract_dsh_model(data) {
                    current_model = m;
                }
                let Some(usage) = data
                    .get("usage")
                    .or_else(|| data.get("message").and_then(|m| m.get("usage")))
                else {
                    return;
                };

                let input = json_u64(usage, "inputTokens").max(json_u64(usage, "input_tokens"));
                let cache_read =
                    json_u64(usage, "cacheReadTokens").max(json_u64(usage, "cache_read_tokens"));
                let cache_write =
                    json_u64(usage, "cacheWriteTokens").max(json_u64(usage, "cache_write_tokens"));
                let total_out =
                    json_u64(usage, "outputTokens").max(json_u64(usage, "output_tokens"));
                let reasoning = json_u64(usage, "reasoningTokens")
                    .max(json_u64(usage, "thinkingTokens"))
                    .min(total_out);

                let tokens = TokenCounts {
                    input,
                    cache_write,
                    cache_read,
                    output: total_out.saturating_sub(reasoning),
                    reasoning,
                };
                if tokens.total() == 0 {
                    return;
                }
                let Some(ts_ms) = stamped else {
                    untimestamped = untimestamped.saturating_add(1);
                    return;
                };

                let msg_id = data
                    .get("id")
                    .or_else(|| data.get("message").and_then(|m| m.get("id")))
                    .or_else(|| v.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let turn = data.get("turn").and_then(Value::as_u64);
                let step = data.get("step").and_then(Value::as_u64);

                let dedup_key = if !msg_id.is_empty() {
                    format!("dsh:{session_id}:{ev_type}:{msg_id}")
                } else if let (Some(t), Some(s)) = (turn, step) {
                    format!("dsh:{session_id}:{ev_type}:{t}:{s}")
                } else {
                    format!("dsh:{session_id}:{ev_type}:{ts_ms}:{line_idx}")
                };

                out.push(UsageRecord {
                    agent: AgentId::Dsh,
                    session_id: session_id.clone(),
                    dedup_key,
                    codex_mirror_turn: None,
                    model: current_model.clone(),
                    timestamp_ms: ts_ms,
                    tokens,
                    cache_write_1h: 0,
                    reported_cost_micros: None,
                    restamped_copies: None,
                });
            }
            _ => {}
        }
    });
    skipped.add(SkipReason::UntimestampedEvent, untimestamped);
    skipped.merge(&undecodable);

    ParsedFile {
        records: out,
        skipped,
    }
}

fn extract_dsh_model(data: &Value) -> Option<String> {
    let source = data
        .get("message")
        .and_then(|m| m.get("source"))
        .or_else(|| data.get("source"));
    if let Some(src) = source {
        if let Some(resp_model) = src
            .get("replayState")
            .and_then(|rs| rs.get("response"))
            .and_then(|r| r.get("responseModel"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(resp_model.to_string());
        }
        if let Some(m) = src
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(m.to_string());
        }
    }
    data.get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}
