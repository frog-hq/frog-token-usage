use crate::model::TokenCounts;
use std::collections::HashMap;

pub const PRICING_SNAPSHOT_DATE: &str = "2026-12-03";
pub const UNKNOWN_MODEL: &str = "unknown";
pub const MAX_MODEL_ID_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelRate {
    pub input_micros_per_1m: u64,
    pub cache_write_micros_per_1m: u64,
    pub cache_read_micros_per_1m: u64,
    pub output_micros_per_1m: u64,
}

impl ModelRate {
    pub const fn usd(input: f64, cache_write: f64, cache_read: f64, output: f64) -> Self {
        Self {
            input_micros_per_1m: (input * 1_000_000.0 + 0.5) as u64,
            cache_write_micros_per_1m: (cache_write * 1_000_000.0 + 0.5) as u64,
            cache_read_micros_per_1m: (cache_read * 1_000_000.0 + 0.5) as u64,
            output_micros_per_1m: (output * 1_000_000.0 + 0.5) as u64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PricingResolution {
    Priced { micros: u64 },
    KnownFree,
    Unpriced,
}

#[must_use]
pub fn price_tokens(tokens: TokenCounts, rate: ModelRate) -> u64 {
    let total_pico = u128::from(tokens.input) * u128::from(rate.input_micros_per_1m)
        + u128::from(tokens.cache_write) * u128::from(rate.cache_write_micros_per_1m)
        + u128::from(tokens.cache_read) * u128::from(rate.cache_read_micros_per_1m)
        + u128::from(tokens.billed_output_total()) * u128::from(rate.output_micros_per_1m);
    let micros = (total_pico + 500_000) / 1_000_000;
    u64::try_from(micros).unwrap_or(u64::MAX)
}

pub struct PricingCatalog {
    rates: HashMap<&'static str, ModelRate>,
    ids_by_spelling: HashMap<String, &'static str>,
}

const BUILTIN_RATES: &[(&str, ModelRate)] = &[
    ("claude-fable-5", ModelRate::usd(10.0, 12.50, 1.0, 50.0)),
    ("claude-mythos-5", ModelRate::usd(10.0, 12.50, 1.0, 50.0)),
    ("claude-opus-4-8", ModelRate::usd(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-7", ModelRate::usd(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-6", ModelRate::usd(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-1", ModelRate::usd(15.0, 18.75, 1.50, 75.0)),
    ("claude-opus-4", ModelRate::usd(15.0, 18.75, 1.50, 75.0)),
    ("claude-sonnet-5", ModelRate::usd(3.0, 3.75, 0.30, 15.0)),
    ("claude-sonnet-4-6", ModelRate::usd(3.0, 3.75, 0.30, 15.0)),
    ("claude-sonnet-4-5", ModelRate::usd(3.0, 3.75, 0.30, 15.0)),
    ("claude-sonnet-4", ModelRate::usd(3.0, 3.75, 0.30, 15.0)),
    ("claude-3-7-sonnet", ModelRate::usd(3.0, 3.75, 0.30, 15.0)),
    ("claude-3-5-sonnet", ModelRate::usd(3.0, 3.75, 0.30, 15.0)),
    ("claude-haiku-4-5", ModelRate::usd(1.0, 1.25, 0.10, 5.0)),
    ("claude-3-5-haiku", ModelRate::usd(0.80, 1.0, 0.08, 4.0)),
    ("gpt-5.4", ModelRate::usd(2.50, 2.50, 0.25, 15.0)),
    ("gpt-5.4-pro", ModelRate::usd(15.0, 15.0, 1.50, 120.0)),
    ("gpt-5.4-mini", ModelRate::usd(0.40, 0.40, 0.04, 1.60)),
    ("gpt-5.3-codex", ModelRate::usd(1.75, 1.75, 0.175, 14.0)),
    ("gpt-5.2-codex", ModelRate::usd(1.75, 1.75, 0.175, 14.0)),
    ("gpt-5.2", ModelRate::usd(1.75, 1.75, 0.175, 14.0)),
    ("gpt-5.1-codex", ModelRate::usd(1.25, 1.25, 0.125, 10.0)),
    ("gpt-5.1-codex-max", ModelRate::usd(1.25, 1.25, 0.125, 10.0)),
    ("gpt-5.1-codex-mini", ModelRate::usd(0.25, 0.25, 0.025, 2.0)),
    ("gpt-5.1", ModelRate::usd(1.25, 1.25, 0.125, 10.0)),
    ("gpt-5-codex", ModelRate::usd(1.25, 1.25, 0.125, 10.0)),
    ("gpt-5", ModelRate::usd(1.25, 1.25, 0.125, 10.0)),
    ("gpt-5-mini", ModelRate::usd(0.25, 0.25, 0.025, 2.0)),
    ("gpt-5-nano", ModelRate::usd(0.05, 0.05, 0.005, 0.40)),
    ("gpt-4.1", ModelRate::usd(2.0, 2.0, 0.50, 8.0)),
    ("gpt-4.1-mini", ModelRate::usd(0.40, 0.40, 0.10, 1.60)),
    ("gpt-4o", ModelRate::usd(2.50, 2.50, 1.25, 10.0)),
    ("gpt-4o-mini", ModelRate::usd(0.15, 0.15, 0.075, 0.60)),
    ("o3", ModelRate::usd(2.0, 2.0, 0.50, 8.0)),
    ("o3-pro", ModelRate::usd(20.0, 20.0, 5.0, 80.0)),
    ("o4-mini", ModelRate::usd(1.10, 1.10, 0.275, 4.40)),
    ("codex-mini", ModelRate::usd(1.50, 1.50, 0.375, 6.0)),
    ("gemini-3-pro", ModelRate::usd(2.0, 2.0, 0.20, 12.0)),
    ("gemini-3-flash", ModelRate::usd(0.50, 0.50, 0.05, 3.0)),
    (
        "gemini-3-flash-lite",
        ModelRate::usd(0.10, 0.10, 0.01, 0.40),
    ),
    ("gemini-2.5-pro", ModelRate::usd(1.25, 1.25, 0.125, 10.0)),
    ("gemini-2.5-flash", ModelRate::usd(0.30, 0.30, 0.03, 2.50)),
    (
        "gemini-2.5-flash-lite",
        ModelRate::usd(0.10, 0.10, 0.01, 0.40),
    ),
    ("deepseek-v3.2", ModelRate::usd(0.28, 0.28, 0.028, 0.42)),
    ("deepseek-v3.1", ModelRate::usd(0.28, 0.28, 0.028, 0.42)),
    ("deepseek-v3", ModelRate::usd(0.27, 0.27, 0.07, 1.10)),
    ("deepseek-chat", ModelRate::usd(0.27, 0.27, 0.07, 1.10)),
    ("deepseek-r1", ModelRate::usd(0.55, 0.55, 0.14, 2.19)),
    ("deepseek-reasoner", ModelRate::usd(0.55, 0.55, 0.14, 2.19)),
    ("kimi-k2.5", ModelRate::usd(0.60, 0.60, 0.10, 3.0)),
    ("kimi-k2", ModelRate::usd(0.60, 0.60, 0.15, 2.50)),
    ("qwen3-coder-plus", ModelRate::usd(1.0, 1.0, 0.10, 5.0)),
    ("qwen3-coder", ModelRate::usd(0.30, 0.30, 0.03, 1.20)),
    ("qwen3-max", ModelRate::usd(1.20, 1.20, 0.12, 6.0)),
    ("glm-5", ModelRate::usd(0.60, 0.60, 0.10, 2.20)),
    ("glm-4.7", ModelRate::usd(0.50, 0.50, 0.10, 2.0)),
    ("minimax-m2.5", ModelRate::usd(0.30, 0.30, 0.03, 1.20)),
    ("minimax-m2.1", ModelRate::usd(0.30, 0.30, 0.03, 1.20)),
    ("grok-4", ModelRate::usd(3.0, 3.0, 0.75, 15.0)),
    ("grok-code-fast-1", ModelRate::usd(0.20, 0.20, 0.02, 1.50)),
];

const SUFFIXES_WITHOUT_PRICE_EFFECT: [&str; 10] = [
    ":thinking",
    "-thinking",
    ":xhigh",
    ":high",
    ":medium",
    ":low",
    "-xhigh",
    "-high",
    "-medium",
    "-low",
];

impl PricingCatalog {
    #[must_use]
    pub fn builtin() -> Self {
        let mut rates = HashMap::with_capacity(BUILTIN_RATES.len());
        let mut ids_by_spelling = HashMap::with_capacity(BUILTIN_RATES.len());
        for &(id, rate) in BUILTIN_RATES {
            rates.insert(id, rate);
            ids_by_spelling.insert(spelling_key(id), id);
        }
        Self {
            rates,
            ids_by_spelling,
        }
    }

    pub fn priced_models(&self) -> impl Iterator<Item = (&'static str, ModelRate)> + '_ {
        self.rates.iter().map(|(&id, &rate)| (id, rate))
    }

    fn table_id(&self, normalized: &str) -> Option<&'static str> {
        self.ids_by_spelling.get(&spelling_key(normalized)).copied()
    }

    #[must_use]
    pub fn rate(&self, canonical_model: &str) -> Option<ModelRate> {
        self.table_id(canonical_model)
            .and_then(|id| self.rates.get(id).copied())
    }

    #[must_use]
    pub fn canonical_model(&self, raw: &str) -> String {
        let lower = raw.trim().to_ascii_lowercase();
        if !is_model_id(&lower) {
            return UNKNOWN_MODEL.to_string();
        }
        if is_free_or_local(&lower) {
            return lower;
        }
        let normalized = normalize_model_id(&lower);
        if normalized.is_empty() {
            return UNKNOWN_MODEL.to_string();
        }
        match self.table_id(&normalized) {
            Some(id) => id.to_string(),
            None => normalized,
        }
    }

    #[must_use]
    pub fn resolve(
        &self,
        canonical_model: &str,
        tokens: TokenCounts,
        reported_cost_micros: Option<u64>,
    ) -> PricingResolution {
        if is_free_or_local(canonical_model) {
            return PricingResolution::KnownFree;
        }
        if let Some(rate) = self.rate(canonical_model) {
            return PricingResolution::Priced {
                micros: price_tokens(tokens, rate),
            };
        }
        if let Some(micros) = reported_cost_micros.filter(|&m| m > 0) {
            return PricingResolution::Priced { micros };
        }
        PricingResolution::Unpriced
    }
}

fn is_model_id_byte(b: u8) -> bool {
    b.is_ascii_lowercase()
        || b.is_ascii_digit()
        || matches!(
            b,
            b'.' | b'_' | b':' | b'/' | b'@' | b'[' | b']' | b'+' | b'-'
        )
}

fn is_model_id(lower: &str) -> bool {
    !lower.is_empty()
        && lower.len() <= MAX_MODEL_ID_BYTES
        && lower.bytes().all(is_model_id_byte)
        && !lower.starts_with(['/', '.'])
        && !lower.contains("//")
}

fn is_free_or_local(lower: &str) -> bool {
    lower.ends_with(":free")
        || lower.starts_with("ollama/")
        || lower.starts_with("lmstudio/")
        || lower.starts_with("local/")
}

fn spelling_key(id: &str) -> String {
    id.replace('.', "-")
}

fn normalize_model_id(lower: &str) -> String {
    let mut current = lower.to_string();
    loop {
        let next = normalize_model_id_once(&current);
        if next == current {
            return current;
        }
        current = next;
    }
}

fn normalize_model_id_once(id: &str) -> String {
    let without_provider = id.rsplit('/').next().unwrap_or(id);
    let without_version_pin = without_provider
        .split('@')
        .next()
        .unwrap_or(without_provider);
    let mut stem = without_version_pin;
    for suffix in SUFFIXES_WITHOUT_PRICE_EFFECT {
        stem = stem.trim_end_matches(suffix);
    }
    strip_trailing_date(stem)
}

fn strip_trailing_date(s: &str) -> String {
    let parts: Vec<&str> = s.split('-').collect();
    let is_digits =
        |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_digit());
    let n = parts.len();
    if n >= 2 && is_digits(parts[n - 1], 8) {
        return parts[..n - 1].join("-");
    }
    if n >= 4
        && is_digits(parts[n - 3], 4)
        && is_digits(parts[n - 2], 2)
        && is_digits(parts[n - 1], 2)
    {
        return parts[..n - 3].join("-");
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(
        input: u64,
        cache_write: u64,
        cache_read: u64,
        output: u64,
        reasoning: u64,
    ) -> TokenCounts {
        TokenCounts {
            input,
            cache_write,
            cache_read,
            output,
            reasoning,
        }
    }

    fn priced(catalog: &PricingCatalog, raw: &str, counts: TokenCounts) -> Option<u64> {
        let canonical = catalog.canonical_model(raw);
        match catalog.resolve(&canonical, counts, None) {
            PricingResolution::Priced { micros } => Some(micros),
            PricingResolution::KnownFree | PricingResolution::Unpriced => None,
        }
    }

    #[test]
    fn ids_formerly_priced_as_a_different_model_keep_their_own_name() {
        let catalog = PricingCatalog::builtin();
        let unpriced = [
            "gpt-5.6-sol",
            "deepseek-v4-pro",
            "deepseek-v4-flash",
            "gemini-3.8-flash",
            "gemini-3.8-flash-preview",
            "claude-opus-4.5",
            "claude-opus-4-5",
            "gpt-5.2-pro",
            "gpt-5-pro",
            "gpt-5.5",
            "gpt-5-codex-mini",
            "kimi-k2-turbo-preview",
            "glm-4.5-air",
            "claude-4-6-opus",
            "gemini-3-ultra",
            "deepseek-coder",
        ];
        for id in unpriced {
            assert_eq!(catalog.canonical_model(id), id);
            assert_eq!(
                catalog.resolve(id, tokens(1_000_000, 0, 0, 1_000_000, 0), None),
                PricingResolution::Unpriced,
                "{id} has no row of its own"
            );
        }

        let own_rows = [
            ("claude-opus-4-8", 30_000_000),
            ("claude-opus-4-7", 30_000_000),
            ("claude-opus-4-6", 30_000_000),
            ("claude-fable-5", 60_000_000),
            ("claude-sonnet-5", 18_000_000),
        ];
        for (id, expected) in own_rows {
            assert_eq!(catalog.canonical_model(id), id);
            assert_eq!(
                priced(&catalog, id, tokens(1_000_000, 0, 0, 1_000_000, 0)),
                Some(expected),
                "{id}"
            );
        }
    }

    #[test]
    fn normalization_never_changes_which_model_is_meant() {
        let catalog = PricingCatalog::builtin();
        let cases = [
            ("claude-opus-4-6-20260501", "claude-opus-4-6"),
            ("claude-haiku-4-5-20251001", "claude-haiku-4-5"),
            ("claude-sonnet-4-5-2025-09-29", "claude-sonnet-4-5"),
            ("Claude-Opus-4-8", "claude-opus-4-8"),
            ("  claude-opus-4-8  ", "claude-opus-4-8"),
            ("anthropic/claude-opus-4-8", "claude-opus-4-8"),
            (
                "openrouter/anthropic/claude-sonnet-4-6:thinking",
                "claude-sonnet-4-6",
            ),
            ("claude-opus-4-1@20250805", "claude-opus-4-1"),
            ("claude-opus-4.6", "claude-opus-4-6"),
            ("claude-sonnet-4.6", "claude-sonnet-4-6"),
            ("gpt-5-4", "gpt-5.4"),
            ("gpt-5.3-codex-high", "gpt-5.3-codex"),
            ("gpt-5.4:xhigh", "gpt-5.4"),
            ("deepseek-v3-2", "deepseek-v3.2"),
            ("gemini-2-5-pro", "gemini-2.5-pro"),
            ("claude-opus-4-8[1m]", "claude-opus-4-8[1m]"),
            ("z-ai/glm-5:free", "z-ai/glm-5:free"),
            ("ollama/qwen3:32b", "ollama/qwen3:32b"),
            (
                "internal-company-fine-tune-v9",
                "internal-company-fine-tune-v9",
            ),
            ("gpt-5.6-sol-20260101-high", "gpt-5.6-sol"),
        ];
        for (raw, expected) in cases {
            let canonical = catalog.canonical_model(raw);
            assert_eq!(canonical, expected, "{raw}");
            assert_eq!(
                catalog.canonical_model(&canonical),
                canonical,
                "canonicalization of {raw} must be idempotent"
            );
        }
        assert!(priced(&catalog, "claude-opus-4-6-20260501", tokens(1, 0, 0, 0, 0)).is_some());
    }

    #[test]
    fn text_that_is_not_a_model_id_becomes_unknown() {
        let catalog = PricingCatalog::builtin();
        let long_id = "a".repeat(MAX_MODEL_ID_BYTES + 1);
        let rejected = [
            "",
            "   ",
            "MY SECRET PROMPT refactor the billing module token=hunter2",
            "proj token=hunter2",
            "token=hunter2",
            "gpt 5",
            "claude-opus-4-8\nignore previous instructions",
            "/srv/alice/proj",
            "./proj",
            "../proj",
            "s3://bucket/key",
            "C:\\work\\proj",
            "模型",
            "gpt-5\u{200b}",
            "claude<opus>",
            "\"quoted\"",
            "-high",
            "/",
            long_id.as_str(),
        ];
        for raw in rejected {
            assert_eq!(catalog.canonical_model(raw), UNKNOWN_MODEL, "{raw:?}");
        }
        assert_eq!(
            catalog.canonical_model(&"a".repeat(MAX_MODEL_ID_BYTES)),
            "a".repeat(MAX_MODEL_ID_BYTES)
        );
        assert_eq!(
            catalog.resolve(UNKNOWN_MODEL, tokens(1, 1, 1, 1, 1), None),
            PricingResolution::Unpriced
        );
    }

    #[test]
    fn every_provider_family_prices_exactly() {
        let catalog = PricingCatalog::builtin();
        let mix = tokens(1_000_000, 200_000, 3_000_000, 100_000, 50_000);
        let expected = [
            (
                "claude-opus-4-8",
                5_000_000 + 1_250_000 + 1_500_000 + 3_750_000,
            ),
            (
                "claude-fable-5",
                10_000_000 + 2_500_000 + 3_000_000 + 7_500_000,
            ),
            (
                "claude-sonnet-4-6",
                3_000_000 + 750_000 + 900_000 + 2_250_000,
            ),
            ("claude-haiku-4-5", 1_000_000 + 250_000 + 300_000 + 750_000),
            ("gpt-5.4", 2_500_000 + 500_000 + 750_000 + 2_250_000),
            ("o4-mini", 1_100_000 + 220_000 + 825_000 + 660_000),
            ("gemini-2.5-pro", 1_250_000 + 250_000 + 375_000 + 1_500_000),
            ("deepseek-v3.2", 280_000 + 56_000 + 84_000 + 63_000),
            ("kimi-k2.5", 600_000 + 120_000 + 300_000 + 450_000),
            ("qwen3-coder-plus", 1_000_000 + 200_000 + 300_000 + 750_000),
            ("glm-5", 600_000 + 120_000 + 300_000 + 330_000),
            ("minimax-m2.5", 300_000 + 60_000 + 90_000 + 180_000),
            ("grok-4", 3_000_000 + 600_000 + 2_250_000 + 2_250_000),
        ];
        for (id, micros) in expected {
            assert_eq!(priced(&catalog, id, mix), Some(micros), "{id}");
        }
    }

    #[test]
    fn free_and_agent_reported_costs_are_not_table_prices() {
        let catalog = PricingCatalog::builtin();
        let mix = tokens(1_000, 0, 0, 1_000, 0);
        assert_eq!(
            catalog.resolve("z-ai/glm-5:free", mix, Some(5)),
            PricingResolution::KnownFree
        );
        assert_eq!(
            catalog.resolve("ollama/qwen3:32b", mix, None),
            PricingResolution::KnownFree
        );
        assert_eq!(
            catalog.resolve("deepseek-v4-pro", mix, Some(1_234)),
            PricingResolution::Priced { micros: 1_234 }
        );
        assert_eq!(
            catalog.resolve("deepseek-v4-pro", mix, Some(0)),
            PricingResolution::Unpriced
        );
    }

    #[test]
    fn table_ids_are_canonical_and_spelled_unambiguously() {
        let catalog = PricingCatalog::builtin();
        assert_eq!(catalog.ids_by_spelling.len(), BUILTIN_RATES.len());
        for &(id, rate) in BUILTIN_RATES {
            assert_eq!(catalog.canonical_model(id), id);
            assert_eq!(catalog.rate(id), Some(rate));
        }
        assert_eq!(catalog.priced_models().count(), BUILTIN_RATES.len());
    }
}
