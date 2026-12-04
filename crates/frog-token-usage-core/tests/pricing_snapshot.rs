#![allow(clippy::unwrap_used, clippy::expect_used)]

use frog_token_usage_core::pricing::{ModelRate, PricingCatalog, OMITTED_RATE_CONFLICTS};
use frog_token_usage_core::{LITELLM_COMMIT, PRICING_SNAPSHOT_DATE};
use serde_json::Value;
use std::fs;
use std::path::Path;

fn repo_json(relative: &str) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    serde_json::from_str(&fs::read_to_string(root.join(relative)).unwrap()).unwrap()
}

fn micros_per_million(entry: &Value, field: &str) -> Option<u64> {
    entry
        .get(field)
        .and_then(Value::as_f64)
        .map(|usd_per_token| (usd_per_token * 1e12).round() as u64)
        .filter(|&micros| micros > 0)
}

#[test]
fn anchor_models_carry_the_rates_written_in_the_pinned_snapshot() {
    let reduced = repo_json("pricing/litellm-reduced.json");
    let catalog = PricingCatalog::builtin();
    let anchors = [
        (
            "claude-sonnet-4-5",
            "claude-sonnet-4-5",
            ModelRate::micros(3_000_000, 3_750_000, 300_000, 15_000_000),
        ),
        (
            "gpt-5",
            "gpt-5",
            ModelRate::micros(1_250_000, 1_250_000, 125_000, 10_000_000),
        ),
        (
            "gemini-2.5-pro",
            "gemini/gemini-2.5-pro",
            ModelRate::micros(1_250_000, 1_250_000, 125_000, 10_000_000),
        ),
    ];
    for (id, snapshot_key, pinned) in anchors {
        let entry = &reduced[snapshot_key];
        let input = micros_per_million(entry, "input_cost_per_token").unwrap();
        let in_snapshot = ModelRate::micros(
            input,
            micros_per_million(entry, "cache_creation_input_token_cost").unwrap_or(input),
            micros_per_million(entry, "cache_read_input_token_cost").unwrap_or(input),
            micros_per_million(entry, "output_cost_per_token").unwrap(),
        );
        assert_eq!(
            catalog.rate(id),
            Some(in_snapshot),
            "{id} must be priced exactly as `{snapshot_key}` in pricing/litellm-reduced.json"
        );
        assert_eq!(
            in_snapshot, pinned,
            "the snapshot moved the rate of {id}; update this anchor if the provider really changed its price"
        );
    }
}

#[test]
fn first_party_gemini_key_is_used_and_the_bare_vertex_key_is_not_in_the_snapshot() {
    let reduced = repo_json("pricing/litellm-reduced.json");
    assert_eq!(
        reduced["gemini/gemini-2.5-pro"]["litellm_provider"],
        "gemini"
    );
    assert!(reduced.get("gemini-2.5-pro").is_none());
    let used = [
        "anthropic",
        "dashscope",
        "deepseek",
        "gemini",
        "minimax",
        "mistral",
        "moonshot",
        "openai",
        "openrouter",
        "xai",
        "zai",
    ];
    for (key, entry) in reduced.as_object().unwrap() {
        let provider = entry["litellm_provider"].as_str().unwrap();
        assert!(
            used.contains(&provider),
            "{key} comes from `{provider}`, which is a reseller or cloud host"
        );
        assert!(matches!(entry["mode"].as_str(), Some("chat" | "responses")));
    }
}

#[test]
fn snapshot_constants_name_the_pinned_litellm_commit() {
    let source = repo_json("pricing/SOURCE.json");
    assert_eq!(source["repo"], "https://github.com/BerriAI/litellm");
    assert_eq!(source["path"], "model_prices_and_context_window.json");
    assert_eq!(source["commit"], LITELLM_COMMIT);
    assert_eq!(LITELLM_COMMIT.len(), 40);
    assert_eq!(source["sha256"].as_str().unwrap().len(), 64);
    let commit_date = source["commit_date"].as_str().unwrap();
    assert!(commit_date.ends_with('Z'), "{commit_date} is not UTC");
    assert_eq!(&commit_date[..10], PRICING_SNAPSHOT_DATE);
}

#[test]
fn models_omitted_for_conflicting_rates_are_pinned() {
    assert_eq!(
        OMITTED_RATE_CONFLICTS,
        ["ft:gpt-4o"],
        "the snapshot changed which models have no single rate among their first-party keys; these stay unpriced"
    );
}
