use super::{
    decode_json, is_jsonl, no_file, push_unique, read_jsonl, sibling_profile_roots, AgentId,
    AgentSpec, Env, ParsedFile, TimeAnchor,
};
use crate::model::{ScanConfig, SkipCounts, SkipReason, TokenCounts, UsageRecord};
use crate::util::{json_u64, parse_timestamp_ms};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(super) const SPEC: AgentSpec = AgentSpec {
    id: AgentId::Claude,
    slug: "claude",
    aliases: &["claude-code", "claudecode"],
    title: "Claude Code",
    env: &["CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME"],
    default_roots,
    extra_roots: None,
    files: "`*.jsonl`",
    is_candidate: is_jsonl,
    holds_whole_history: no_file,
    parse: parse_file,
};

fn default_roots(env: &Env) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let home = env.home();
    if let Some(home) = &home {
        push_unique(&mut roots, home.join(".claude/projects"));
    }
    if let Some(xdg) = env.xdg_config() {
        push_unique(&mut roots, xdg.join("claude/projects"));
    }
    if let Some(dir) = env.dir("CLAUDE_CONFIG_DIR") {
        push_unique(&mut roots, dir.join("projects"));
    }
    if let Some(home) = &home {
        for root in sibling_profile_roots(home, ".claude", &["projects"]) {
            push_unique(&mut roots, root);
        }
    }
    roots
}

fn parse_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    let fallback_session = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("claude-session")
        .to_string();

    let mut by_turn: BTreeMap<String, (usize, UsageRecord)> = BTreeMap::new();
    let mut seq = 0usize;
    let mut anchor = TimeAnchor::default();
    let mut untimestamped = 0u64;
    let mut undecodable = SkipCounts::default();

    let mut skipped = read_jsonl(path, config, |line_idx, line| {
        if !line.contains("\"usage\"") {
            return;
        }
        let Some(v) = decode_json(line, &mut undecodable) else {
            return;
        };
        let Some(msg) = v.get("message") else {
            return;
        };
        let Some(usage) = msg.get("usage") else {
            return;
        };
        let own_ts = v
            .get("timestamp")
            .and_then(parse_timestamp_ms)
            .or_else(|| msg.get("timestamp").and_then(parse_timestamp_ms));
        let stamped = anchor.stamp(own_ts);

        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .or_else(|| v.get("model").and_then(Value::as_str))
            .unwrap_or("unknown");
        if model == "<synthetic>" {
            return;
        }

        let input = json_u64(usage, "input_tokens");
        let by_ttl = usage.get("cache_creation");
        let write_5m = by_ttl.map_or(0, |ttl| json_u64(ttl, "ephemeral_5m_input_tokens"));
        let write_1h = by_ttl.map_or(0, |ttl| json_u64(ttl, "ephemeral_1h_input_tokens"));
        let cache_write = json_u64(usage, "cache_creation_input_tokens")
            .max(json_u64(usage, "cache_write_input_tokens"))
            .max(write_5m.saturating_add(write_1h));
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
        let Some(ts_ms) = stamped else {
            untimestamped = untimestamped.saturating_add(1);
            return;
        };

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
            cache_write_1h: write_1h.min(cache_write),
            reported_cost_micros: v
                .get("costUSD")
                .and_then(Value::as_f64)
                .and_then(crate::util::cost_usd_to_micros),
            restamped_copies: None,
        };

        match by_turn.get_mut(&turn_key) {
            Some((_, existing)) => {
                if record.tokens.total() >= existing.tokens.total() {
                    *existing = record;
                }
            }
            None => {
                by_turn.insert(turn_key, (seq, record));
                seq = seq.saturating_add(1);
            }
        }
    });
    skipped.add(SkipReason::UntimestampedEvent, untimestamped);
    skipped.merge(&undecodable);

    let mut ordered: Vec<(usize, UsageRecord)> = by_turn.into_values().collect();
    ordered.sort_by_key(|(idx, _)| *idx);
    ParsedFile {
        records: ordered.into_iter().map(|(_, rec)| rec).collect(),
        skipped,
    }
}
