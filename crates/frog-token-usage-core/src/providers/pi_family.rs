use super::{
    decode_json, is_jsonl, no_file, push_unique, read_jsonl, sibling_profile_roots, AgentId,
    AgentSpec, Env, ParsedFile, TimeAnchor,
};
use crate::model::{ScanConfig, SkipCounts, SkipReason, TokenCounts, UsageRecord};
use crate::util::{json_u64, parse_timestamp_ms};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) const PI: AgentSpec = AgentSpec {
    id: AgentId::Pi,
    slug: "pi",
    aliases: &[],
    title: "Pi",
    env: &[SHARED_OVERRIDE],
    default_roots: pi_roots,
    extra_roots: Some(pi_sibling_profiles),
    files: "`*.jsonl`",
    is_candidate: is_jsonl,
    holds_whole_history: no_file,
    parse: parse_pi,
};

pub(super) const OMP: AgentSpec = AgentSpec {
    id: AgentId::Omp,
    slug: "omp",
    aliases: &["oh-my-pi"],
    title: "omp",
    env: &[SHARED_OVERRIDE],
    default_roots: omp_roots,
    extra_roots: Some(omp_sibling_profiles),
    files: "`*.jsonl`",
    is_candidate: is_jsonl,
    holds_whole_history: no_file,
    parse: parse_omp,
};

const SHARED_OVERRIDE: &str = "PI_CODING_AGENT_DIR";

fn pi_roots(env: &Env) -> Vec<PathBuf> {
    roots(env, ".pi/agent/sessions", false)
}

fn omp_roots(env: &Env) -> Vec<PathBuf> {
    roots(env, ".omp/agent/sessions", true)
}

fn pi_sibling_profiles(config: &ScanConfig) -> Vec<PathBuf> {
    sibling_profile_roots(config, AgentId::Pi, ".pi", &["agent/sessions"])
}

fn omp_sibling_profiles(config: &ScanConfig) -> Vec<PathBuf> {
    sibling_profile_roots(config, AgentId::Omp, ".omp", &["agent/sessions"])
}

fn roots(env: &Env, below_home: &str, is_omp: bool) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = env
        .home()
        .map(|home| home.join(below_home))
        .into_iter()
        .collect();
    if let Some(dir) = env.dir(SHARED_OVERRIDE) {
        let sessions = dir.join("sessions");
        let names_omp = dir.to_string_lossy().contains(".omp");
        if names_omp == is_omp {
            push_unique(&mut roots, sessions);
        }
    }
    roots
}

fn parse_pi(path: &Path, config: &ScanConfig) -> ParsedFile {
    parse_file(AgentId::Pi, path, config)
}

fn parse_omp(path: &Path, config: &ScanConfig) -> ParsedFile {
    parse_file(AgentId::Omp, path, config)
}

const USAGE_ENTRY_TYPES: [&str; 4] = ["message", "operation", "compaction", "model_usage"];

fn parse_file(agent: AgentId, path: &Path, config: &ScanConfig) -> ParsedFile {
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
        if !USAGE_ENTRY_TYPES.contains(&entry_type) {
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
            restamped_copies: None,
        });
    });
    skipped.add(SkipReason::UntimestampedEvent, untimestamped);
    skipped.merge(&undecodable);

    ParsedFile {
        records: out,
        skipped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn roots(spec: &AgentSpec, shared_override: Option<&str>) -> Vec<String> {
        let lookup = |name: &str| match name {
            "HOME" => Some(OsString::from("/h")),
            SHARED_OVERRIDE => shared_override.map(OsString::from),
            _ => None,
        };
        (spec.default_roots)(&Env::new(&lookup, spec.env))
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn shared_override_goes_to_omp_when_its_path_names_omp_and_to_pi_otherwise() {
        assert_eq!(roots(&PI, None), ["/h/.pi/agent/sessions"]);
        assert_eq!(roots(&OMP, None), ["/h/.omp/agent/sessions"]);

        assert_eq!(
            roots(&PI, Some("/p/agent")),
            ["/h/.pi/agent/sessions", "/p/agent/sessions"]
        );
        assert_eq!(roots(&OMP, Some("/p/agent")), ["/h/.omp/agent/sessions"]);

        assert_eq!(roots(&PI, Some("/w/.omp/agent")), ["/h/.pi/agent/sessions"]);
        assert_eq!(
            roots(&OMP, Some("/w/.omp/agent")),
            ["/h/.omp/agent/sessions", "/w/.omp/agent/sessions"]
        );
        assert_eq!(
            roots(&OMP, Some("/h/.omp/agent")),
            ["/h/.omp/agent/sessions"],
            "a directory that is already a root is not added twice"
        );
    }
}
