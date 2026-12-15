use super::{
    decode_json, no_file, push_unique, read_jsonl, sibling_profile_roots, AgentId, AgentSpec, Env,
    ParsedFile, TimeAnchor,
};
use crate::model::{
    RestampedCopies, ScanConfig, SkipCounts, SkipReason, TokenCounts, UsageRecord,
    MAX_PLAUSIBLE_TOKENS,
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
    extra_roots: Some(extra_codex_roots),
    files: "`*.jsonl`, `*.jsonl.zst`, `*.jsonl.zstd`",
    is_candidate: is_jsonl_or_zst,
    holds_whole_history: no_file,
    parse: parse_file,
};

fn default_roots(env: &Env) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for home in [
        env.home().map(|home| home.join(".codex")),
        env.dir("CODEX_HOME"),
    ]
    .into_iter()
    .flatten()
    {
        push_unique(&mut roots, home.join("sessions"));
        push_unique(&mut roots, home.join("archived_sessions"));
    }
    roots
}

fn extra_codex_roots(config: &ScanConfig) -> Vec<PathBuf> {
    let mut roots = sibling_profile_roots(
        config,
        AgentId::Codex,
        ".codex",
        &["sessions", "archived_sessions"],
    );
    for root in sessions_kept_by_openclaw(config) {
        push_unique(&mut roots, root);
    }
    roots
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

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct RawUsage {
    input: u64,
    cached_input: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
}

impl RawUsage {
    fn watermark(self) -> u64 {
        self.input
            .saturating_add(self.cached_input)
            .saturating_add(self.output)
    }

    fn is_zero(self) -> bool {
        self == Self::default()
    }

    fn is_plausible(self) -> bool {
        self.input <= MAX_PLAUSIBLE_TOKENS
            && self.cached_input <= MAX_PLAUSIBLE_TOKENS
            && self.cache_write <= MAX_PLAUSIBLE_TOKENS
            && self.output <= MAX_PLAUSIBLE_TOKENS
            && self.reasoning <= MAX_PLAUSIBLE_TOKENS
    }

    fn key(self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.input, self.cached_input, self.cache_write, self.output, self.reasoning
        )
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            input: self.input.saturating_sub(earlier.input),
            cached_input: self.cached_input.saturating_sub(earlier.cached_input),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
            output: self.output.saturating_sub(earlier.output),
            reasoning: self.reasoning.saturating_sub(earlier.reasoning),
        }
    }
}

#[derive(Default)]
struct NamedModel {
    by_turn: Option<String>,
    by_settings: Option<String>,
    is_named_by_this_turn: bool,
}

impl NamedModel {
    fn turn_names(&mut self, model: String) {
        self.by_turn = Some(model);
        self.is_named_by_this_turn = true;
    }

    fn of_next_event(&self) -> &str {
        let by_turn = self.by_turn.as_deref();
        let named = if self.is_named_by_this_turn {
            by_turn
        } else {
            self.by_settings.as_deref().or(by_turn)
        };
        named.unwrap_or("unknown")
    }
}

const LINE_MARKERS: [&str; 6] = [
    "\"token_count\"",
    "\"session_meta\"",
    "\"turn_context\"",
    "\"task_started\"",
    "\"thread_settings_applied\"",
    "\"world_state\"",
];

fn parse_file(path: &Path, config: &ScanConfig) -> ParsedFile {
    let mut session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("codex-session")
        .to_string();
    let mut model = NamedModel::default();
    let mut current_turn_id: Option<String> = None;
    let mut prev_totals: Option<RawUsage> = None;
    let mut baseline_resets = 0u32;
    let mut session_meta_seen = false;
    let mut forked_from: Option<String> = None;
    let mut anchor = TimeAnchor::default();
    let mut untimestamped_lost = 0u64;
    let mut untimestamped_pending = 0u64;
    let mut implausible = 0u64;
    let mut undecodable = SkipCounts::default();
    let mut out = Vec::new();

    let mut skipped = read_jsonl(path, config, |line_idx, line| {
        if !LINE_MARKERS.iter().any(|marker| line.contains(marker)) {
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
                if forked_from.is_none() {
                    forked_from = payload
                        .get("forked_from_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                }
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
                model.by_turn = extract_model(payload);
            }
            "turn_context" => {
                if let Some(m) = extract_model(payload) {
                    model.turn_names(m);
                }
                if let Some(tid) = payload
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    current_turn_id = Some(tid.to_string());
                }
            }
            "world_state" => {
                let state = payload.get("state").unwrap_or(&Value::Null);
                let named =
                    extract_model(state).or_else(|| state.get("model").and_then(extract_model));
                if named.is_some() {
                    model.by_settings = named;
                }
            }
            "event_msg" => {
                if let Some(m) = extract_model(payload) {
                    model.turn_names(m);
                }
                let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
                if ptype == "thread_settings_applied" {
                    if let Some(m) = payload.get("thread_settings").and_then(extract_model) {
                        model.by_settings = Some(m);
                    }
                    return;
                }
                if ptype == "task_started" {
                    model.is_named_by_this_turn = false;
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
                    model.turn_names(m);
                }

                let new_cum = info
                    .get("total_token_usage")
                    .and_then(parse_usage)
                    .filter(|total| !total.is_zero());
                let last = info.get("last_token_usage").and_then(parse_usage);
                if [new_cum, last]
                    .iter()
                    .flatten()
                    .any(|usage| !usage.is_plausible())
                {
                    implausible = implausible.saturating_add(1);
                    return;
                }

                let (is_repeat, went_down) = match (prev_totals, new_cum) {
                    (Some(prev), Some(curr)) => (curr == prev, curr.watermark() < prev.watermark()),
                    _ => (false, false),
                };
                if is_repeat {
                    return;
                }
                let grew_since = prev_totals.filter(|_| last.is_none() && !went_down);
                let usage = match (last, grew_since, new_cum) {
                    (Some(last), _, _) => last,
                    (None, Some(prev), Some(curr)) => curr.since(prev),
                    (None, _, Some(curr)) => curr,
                    (None, _, None) => return,
                };

                if stamped.is_none() && grew_since.is_some() {
                    untimestamped_pending = untimestamped_pending.saturating_add(1);
                    return;
                }
                if went_down {
                    baseline_resets = baseline_resets.saturating_add(1);
                }
                if let Some(curr) = new_cum {
                    prev_totals = Some(curr);
                }

                let uncached_input = usage.input.saturating_sub(usage.cached_input);
                let cache_write = usage.cache_write.min(uncached_input);
                let reasoning = usage.reasoning.min(usage.output);
                let plain_output = usage.output.saturating_sub(reasoning);
                let tokens = TokenCounts {
                    input: uncached_input - cache_write,
                    cache_write,
                    cache_read: usage.cached_input,
                    output: plain_output,
                    reasoning,
                };
                if tokens.total() == 0 {
                    return;
                }
                let Some(ts_ms) = stamped else {
                    untimestamped_lost = untimestamped_lost.saturating_add(1);
                    return;
                };
                if grew_since.is_some() {
                    untimestamped_pending = 0;
                }

                let response = new_cum.zip(last);
                let dedup_key = match response {
                    Some((total, last)) => {
                        format!("codex:response:{}:{}", total.key(), last.key())
                    }
                    None => {
                        let watermark = new_cum.map_or(line_idx as u64, RawUsage::watermark);
                        let baseline = if baseline_resets == 0 {
                            String::new()
                        } else {
                            format!("reset{baseline_resets}:")
                        };
                        format!(
                            "codex:{session_id}:{baseline}{watermark}:{}:{}",
                            tokens.context_input_total(),
                            tokens.billed_output_total()
                        )
                    }
                };
                let restamped_copies = response.map(|(total, last)| RestampedCopies {
                    only_at_its_own_time: total == last && forked_from.is_none(),
                    forked_from: forked_from.clone(),
                });
                let mirror_pair = current_turn_id
                    .as_ref()
                    .map(|tid| (session_id.clone(), tid.clone()));

                out.push(UsageRecord {
                    agent: AgentId::Codex,
                    session_id: session_id.clone(),
                    dedup_key,
                    codex_mirror_turn: mirror_pair,
                    model: model.of_next_event().to_string(),
                    timestamp_ms: ts_ms,
                    tokens,
                    cache_write_1h: 0,
                    reported_cost_micros: None,
                    restamped_copies,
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

fn parse_usage(u: &Value) -> Option<RawUsage> {
    if !u.is_object() {
        return None;
    }
    let cached_input =
        json_u64(u, "cached_input_tokens").max(json_u64(u, "cache_read_input_tokens"));
    Some(RawUsage {
        input: json_u64(u, "input_tokens").max(cached_input),
        cached_input,
        cache_write: json_u64(u, "cache_write_input_tokens"),
        output: json_u64(u, "output_tokens"),
        reasoning: json_u64(u, "reasoning_output_tokens"),
    })
}
