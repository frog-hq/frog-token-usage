pub const UNKNOWN_MODEL: &str = "unknown";
pub const MAX_MODEL_ID_BYTES: usize = 64;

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

#[must_use]
pub fn canonical_model_id(raw: &str) -> String {
    canonical_model_id_with(raw, |_| false)
}

#[must_use]
pub fn dated_model_id(raw: &str) -> String {
    canonical_model_id_with(raw, |_| true)
}

#[must_use]
pub fn canonical_model_id_with(raw: &str, keeps_date: impl Fn(&str) -> bool) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if !is_model_id(&lower) {
        return UNKNOWN_MODEL.to_string();
    }
    if is_free_or_local(&lower) {
        return lower;
    }
    let normalized = normalize_model_id_with(&lower, keeps_date);
    if normalized.is_empty() {
        return UNKNOWN_MODEL.to_string();
    }
    normalized
}

fn is_model_id_byte(b: u8) -> bool {
    b.is_ascii_lowercase()
        || b.is_ascii_digit()
        || matches!(
            b,
            b'.' | b'_' | b':' | b'/' | b'@' | b'[' | b']' | b'+' | b'-'
        )
}

#[must_use]
pub fn is_model_id(lower: &str) -> bool {
    !lower.is_empty()
        && lower.len() <= MAX_MODEL_ID_BYTES
        && lower.bytes().all(is_model_id_byte)
        && !lower.starts_with(['/', '.'])
        && !lower.contains("//")
}

#[must_use]
pub fn is_free_or_local(lower: &str) -> bool {
    lower.ends_with(":free")
        || lower.starts_with("ollama/")
        || lower.starts_with("lmstudio/")
        || lower.starts_with("local/")
}

#[must_use]
pub fn spelling_key(id: &str) -> String {
    id.replace('.', "-")
}

#[must_use]
pub fn normalize_model_id(lower: &str) -> String {
    normalize_model_id_with(lower, |_| false)
}

#[must_use]
pub fn normalize_model_id_with(lower: &str, keeps_date: impl Fn(&str) -> bool) -> String {
    let mut current = lower.to_string();
    loop {
        let next = normalize_model_id_once(&current, &keeps_date);
        if next == current {
            return current;
        }
        current = next;
    }
}

fn normalize_model_id_once(id: &str, keeps_date: &impl Fn(&str) -> bool) -> String {
    let without_provider = id.rsplit('/').next().unwrap_or(id);
    let without_version_pin = without_provider
        .split('@')
        .next()
        .unwrap_or(without_provider);
    let mut stem = without_version_pin;
    for suffix in SUFFIXES_WITHOUT_PRICE_EFFECT {
        stem = stem.trim_end_matches(suffix);
    }
    let undated = strip_trailing_date(stem);
    if undated != stem && keeps_date(stem) {
        stem.to_string()
    } else {
        undated
    }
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
