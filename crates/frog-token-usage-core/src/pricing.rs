use crate::model::TokenCounts;
use crate::model_id::{canonical_model_id_with, spelling_key};
use crate::pricing_table::{BUILTIN_RATES, OMITTED_RATE_CONFLICTS};
use std::collections::{HashMap, HashSet};

pub use crate::pricing_table::{LITELLM_COMMIT, PRICING_SNAPSHOT_DATE};

/// The list price of one model, in millionths of a US dollar per million
/// tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelRate {
    /// Input that was neither read from nor written to a cache.
    pub input_micros_per_1m: u64,
    /// Input written to a cache with a five-minute lifetime.
    pub cache_write_micros_per_1m: u64,
    /// Input written to a cache with a one-hour lifetime. The five-minute
    /// price where the snapshot lists no other.
    pub cache_write_1h_micros_per_1m: u64,
    /// Input read from a cache.
    pub cache_read_micros_per_1m: u64,
    /// Output and reasoning.
    pub output_micros_per_1m: u64,
}

impl ModelRate {
    #[must_use]
    pub(crate) const fn micros(input: u64, cache_write: u64, cache_read: u64, output: u64) -> Self {
        Self {
            input_micros_per_1m: input,
            cache_write_micros_per_1m: cache_write,
            cache_write_1h_micros_per_1m: cache_write,
            cache_read_micros_per_1m: cache_read,
            output_micros_per_1m: output,
        }
    }

    #[must_use]
    pub(crate) const fn with_cache_write_1h(mut self, cache_write_1h: u64) -> Self {
        self.cache_write_1h_micros_per_1m = cache_write_1h;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PricingResolution {
    Priced { micros: u64 },
    KnownFree,
    Unpriced,
}

/// The value of `tokens` at `rate`, in millionths of a US dollar, with every
/// cache write at the five-minute price.
#[must_use]
pub fn price_tokens(tokens: TokenCounts, rate: ModelRate) -> u64 {
    price_event(tokens, 0, rate)
}

pub(crate) fn price_event(tokens: TokenCounts, cache_write_1h: u64, rate: ModelRate) -> u64 {
    let one_hour = cache_write_1h.min(tokens.cache_write);
    let five_minutes = tokens.cache_write - one_hour;
    let total_pico = u128::from(tokens.input) * u128::from(rate.input_micros_per_1m)
        + u128::from(five_minutes) * u128::from(rate.cache_write_micros_per_1m)
        + u128::from(one_hour) * u128::from(rate.cache_write_1h_micros_per_1m)
        + u128::from(tokens.cache_read) * u128::from(rate.cache_read_micros_per_1m)
        + u128::from(tokens.billed_output_total()) * u128::from(rate.output_micros_per_1m);
    let micros = (total_pico + 500_000) / 1_000_000;
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// The price table compiled into the crate, generated from the LiteLLM
/// commit [`LITELLM_COMMIT`].
pub struct PricingCatalog {
    rates_by_spelling: HashMap<String, (&'static str, ModelRate)>,
    omitted_spellings: HashSet<String>,
}

impl PricingCatalog {
    /// The table.
    #[must_use]
    pub fn builtin() -> Self {
        Self {
            rates_by_spelling: BUILTIN_RATES
                .iter()
                .map(|&(id, rate)| (spelling_key(id), (id, rate)))
                .collect(),
            omitted_spellings: OMITTED_RATE_CONFLICTS
                .iter()
                .map(|id| spelling_key(id))
                .collect(),
        }
    }

    /// Every model that has a price, in no particular order.
    pub fn priced_models(&self) -> impl Iterator<Item = (&'static str, ModelRate)> + '_ {
        self.rates_by_spelling.values().copied()
    }

    /// The price of a model id as [`PricingCatalog::canonical_model`] returns
    /// it. `.` and `-` are treated alike. `None` for a model without a row;
    /// there is no fallback to a similar model.
    #[must_use]
    pub fn rate(&self, canonical_model: &str) -> Option<ModelRate> {
        self.rates_by_spelling
            .get(&spelling_key(canonical_model))
            .map(|&(_, rate)| rate)
    }

    /// The `model` key of a row for the text an agent wrote in its model
    /// field. The crate documentation states the rule.
    #[must_use]
    pub fn canonical_model(&self, raw: &str) -> String {
        canonical_model_id_with(raw, |dated| {
            let spelling = spelling_key(dated);
            self.rates_by_spelling.contains_key(&spelling)
                || self.omitted_spellings.contains(&spelling)
        })
    }

    #[cfg(test)]
    pub(crate) fn resolve(
        &self,
        canonical_model: &str,
        tokens: TokenCounts,
        reported_cost_micros: Option<u64>,
    ) -> PricingResolution {
        let is_free = crate::model_id::is_free_or_local(canonical_model);
        let rate = if is_free {
            None
        } else {
            self.rate(canonical_model)
        };
        resolve_with(is_free, rate, tokens, 0, reported_cost_micros)
    }
}

pub(crate) fn resolve_with(
    is_free: bool,
    rate: Option<ModelRate>,
    tokens: TokenCounts,
    cache_write_1h: u64,
    reported_cost_micros: Option<u64>,
) -> PricingResolution {
    if is_free {
        return PricingResolution::KnownFree;
    }
    if let Some(rate) = rate {
        return PricingResolution::Priced {
            micros: price_event(tokens, cache_write_1h, rate),
        };
    }
    if let Some(micros) = reported_cost_micros.filter(|&m| m > 0) {
        return PricingResolution::Priced { micros };
    }
    PricingResolution::Unpriced
}

#[cfg(test)]
mod snapshot_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_id::{canonical_model_id, dated_model_id, MAX_MODEL_ID_BYTES, UNKNOWN_MODEL};
    use std::collections::HashSet;

    const SYNTHETIC_MARK: &str = "zzfrog";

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
    fn an_id_next_to_a_table_row_is_never_renamed_or_priced_as_that_row() {
        let catalog = PricingCatalog::builtin();
        let one_of_each = tokens(1_000_000, 1_000_000, 1_000_000, 1_000_000, 0);
        let mut checked = 0usize;
        for &(id, _) in BUILTIN_RATES {
            assert!(!id.contains(SYNTHETIC_MARK), "{id}");
            let neighbours = [
                format!("{id}-{SYNTHETIC_MARK}"),
                format!("{SYNTHETIC_MARK}-{id}"),
                format!("{id}{SYNTHETIC_MARK}"),
                format!("{id}.{SYNTHETIC_MARK}"),
                format!("{id}-9-{SYNTHETIC_MARK}"),
            ];
            for neighbour in neighbours {
                if neighbour.len() > MAX_MODEL_ID_BYTES {
                    continue;
                }
                let canonical = catalog.canonical_model(&neighbour);
                assert_eq!(
                    canonical,
                    canonical_model_id(&neighbour),
                    "the table must not change how {neighbour} is normalized"
                );
                if canonical_model_id(id) == id {
                    assert_eq!(canonical, neighbour);
                }
                assert_eq!(
                    catalog.resolve(&canonical, one_of_each, None),
                    PricingResolution::Unpriced,
                    "{neighbour} has no row of its own and must not borrow the rate of {id}"
                );
                checked += 1;
            }
        }
        assert!(checked >= BUILTIN_RATES.len() * 4);

        let family_guesses = [
            "claude-opus-zzfrog",
            "claude-zzfrog-4-8",
            "gpt-zzfrog",
            "gpt-5-zzfrog-codex",
            "gemini-zzfrog-pro",
            "deepseek-zzfrog",
            "zzfrog",
        ];
        for id in family_guesses {
            assert_eq!(catalog.canonical_model(id), id);
            assert_eq!(
                catalog.resolve(id, one_of_each, None),
                PricingResolution::Unpriced,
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
            ("gpt-5.3-codex-high", "gpt-5.3-codex"),
            ("gpt-5.4:xhigh", "gpt-5.4"),
            ("claude-opus-4-8[1m]", "claude-opus-4-8[1m]"),
            ("z-ai/glm-5:free", "z-ai/glm-5:free"),
            ("ollama/qwen3:32b", "ollama/qwen3:32b"),
            (
                "internal-company-fine-tune-v9",
                "internal-company-fine-tune-v9",
            ),
            ("zzfrog-5.6-sol-20260101-high", "zzfrog-5.6-sol"),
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
    }

    #[test]
    fn a_dated_id_keeps_its_date_only_when_the_table_prices_it_apart_from_its_alias() {
        let catalog = PricingCatalog::builtin();
        let mut dated_rows = 0usize;
        for &(id, rate) in BUILTIN_RATES {
            let alias = canonical_model_id(id);
            if alias == id {
                continue;
            }
            dated_rows += 1;
            assert_ne!(
                catalog.rate(&alias),
                Some(rate),
                "{id} repeats the rate of {alias} and must collapse into it"
            );
            for written in [
                id.to_string(),
                id.to_ascii_uppercase(),
                format!("openai/{id}"),
                format!("{id}-high"),
                dated_model_id(&format!("openrouter/vendor/{id}:thinking")),
            ] {
                assert_eq!(catalog.canonical_model(&written), id, "{written}");
            }
            let mix = tokens(1_000_000, 0, 1_000_000, 1_000_000, 0);
            assert_eq!(priced(&catalog, id, mix), Some(price_tokens(mix, rate)));
        }
        assert!(
            dated_rows > 0,
            "the snapshot has no dated id with its own rate"
        );

        for (written, canonical) in [
            ("gpt-4o-2024-08-06", "gpt-4o"),
            ("gpt-4o-20240806", "gpt-4o"),
            ("claude-opus-4-6-20260205", "claude-opus-4-6"),
            ("zzfrog-2024-05-13", "zzfrog"),
        ] {
            assert_eq!(catalog.canonical_model(written), canonical);
            assert_eq!(
                catalog.canonical_model(&dated_model_id(written)),
                canonical,
                "the date a parser keeps is dropped when the table has no row for it"
            );
            assert_eq!(catalog.rate(written), None, "{written} is not a row");
        }
        for &id in OMITTED_RATE_CONFLICTS {
            assert_eq!(catalog.canonical_model(id), id);
        }
    }

    #[test]
    fn a_router_id_keeps_the_prefix_that_names_the_router() {
        let catalog = PricingCatalog::builtin();
        for (written, canonical) in [
            ("openrouter/auto", "openrouter/auto"),
            ("OpenRouter/Auto", "openrouter/auto"),
            ("openrouter/auto:thinking", "openrouter/auto"),
            ("zzfrog/routers/auto", "zzfrog/routers/auto"),
            ("auto", "auto"),
            ("openrouter/auto-zzfrog", "auto-zzfrog"),
        ] {
            assert_eq!(catalog.canonical_model(written), canonical, "{written}");
            assert_eq!(
                catalog.canonical_model(canonical),
                canonical,
                "canonicalization of {written} must be idempotent"
            );
            assert_eq!(dated_model_id(written), canonical, "{written}");
            assert_eq!(
                catalog.resolve(canonical, tokens(1, 1, 1, 1, 1), None),
                PricingResolution::Unpriced,
                "{written}"
            );
        }
    }

    #[test]
    fn an_id_the_table_does_not_list_is_neither_free_nor_priced_as_the_row_it_resembles() {
        let catalog = PricingCatalog::builtin();
        for (written, canonical, resembles) in [
            ("opencode/kimi-k2.5-free", "kimi-k2.5-free", "kimi-k2.5"),
            (
                "opencode/minimax-m2.1-free",
                "minimax-m2.1-free",
                "minimax-m2.1",
            ),
            ("opencode/grok-code", "grok-code", "grok-code-fast-1"),
        ] {
            assert!(catalog.rate(resembles).is_some(), "{resembles} is a row");
            assert_eq!(catalog.canonical_model(written), canonical);
            assert_eq!(
                catalog.resolve(canonical, tokens(1, 1, 1, 1, 1), None),
                PricingResolution::Unpriced,
                "{written}"
            );
        }
        assert_eq!(
            catalog.resolve("z-ai/glm-5:free", tokens(1, 1, 1, 1, 1), None),
            PricingResolution::KnownFree
        );
    }

    #[test]
    fn canonical_id_keeps_the_spelling_it_was_written_in_and_both_spellings_share_a_rate() {
        let catalog = PricingCatalog::builtin();
        for &(id, rate) in BUILTIN_RATES {
            let dashed = id.replace('.', "-");
            assert_eq!(
                catalog.canonical_model(&dashed),
                dashed,
                "a rollup key must not change when the table is regenerated"
            );
            assert_eq!(catalog.rate(&dashed), Some(rate), "{dashed}");
            assert_eq!(catalog.rate(id), Some(rate), "{id}");
        }
        for (written, table_spelling) in [
            ("zzfrog-4.6", "zzfrog-4-6"),
            ("zzfrog-4-6", "zzfrog-4.6"),
            ("gpt-5-4", "gpt-5.4"),
            ("claude-opus-4.6", "claude-opus-4-6"),
        ] {
            assert_eq!(catalog.canonical_model(written), written);
            assert_ne!(catalog.canonical_model(written), table_spelling);
            assert_eq!(catalog.rate(written), catalog.rate(table_spelling));
        }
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
    fn a_rate_prices_each_bucket_and_bills_reasoning_as_output() {
        let rate = ModelRate::micros(3_000_000, 3_750_000, 300_000, 15_000_000);
        assert_eq!(
            price_tokens(tokens(1_000_000, 200_000, 3_000_000, 100_000, 50_000), rate),
            3_000_000 + 750_000 + 900_000 + 2_250_000
        );
        assert_eq!(price_tokens(tokens(1, 0, 0, 0, 0), rate), 3);
        assert_eq!(price_tokens(tokens(0, 0, 1, 0, 0), rate), 0);
        assert_eq!(price_tokens(tokens(0, 0, 2, 0, 0), rate), 1);

        let with_one_hour = rate.with_cache_write_1h(6_000_000);
        let writes = tokens(0, 1_000_000, 0, 0, 0);
        assert_eq!(price_event(writes, 0, with_one_hour), 3_750_000);
        assert_eq!(
            price_event(writes, 600_000, with_one_hour),
            1_500_000 + 3_600_000
        );
        assert_eq!(price_event(writes, 1_000_000, with_one_hour), 6_000_000);
        assert_eq!(
            price_event(writes, u64::MAX, with_one_hour),
            6_000_000,
            "one-hour writes are part of cache_write and never more than it"
        );
        assert_eq!(
            price_event(writes, 600_000, rate),
            3_750_000,
            "a rate without a one-hour price charges the five-minute price"
        );

        let catalog = PricingCatalog::builtin();
        let mix = tokens(1_000_000, 200_000, 3_000_000, 100_000, 50_000);
        for &(id, rate) in BUILTIN_RATES {
            assert_eq!(
                priced(&catalog, id, mix),
                Some(price_tokens(mix, rate)),
                "{id}"
            );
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
            catalog.resolve("zzfrog-v4-pro", mix, Some(1_234)),
            PricingResolution::Priced { micros: 1_234 }
        );
        assert_eq!(
            catalog.resolve("zzfrog-v4-pro", mix, Some(0)),
            PricingResolution::Unpriced
        );
    }

    #[test]
    fn table_rows_are_canonical_unambiguous_and_plausible() {
        let catalog = PricingCatalog::builtin();
        assert!(BUILTIN_RATES.len() >= 100, "{}", BUILTIN_RATES.len());
        assert!(
            BUILTIN_RATES.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "rows are sorted by id and no id repeats"
        );
        let spellings: HashSet<String> = BUILTIN_RATES
            .iter()
            .map(|&(id, _)| spelling_key(id))
            .collect();
        assert_eq!(
            spellings.len(),
            BUILTIN_RATES.len(),
            "two rows must not differ only in `.` versus `-`"
        );
        assert_eq!(catalog.priced_models().count(), BUILTIN_RATES.len());

        for &(id, rate) in BUILTIN_RATES {
            assert_eq!(
                catalog.canonical_model(id),
                id,
                "a table id is a fixpoint of normalization"
            );
            assert_eq!(catalog.rate(id), Some(rate));
            assert!(
                rate.input_micros_per_1m > 0 || rate.output_micros_per_1m > 0,
                "{id} is all zero"
            );
            assert!(
                rate.cache_read_micros_per_1m <= rate.input_micros_per_1m
                    || rate.input_micros_per_1m == 0,
                "{id}: a cache read costs more than fresh input"
            );
            assert!(
                (rate.cache_read_micros_per_1m > 0 && rate.cache_write_micros_per_1m > 0)
                    || rate.input_micros_per_1m == 0,
                "{id}: a missing cache rate falls back to the input rate"
            );
            assert!(
                rate.cache_write_1h_micros_per_1m >= rate.cache_write_micros_per_1m,
                "{id}: a one-hour cache write costs less than a five-minute one"
            );
            assert!(
                rate.output_micros_per_1m <= 1_000_000_000
                    && rate.input_micros_per_1m <= 1_000_000_000,
                "{id}: more than 1000 USD per million tokens"
            );
        }
        for &id in OMITTED_RATE_CONFLICTS {
            assert_eq!(catalog.canonical_model(id), id);
            assert_eq!(catalog.rate(id), None, "{id}");
        }
    }
}
