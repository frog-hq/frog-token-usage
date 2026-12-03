use crate::model::TokenCounts;
use std::collections::HashMap;

pub const PRICING_SNAPSHOT_DATE: &str = "2026-12-01";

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
}

const BUILTIN_RATES: &[(&str, ModelRate)] = &[
    ("claude-opus-4-6", ModelRate::usd(15.0, 18.75, 1.50, 75.0)),
    ("claude-opus-4-5", ModelRate::usd(15.0, 18.75, 1.50, 75.0)),
    ("claude-opus-4-1", ModelRate::usd(15.0, 18.75, 1.50, 75.0)),
    ("claude-opus-4", ModelRate::usd(15.0, 18.75, 1.50, 75.0)),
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

impl PricingCatalog {
    #[must_use]
    pub fn builtin() -> Self {
        let mut rates = HashMap::with_capacity(BUILTIN_RATES.len());
        for &(k, v) in BUILTIN_RATES {
            rates.insert(k, v);
        }
        Self { rates }
    }

    #[must_use]
    pub fn canonical_model(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return "unknown".to_string();
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.ends_with(":free")
            || lower.starts_with("ollama/")
            || lower.starts_with("lmstudio/")
            || lower.starts_with("local/")
        {
            return lower;
        }

        let stripped = lower
            .rsplit('/')
            .next()
            .unwrap_or(&lower)
            .split('@')
            .next()
            .unwrap_or(&lower)
            .trim_end_matches(":thinking")
            .trim_end_matches("-thinking")
            .trim_end_matches(":xhigh")
            .trim_end_matches(":high")
            .trim_end_matches(":medium")
            .trim_end_matches(":low")
            .trim_end_matches("-xhigh")
            .trim_end_matches("-high")
            .trim_end_matches("-medium")
            .trim_end_matches("-low")
            .trim()
            .replace(' ', "-");

        let without_date = strip_trailing_date(&stripped);
        if self.rates.contains_key(without_date.as_str()) {
            return without_date;
        }

        if let Some(mapped) = family_alias(&without_date) {
            return mapped.to_string();
        }

        without_date
    }

    #[must_use]
    pub fn resolve(
        &self,
        canonical_model: &str,
        tokens: TokenCounts,
        reported_cost_micros: Option<u64>,
    ) -> PricingResolution {
        if canonical_model.ends_with(":free")
            || canonical_model.starts_with("ollama/")
            || canonical_model.starts_with("lmstudio/")
            || canonical_model.starts_with("local/")
        {
            return PricingResolution::KnownFree;
        }
        if let Some(&rate) = self.rates.get(canonical_model) {
            return PricingResolution::Priced {
                micros: price_tokens(tokens, rate),
            };
        }
        if let Some(mapped) = family_alias(canonical_model) {
            if let Some(&rate) = self.rates.get(mapped) {
                return PricingResolution::Priced {
                    micros: price_tokens(tokens, rate),
                };
            }
        }
        if let Some(micros) = reported_cost_micros.filter(|&m| m > 0) {
            return PricingResolution::Priced { micros };
        }
        PricingResolution::Unpriced
    }
}

fn strip_trailing_date(s: &str) -> String {
    let parts: Vec<&str> = s.split('-').collect();
    if let Some(&last) = parts.last() {
        if last.len() == 8 && last.bytes().all(|b| b.is_ascii_digit()) && parts.len() >= 2 {
            return parts[..parts.len() - 1].join("-");
        }
    }
    if parts.len() >= 4 {
        let n = parts.len();
        if parts[n - 3].len() == 4
            && parts[n - 3].bytes().all(|b| b.is_ascii_digit())
            && parts[n - 2].len() == 2
            && parts[n - 2].bytes().all(|b| b.is_ascii_digit())
            && parts[n - 1].len() == 2
            && parts[n - 1].bytes().all(|b| b.is_ascii_digit())
        {
            return parts[..n - 3].join("-");
        }
    }
    s.to_string()
}

fn family_alias(s: &str) -> Option<&'static str> {
    if s.starts_with("claude-opus-4-6") || s.starts_with("claude-4-6-opus") {
        Some("claude-opus-4-6")
    } else if s.starts_with("claude-opus-4-5") || s.starts_with("claude-4-5-opus") {
        Some("claude-opus-4-5")
    } else if s.starts_with("claude-opus-4") {
        Some("claude-opus-4")
    } else if s.starts_with("claude-sonnet-4-6") || s.starts_with("claude-4-6-sonnet") {
        Some("claude-sonnet-4-6")
    } else if s.starts_with("claude-sonnet-4-5") || s.starts_with("claude-4-5-sonnet") {
        Some("claude-sonnet-4-5")
    } else if s.starts_with("claude-sonnet-4") {
        Some("claude-sonnet-4")
    } else if s.starts_with("claude-3-7-sonnet") {
        Some("claude-3-7-sonnet")
    } else if s.starts_with("claude-3-5-sonnet") {
        Some("claude-3-5-sonnet")
    } else if s.starts_with("claude-haiku-4-5") || s.starts_with("claude-4-5-haiku") {
        Some("claude-haiku-4-5")
    } else if s.starts_with("gpt-5.4-pro") {
        Some("gpt-5.4-pro")
    } else if s.starts_with("gpt-5.4-mini") {
        Some("gpt-5.4-mini")
    } else if s.starts_with("gpt-5.4") {
        Some("gpt-5.4")
    } else if s.starts_with("gpt-5.3-codex") {
        Some("gpt-5.3-codex")
    } else if s.starts_with("gpt-5.2-codex") {
        Some("gpt-5.2-codex")
    } else if s.starts_with("gpt-5.2") {
        Some("gpt-5.2")
    } else if s.starts_with("gpt-5.1-codex-mini") {
        Some("gpt-5.1-codex-mini")
    } else if s.starts_with("gpt-5.1-codex") {
        Some("gpt-5.1-codex")
    } else if s.starts_with("gpt-5.1") {
        Some("gpt-5.1")
    } else if s.starts_with("gpt-5-codex") {
        Some("gpt-5-codex")
    } else if s.starts_with("gpt-5-mini") {
        Some("gpt-5-mini")
    } else if s.starts_with("gpt-5-nano") {
        Some("gpt-5-nano")
    } else if s.starts_with("gpt-5") {
        Some("gpt-5")
    } else if s.starts_with("gemini-3") || s.starts_with("gemini-3.") {
        if s.contains("flash-lite") || s.contains("lite") {
            Some("gemini-3-flash-lite")
        } else if s.contains("flash") {
            Some("gemini-3-flash")
        } else {
            Some("gemini-3-pro")
        }
    } else if s.starts_with("gemini-2.5") {
        if s.contains("lite") {
            Some("gemini-2.5-flash-lite")
        } else if s.contains("flash") {
            Some("gemini-2.5-flash")
        } else {
            Some("gemini-2.5-pro")
        }
    } else if s.starts_with("deepseek-v3.2") || s.starts_with("deepseek-v3-2") {
        Some("deepseek-v3.2")
    } else if s.starts_with("deepseek-r1") || s.starts_with("deepseek-reasoner") {
        Some("deepseek-reasoner")
    } else if s.starts_with("deepseek") {
        Some("deepseek-chat")
    } else if s.starts_with("kimi-k2.5") {
        Some("kimi-k2.5")
    } else if s.starts_with("kimi-k2") {
        Some("kimi-k2")
    } else if s.starts_with("qwen3-coder-plus") {
        Some("qwen3-coder-plus")
    } else if s.starts_with("qwen3-coder") {
        Some("qwen3-coder")
    } else if s.starts_with("minimax-m2") || s.starts_with("m2.5") {
        Some("minimax-m2.5")
    } else if s.starts_with("glm-5") {
        Some("glm-5")
    } else if s.starts_with("glm-4") {
        Some("glm-4.7")
    } else {
        None
    }
}
