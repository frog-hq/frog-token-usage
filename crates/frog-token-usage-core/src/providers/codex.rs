use super::{decode_json, read_jsonl, AgentId, AgentSpec, Env, ParsedFile, TimeAnchor};
use crate::model::{
    ScanConfig, SkipCounts, SkipReason, TokenCounts, UsageRecord, MAX_PLAUSIBLE_TOKENS,
};
use crate::util::{json_u64, parse_timestamp_ms};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) const SPEC: AgentSpec = AgentSpec {
    id: AgentId::Codex,
    slug: "codex",
    aliases: &[],
    title: "Codex",
    env: &["CODEX_HOME"],
    default_roots,
    extra_roots: Some(sessions_kept_by_openclaw),
    files: "`*.jsonl`, `*.jsonl.zst`, `*.jsonl.zstd`",
    is_candidate: is_jsonl_or_zst,
    parse: parse_file,
};

fn default_roots(env: &Env) -> Vec<PathBuf> {
    env.dir_or_home("CODEX_HOME", ".codex")
        .map(|home| vec![home.join("sessions"), home.join("archived_sessions")])
        .unwrap_or_default()
}

fn sessions_kept_by_openclaw(config: &ScanConfig) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for openclaw_root in config.roots(AgentId::OpenClaw) {
        if let Ok(entries) = std::fs::read_dir(openclaw_root) {
            for entry in entries.flatten() {
                let codex_home = entry.path().join("agent/codex-home/sessions");
                if codex_home.is_dir() {
                    roots.push(codex_home);
                }
            }
        }
    }
    roots
}

fn is_jsonl_or_zst(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".jsonl") || lower.ends_with(".jsonl.zst") || lower.ends_with(".jsonl.zstd")
}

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

    fn is_plausible(self) -> bool {
        self.input <= MAX_PLAUSIBLE_TOKENS
            && self.cached_input <= MAX_PLAUSIBLE_TOKENS
            && self.output <= MAX_PLAUSIBLE_TOKENS
            && self.reasoning <= MAX_PLAUSIBLE_TOKENS
    }
}

pub fn parse_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    let mut session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("codex-session")
        .to_string();
    let mut current_model = "unknown".to_string();
    let mut current_turn_id: Option<String> = None;
    let mut prev_totals: Option<CumulativeTotals> = None;
    let mut baseline_resets = 0u32;
    let mut session_meta_seen = false;
    let mut anchor = TimeAnchor::default();
    let mut untimestamped_lost = 0u64;
    let mut untimestamped_pending = 0u64;
    let mut implausible = 0u64;
    let mut undecodable = SkipCounts::default();
    let mut out = Vec::new();

    let mut skipped = read_jsonl(path, config, |line_idx, line| {
        if !line.contains("\"token_count\"")
            && !line.contains("\"session_meta\"")
            && !line.contains("\"turn_context\"")
            && !line.contains("\"task_started\"")
        {
            return;
        }
        let Some(v) = decode_json(line, &mut undecodable) else {
            return;
        };
        let entry_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        let stamped = anchor.stamp(v.get("timestamp").and_then(parse_timestamp_ms));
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

                let new_cum = info
                    .get("total_token_usage")
                    .and_then(parse_codex_usage_raw);
                let last = info.get("last_token_usage").and_then(parse_codex_usage_raw);
                if [new_cum, last]
                    .iter()
                    .flatten()
                    .any(|usage| !usage.is_plausible())
                {
                    implausible = implausible.saturating_add(1);
                    return;
                }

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
                    (_, curr) => match last.or(curr) {
                        Some(first) => first,
                        None => return,
                    },
                };

                let Some(ts_ms) = stamped else {
                    if new_cum.is_some() && prev_totals.is_some() {
                        untimestamped_pending = untimestamped_pending.saturating_add(1);
                    } else {
                        untimestamped_lost = untimestamped_lost.saturating_add(1);
                        prev_totals = new_cum.or(prev_totals);
                    }
                    return;
                };
                if let Some(curr) = new_cum {
                    prev_totals = Some(curr);
                    untimestamped_pending = 0;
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
                    cache_write_1h: 0,
                    reported_cost_micros: None,
                });
            }
            _ => {}
        }
    });
    skipped.add(
        SkipReason::UntimestampedEvent,
        untimestamped_lost.saturating_add(untimestamped_pending),
    );
    skipped.add(SkipReason::ImplausibleTokenCount, implausible);
    skipped.merge(&undecodable);

    ParsedFile {
        records: out,
        skipped,
    }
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
