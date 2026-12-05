use crate::decimal::usd_per_token_to_micros_per_million;
use crate::model_id::{is_free_or_local, is_model_id, normalize_model_id_with, spelling_key};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub const PROVIDER_TIERS: [&[&str]; 3] = [
    &[
        "anthropic",
        "deepseek",
        "gemini",
        "minimax",
        "moonshot",
        "openai",
        "xai",
        "zai",
    ],
    &["dashscope", "mistral"],
    &["openrouter"],
];
pub const MODES: [&str; 2] = ["chat", "responses"];

const INPUT: &str = "input_cost_per_token";
const OUTPUT: &str = "output_cost_per_token";
const CACHE_READ: &str = "cache_read_input_token_cost";
const CACHE_WRITE: &str = "cache_creation_input_token_cost";
const CACHE_WRITE_1H: &str = "cache_creation_input_token_cost_above_1hr";
const COST_FIELDS: [&str; 5] = [CACHE_WRITE, CACHE_WRITE_1H, CACHE_READ, INPUT, OUTPUT];
const PROVIDER: &str = "litellm_provider";
const MODE: &str = "mode";
const TIERED_PRICING: &str = "tiered_pricing";
const COST_SOURCE: &str = "cost_source";
const COST_SOURCE_LOWEST_TIER: &str = "tiered_pricing_from_zero";

type RawObject = BTreeMap<String, Box<RawValue>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReducedEntry {
    pub provider: String,
    pub mode: String,
    pub costs: BTreeMap<&'static str, String>,
    pub from_lowest_tier: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rate {
    pub input: u64,
    pub cache_write: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
    pub output: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub rows: Vec<(String, Rate)>,
    pub conflicts: Vec<String>,
}

fn provider_tier(provider: &str) -> Option<usize> {
    PROVIDER_TIERS
        .iter()
        .position(|tier| tier.contains(&provider))
}

fn string_field(object: &RawObject, field: &str) -> Option<String> {
    serde_json::from_str::<String>(object.get(field)?.get()).ok()
}

fn number_text(object: &RawObject, field: &str) -> Option<String> {
    let text = object.get(field)?.get();
    usd_per_token_to_micros_per_million(text)
        .ok()
        .map(|_| text.to_string())
}

fn micros(costs: &BTreeMap<&'static str, String>, field: &str) -> Result<u64, String> {
    costs
        .get(field)
        .map_or(Ok(0), |text| usd_per_token_to_micros_per_million(text))
}

fn flat_costs(object: &RawObject) -> BTreeMap<&'static str, String> {
    COST_FIELDS
        .into_iter()
        .filter_map(|field| number_text(object, field).map(|text| (field, text)))
        .collect()
}

fn lowest_tier_costs(object: &RawObject) -> Option<BTreeMap<&'static str, String>> {
    let tiers: Vec<RawObject> = serde_json::from_str(object.get(TIERED_PRICING)?.get()).ok()?;
    tiers.iter().find_map(|tier| {
        let range: Vec<Box<RawValue>> = serde_json::from_str(tier.get("range")?.get()).ok()?;
        let starts_at_zero = usd_per_token_to_micros_per_million(range.first()?.get()) == Ok(0);
        starts_at_zero.then(|| flat_costs(tier))
    })
}

fn has_a_price(costs: &BTreeMap<&'static str, String>) -> bool {
    micros(costs, INPUT).is_ok_and(|m| m > 0) || micros(costs, OUTPUT).is_ok_and(|m| m > 0)
}

pub struct Reduction {
    pub raw_entries: usize,
    pub entries: BTreeMap<String, ReducedEntry>,
}

pub fn reduce(raw_json: &str) -> Result<Reduction, String> {
    let raw: BTreeMap<String, Box<RawValue>> =
        serde_json::from_str(raw_json).map_err(|e| format!("raw price file: {e}"))?;
    let mut entries = BTreeMap::new();
    for (key, value) in &raw {
        let Ok(object) = serde_json::from_str::<RawObject>(value.get()) else {
            continue;
        };
        let (Some(provider), Some(mode)) =
            (string_field(&object, PROVIDER), string_field(&object, MODE))
        else {
            continue;
        };
        if provider_tier(&provider).is_none() || !MODES.contains(&mode.as_str()) {
            continue;
        }
        let flat = flat_costs(&object);
        let (costs, from_lowest_tier) = if has_a_price(&flat) {
            (flat, false)
        } else {
            match lowest_tier_costs(&object) {
                Some(tier) if has_a_price(&tier) => (tier, true),
                _ => continue,
            }
        };
        entries.insert(
            key.clone(),
            ReducedEntry {
                provider,
                mode,
                costs,
                from_lowest_tier,
            },
        );
    }
    Ok(Reduction {
        raw_entries: raw.len(),
        entries,
    })
}

fn json_string(text: &str) -> String {
    serde_json::Value::String(text.to_string()).to_string()
}

pub fn render_reduced(entries: &BTreeMap<String, ReducedEntry>) -> String {
    let mut out = String::from("{\n");
    for (index, (key, entry)) in entries.iter().enumerate() {
        let mut fields: BTreeMap<&str, String> = entry
            .costs
            .iter()
            .map(|(field, text)| (*field, text.clone()))
            .collect();
        fields.insert(PROVIDER, json_string(&entry.provider));
        fields.insert(MODE, json_string(&entry.mode));
        if entry.from_lowest_tier {
            fields.insert(COST_SOURCE, json_string(COST_SOURCE_LOWEST_TIER));
        }
        let _ = writeln!(out, "  {}: {{", json_string(key));
        for (field_index, (field, value)) in fields.iter().enumerate() {
            let comma = if field_index + 1 < fields.len() {
                ","
            } else {
                ""
            };
            let _ = writeln!(out, "    {}: {value}{comma}", json_string(field));
        }
        let comma = if index + 1 < entries.len() { "," } else { "" };
        let _ = writeln!(out, "  }}{comma}");
    }
    out.push_str("}\n");
    out
}

pub fn parse_reduced(reduced_json: &str) -> Result<BTreeMap<String, ReducedEntry>, String> {
    let raw: BTreeMap<String, RawObject> =
        serde_json::from_str(reduced_json).map_err(|e| format!("reduced price file: {e}"))?;
    let mut entries = BTreeMap::new();
    for (key, object) in raw {
        let provider =
            string_field(&object, PROVIDER).ok_or_else(|| format!("{key}: missing {PROVIDER}"))?;
        let mode = string_field(&object, MODE).ok_or_else(|| format!("{key}: missing {MODE}"))?;
        let mut costs = BTreeMap::new();
        for field in COST_FIELDS {
            if let Some(value) = object.get(field) {
                usd_per_token_to_micros_per_million(value.get())
                    .map_err(|e| format!("{key}.{field}: {e}"))?;
                costs.insert(field, value.get().to_string());
            }
        }
        let from_lowest_tier = match string_field(&object, COST_SOURCE).as_deref() {
            None => false,
            Some(COST_SOURCE_LOWEST_TIER) => true,
            Some(other) => return Err(format!("{key}: unknown {COST_SOURCE} `{other}`")),
        };
        entries.insert(
            key,
            ReducedEntry {
                provider,
                mode,
                costs,
                from_lowest_tier,
            },
        );
    }
    Ok(entries)
}

struct Candidate {
    id: String,
    dated_id: Option<String>,
    tier: usize,
    is_undated_alias: bool,
    rate: Rate,
}

fn or_else(micros: u64, fallback: u64) -> u64 {
    if micros == 0 {
        fallback
    } else {
        micros
    }
}

fn candidate(key: &str, entry: &ReducedEntry) -> Result<Option<Candidate>, String> {
    let Some(tier) = provider_tier(&entry.provider) else {
        return Ok(None);
    };
    if !MODES.contains(&entry.mode.as_str()) {
        return Ok(None);
    }
    let cost = |field| micros(&entry.costs, field).map_err(|e| format!("{key}.{field}: {e}"));
    let input = cost(INPUT)?;
    let output = cost(OUTPUT)?;
    if input == 0 && output == 0 {
        return Ok(None);
    }
    let lower = key.trim().to_ascii_lowercase();
    if !is_model_id(&lower) || is_free_or_local(&lower) {
        return Ok(None);
    }
    let id = normalize_model_id_with(&lower, |_| false);
    if id.is_empty() {
        return Ok(None);
    }
    let is_undated_alias = lower.rsplit('/').next() == Some(id.as_str());
    let with_date = normalize_model_id_with(&lower, |_| true);
    let dated_id = (with_date != id).then_some(with_date);
    let cache_write = or_else(cost(CACHE_WRITE)?, input);
    Ok(Some(Candidate {
        id,
        dated_id,
        tier,
        is_undated_alias,
        rate: Rate {
            input,
            cache_write,
            cache_write_1h: or_else(cost(CACHE_WRITE_1H)?, cache_write),
            cache_read: or_else(cost(CACHE_READ)?, input),
            output,
        },
    }))
}

pub fn select(entries: &BTreeMap<String, ReducedEntry>) -> Result<Table, String> {
    let mut groups: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    for (key, entry) in entries {
        if let Some(found) = candidate(key, entry)? {
            groups
                .entry(spelling_key(&found.id))
                .or_default()
                .push(found);
        }
    }

    let mut rows = Vec::new();
    let mut conflicts = Vec::new();
    for candidates in groups.into_values() {
        let Some(best_tier) = candidates.iter().map(|c| c.tier).min() else {
            continue;
        };
        let in_tier: Vec<&Candidate> = candidates.iter().filter(|c| c.tier == best_tier).collect();
        let aliases: Vec<&Candidate> = in_tier
            .iter()
            .copied()
            .filter(|c| c.is_undated_alias)
            .collect();
        let has_alias = !aliases.is_empty();
        let pool = if has_alias { &aliases } else { &in_tier };
        let rates: BTreeSet<Rate> = pool.iter().map(|c| c.rate).collect();
        let Some(id) = pool.iter().map(|c| c.id.as_str()).min() else {
            continue;
        };
        match (rates.len(), rates.first()) {
            (1, Some(&alias_rate)) => {
                rows.push((id.to_string(), alias_rate));
                if has_alias {
                    select_dated(&in_tier, alias_rate, &mut rows, &mut conflicts);
                }
            }
            _ => conflicts.push(id.to_string()),
        }
    }
    rows.sort();
    conflicts.sort();
    Ok(Table { rows, conflicts })
}

fn select_dated(
    in_tier: &[&Candidate],
    alias_rate: Rate,
    rows: &mut Vec<(String, Rate)>,
    conflicts: &mut Vec<String>,
) {
    let mut dated: BTreeMap<String, Vec<(&str, Rate)>> = BTreeMap::new();
    for candidate in in_tier {
        if let Some(dated_id) = &candidate.dated_id {
            dated
                .entry(spelling_key(dated_id))
                .or_default()
                .push((dated_id.as_str(), candidate.rate));
        }
    }
    for keys in dated.into_values() {
        let rates: BTreeSet<Rate> = keys.iter().map(|&(_, rate)| rate).collect();
        let Some(id) = keys.iter().map(|&(id, _)| id).min() else {
            continue;
        };
        match (rates.len(), rates.first()) {
            (1, Some(&rate)) if rate == alias_rate => {}
            (1, Some(&rate)) => rows.push((id.to_string(), rate)),
            _ => conflicts.push(id.to_string()),
        }
    }
}

fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push('_');
        }
        out.push(digit);
    }
    out
}

pub fn render_table(table: &Table, litellm_commit: &str, snapshot_date: &str) -> String {
    let mut out = String::new();
    out.push_str("use crate::pricing::ModelRate;\n\n");
    out.push_str("/// The commit of BerriAI/litellm the price table was generated from.\n");
    let _ = writeln!(
        out,
        "pub const LITELLM_COMMIT: &str = \"{litellm_commit}\";"
    );
    out.push_str("/// The UTC date of that commit.\n");
    let _ = writeln!(
        out,
        "pub const PRICING_SNAPSHOT_DATE: &str = \"{snapshot_date}\";"
    );
    out.push_str("\n#[rustfmt::skip]\n");
    out.push_str("pub(crate) const BUILTIN_RATES: &[(&str, ModelRate)] = &[\n");
    for (id, rate) in &table.rows {
        let one_hour = if rate.cache_write_1h == rate.cache_write {
            String::new()
        } else {
            format!(".with_cache_write_1h({})", grouped(rate.cache_write_1h))
        };
        let _ = writeln!(
            out,
            "    (\"{id}\", ModelRate::micros({}, {}, {}, {}){one_hour}),",
            grouped(rate.input),
            grouped(rate.cache_write),
            grouped(rate.cache_read),
            grouped(rate.output),
        );
    }
    out.push_str("];\n");
    out.push_str("\n#[rustfmt::skip]\n");
    out.push_str("pub(crate) const OMITTED_RATE_CONFLICTS: &[&str] = &[\n");
    for id in &table.conflicts {
        let _ = writeln!(out, "    \"{id}\",");
    }
    out.push_str("];\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(reduced_json: &str) -> Table {
        let entries = parse_reduced(reduced_json).unwrap_or_default();
        assert!(!entries.is_empty(), "fixture parses");
        select(&entries).unwrap_or(Table {
            rows: Vec::new(),
            conflicts: vec!["select failed".to_string()],
        })
    }

    fn entry(provider: &str, input: &str, output: &str) -> String {
        format!(
            r#"{{"litellm_provider":"{provider}","mode":"chat","input_cost_per_token":{input},"output_cost_per_token":{output}}}"#
        )
    }

    fn row(table: &Table, id: &str) -> Option<Rate> {
        table
            .rows
            .iter()
            .find(|(row_id, _)| row_id == id)
            .map(|&(_, rate)| rate)
    }

    fn flat(input: u64, output: u64) -> Rate {
        Rate {
            input,
            cache_write: input,
            cache_write_1h: input,
            cache_read: input,
            output,
        }
    }

    #[test]
    fn reduce_keeps_only_priced_chat_entries_of_known_providers_and_their_cost_text() {
        let raw = r#"{
            "sample_spec": {"litellm_provider": "one of https://docs.litellm.ai/docs/providers", "mode": "chat", "input_cost_per_token": 0.0},
            "claude-x": {"litellm_provider": "anthropic", "mode": "chat", "input_cost_per_token": 3e-06, "output_cost_per_token": 1.5e-05, "cache_read_input_token_cost": 3e-07, "cache_creation_input_token_cost_above_1hr": 6e-06, "cache_creation_input_token_cost_above_1hr_above_200k_tokens": 1.2e-05, "input_cost_per_token_batches": 1.5e-06, "max_tokens": 64000, "supports_vision": true, "search_context_cost_per_query": {"a": 0.01}},
            "bedrock/claude-x": {"litellm_provider": "bedrock", "mode": "chat", "input_cost_per_token": 9e-06, "output_cost_per_token": 9e-05},
            "azure/gpt-x": {"litellm_provider": "azure", "mode": "chat", "input_cost_per_token": 9e-06, "output_cost_per_token": 9e-05},
            "vertex-gemini-x": {"litellm_provider": "vertex_ai-language-models", "mode": "chat", "input_cost_per_token": 9e-06, "output_cost_per_token": 9e-05},
            "dall-e-x": {"litellm_provider": "openai", "mode": "image_generation", "input_cost_per_token": 9e-06, "output_cost_per_token": 9e-05},
            "gpt-free": {"litellm_provider": "openai", "mode": "chat", "input_cost_per_token": 0, "output_cost_per_token": 0.0},
            "gpt-r": {"litellm_provider": "openai", "mode": "responses", "input_cost_per_token": 0.0, "output_cost_per_token": 1e-06},
            "dashscope/qwen-tiered": {"litellm_provider": "dashscope", "mode": "chat", "tiered_pricing": [{"input_cost_per_token": 1e-06, "output_cost_per_token": 5e-06, "cache_read_input_token_cost": 1e-07, "range": [0, 32000.0]}, {"input_cost_per_token": 1.8e-06, "output_cost_per_token": 9e-06, "range": [32000.0, 128000.0]}]},
            "not-an-object": 7
        }"#;
        let reduction = reduce(raw).unwrap_or(Reduction {
            raw_entries: 0,
            entries: BTreeMap::new(),
        });
        assert_eq!(reduction.raw_entries, 10);
        let keys: Vec<&str> = reduction.entries.keys().map(String::as_str).collect();
        assert_eq!(keys, ["claude-x", "dashscope/qwen-tiered", "gpt-r"]);
        let rendered = render_reduced(&reduction.entries);
        assert_eq!(
            rendered,
            r#"{
  "claude-x": {
    "cache_creation_input_token_cost_above_1hr": 6e-06,
    "cache_read_input_token_cost": 3e-07,
    "input_cost_per_token": 3e-06,
    "litellm_provider": "anthropic",
    "mode": "chat",
    "output_cost_per_token": 1.5e-05
  },
  "dashscope/qwen-tiered": {
    "cache_read_input_token_cost": 1e-07,
    "cost_source": "tiered_pricing_from_zero",
    "input_cost_per_token": 1e-06,
    "litellm_provider": "dashscope",
    "mode": "chat",
    "output_cost_per_token": 5e-06
  },
  "gpt-r": {
    "input_cost_per_token": 0.0,
    "litellm_provider": "openai",
    "mode": "responses",
    "output_cost_per_token": 1e-06
  }
}
"#
        );
        assert_eq!(parse_reduced(&rendered), Ok(reduction.entries));
    }

    #[test]
    fn origin_provider_beats_a_hosting_lab_which_beats_an_aggregator() {
        let json = format!(
            r#"{{
                "deepseek/model-a": {origin},
                "dashscope/model-a": {host},
                "openrouter/deepseek/model-a": {aggregator},
                "dashscope/model-b": {host},
                "openrouter/qwen/model-b": {aggregator},
                "openrouter/x/model-c": {aggregator}
            }}"#,
            origin = entry("deepseek", "1e-06", "2e-06"),
            host = entry("dashscope", "3e-06", "4e-06"),
            aggregator = entry("openrouter", "5e-06", "6e-06"),
        );
        let table = table(&json);
        assert_eq!(row(&table, "model-a"), Some(flat(1_000_000, 2_000_000)));
        assert_eq!(row(&table, "model-b"), Some(flat(3_000_000, 4_000_000)));
        assert_eq!(row(&table, "model-c"), Some(flat(5_000_000, 6_000_000)));
        assert!(table.conflicts.is_empty());
    }

    #[test]
    fn undated_alias_wins_and_dated_keys_must_agree_without_one() {
        let json = format!(
            r#"{{
                "gpt-a": {alias},
                "gpt-a-2026-01-01": {old},
                "gpt-b-2026-01-01": {old},
                "gpt-b-20260301": {old},
                "gpt-c-2026-01-01": {old},
                "gpt-c-2026-03-01": {alias},
                "gpt-d": {alias},
                "openai/gpt-d": {old}
            }}"#,
            alias = entry("openai", "1e-06", "2e-06"),
            old = entry("openai", "7e-06", "8e-06"),
        );
        let table = table(&json);
        assert_eq!(row(&table, "gpt-a"), Some(flat(1_000_000, 2_000_000)));
        assert_eq!(row(&table, "gpt-b"), Some(flat(7_000_000, 8_000_000)));
        assert_eq!(row(&table, "gpt-c"), None);
        assert_eq!(row(&table, "gpt-d"), None);
        assert_eq!(table.conflicts, ["gpt-c", "gpt-d"]);
    }

    #[test]
    fn dated_key_priced_unlike_its_alias_gets_a_row_of_its_own() {
        let json = format!(
            r#"{{
                "gpt-a": {alias},
                "gpt-a-2026-01-01": {old},
                "openai/gpt-a-2026-01-01": {old},
                "gpt-a-2026-03-01": {alias},
                "gpt-a-20260501": {old},
                "openai/gpt-a-20260501": {alias},
                "gpt-e-2026-01-01": {old},
                "gpt-e-2026-03-01": {old},
                "openrouter/openai/gpt-a-2026-03-01": {aggregator}
            }}"#,
            alias = entry("openai", "1e-06", "2e-06"),
            old = entry("openai", "7e-06", "8e-06"),
            aggregator = entry("openrouter", "9e-06", "9e-06"),
        );
        let table = table(&json);
        let ids: Vec<&str> = table.rows.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["gpt-a", "gpt-a-2026-01-01", "gpt-e"]);
        assert_eq!(row(&table, "gpt-a"), Some(flat(1_000_000, 2_000_000)));
        assert_eq!(
            row(&table, "gpt-a-2026-01-01"),
            Some(flat(7_000_000, 8_000_000))
        );
        assert_eq!(
            table.conflicts,
            ["gpt-a-20260501"],
            "a dated id whose own keys disagree stays unpriced instead of taking the alias rate"
        );
    }

    #[test]
    fn missing_or_zero_cache_costs_fall_back_to_the_input_rate() {
        let json = r#"{
            "zai/glm-x": {"litellm_provider":"zai","mode":"chat","input_cost_per_token":1.4e-06,"output_cost_per_token":4.4e-06,"cache_read_input_token_cost":2.6e-07,"cache_creation_input_token_cost":0},
            "claude-y": {"litellm_provider":"anthropic","mode":"chat","input_cost_per_token":3e-06,"output_cost_per_token":1.5e-05,"cache_read_input_token_cost":3e-07,"cache_creation_input_token_cost":3.75e-06},
            "claude-z": {"litellm_provider":"anthropic","mode":"chat","input_cost_per_token":3e-06,"output_cost_per_token":1.5e-05,"cache_read_input_token_cost":3e-07,"cache_creation_input_token_cost":3.75e-06,"cache_creation_input_token_cost_above_1hr":6e-06},
            "gpt-z": {"litellm_provider":"openai","mode":"chat","input_cost_per_token":3e-05,"output_cost_per_token":1.8e-04}
        }"#;
        let table = table(json);
        assert_eq!(
            row(&table, "glm-x"),
            Some(Rate {
                input: 1_400_000,
                cache_write: 1_400_000,
                cache_write_1h: 1_400_000,
                cache_read: 260_000,
                output: 4_400_000
            })
        );
        assert_eq!(
            row(&table, "claude-y"),
            Some(Rate {
                input: 3_000_000,
                cache_write: 3_750_000,
                cache_write_1h: 3_750_000,
                cache_read: 300_000,
                output: 15_000_000
            }),
            "a model without a one-hour rate is charged its five-minute rate for one-hour writes"
        );
        assert_eq!(
            row(&table, "claude-z"),
            Some(Rate {
                input: 3_000_000,
                cache_write: 3_750_000,
                cache_write_1h: 6_000_000,
                cache_read: 300_000,
                output: 15_000_000
            })
        );
        assert_eq!(row(&table, "gpt-z"), Some(flat(30_000_000, 180_000_000)));
    }

    #[test]
    fn keys_normalize_like_scanned_model_ids_and_spelling_variants_share_one_row() {
        let json = format!(
            r#"{{
                "minimax/MiniMax-M9.1": {minimax},
                "mistral/mistral-medium-9.5": {mistral},
                "mistral/mistral-medium-9-5": {mistral},
                "xai/grok-9-high": {xai},
                "xai/has space": {xai},
                "xai/local-looking:free": {xai}
            }}"#,
            minimax = entry("minimax", "1e-06", "2e-06"),
            mistral = entry("mistral", "3e-06", "4e-06"),
            xai = entry("xai", "5e-06", "6e-06"),
        );
        let table = table(&json);
        let ids: Vec<&str> = table.rows.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["grok-9", "minimax-m9.1", "mistral-medium-9-5"]);
    }

    #[test]
    fn rendered_table_is_sorted_grouped_and_stable() {
        let table = Table {
            rows: vec![
                (
                    "a-model".to_string(),
                    Rate {
                        input: 1_250_000,
                        cache_write: 1_250_000,
                        cache_write_1h: 2_000_000,
                        cache_read: 125_000,
                        output: 10_000_000,
                    },
                ),
                ("b-model".to_string(), flat(999, 0)),
            ],
            conflicts: vec!["c-model".to_string()],
        };
        assert_eq!(
            render_table(&table, "0123abcd", "2026-01-02"),
            "use crate::pricing::ModelRate;\n\n/// The commit of BerriAI/litellm the price table was generated from.\npub const LITELLM_COMMIT: &str = \"0123abcd\";\n/// The UTC date of that commit.\npub const PRICING_SNAPSHOT_DATE: &str = \"2026-01-02\";\n\n#[rustfmt::skip]\npub(crate) const BUILTIN_RATES: &[(&str, ModelRate)] = &[\n    (\"a-model\", ModelRate::micros(1_250_000, 1_250_000, 125_000, 10_000_000).with_cache_write_1h(2_000_000)),\n    (\"b-model\", ModelRate::micros(999, 999, 999, 0)),\n];\n\n#[rustfmt::skip]\npub(crate) const OMITTED_RATE_CONFLICTS: &[&str] = &[\n    \"c-model\",\n];\n"
        );
    }
}
