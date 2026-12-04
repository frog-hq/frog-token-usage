const MICROS_PER_MILLION_TOKENS_EXPONENT: i64 = 12;
const MAX_DIGITS: usize = 30;

pub fn usd_per_token_to_micros_per_million(text: &str) -> Result<u64, String> {
    let fail = || format!("`{text}` is not a non-negative JSON number");
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => {
            let exponent = text[at + 1..].parse::<i64>().map_err(|_| fail())?;
            (&text[..at], exponent)
        }
        None => (text, 0),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
        Some(_) => return Err(fail()),
        None => (mantissa, ""),
    };
    let all_digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() || !all_digits(whole) || !all_digits(fraction) {
        return Err(fail());
    }
    let digits = format!("{whole}{fraction}");
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Ok(0);
    }
    if digits.len() > MAX_DIGITS {
        return Err(format!("`{text}` has more than {MAX_DIGITS} digits"));
    }
    let value = digits.parse::<u128>().map_err(|_| fail())?;
    let fraction_len = i64::try_from(fraction.len()).map_err(|_| fail())?;
    let shift = exponent
        .checked_sub(fraction_len)
        .and_then(|e| e.checked_add(MICROS_PER_MILLION_TOKENS_EXPONENT))
        .ok_or_else(fail)?;
    let scaled = if shift >= 0 {
        let factor = power_of_ten(shift).ok_or_else(|| format!("`{text}` is out of range"))?;
        value
            .checked_mul(factor)
            .ok_or_else(|| format!("`{text}` is out of range"))?
    } else {
        match power_of_ten(-shift) {
            Some(divisor) => {
                let quotient = value / divisor;
                let remainder = value % divisor;
                if remainder * 2 >= divisor {
                    quotient + 1
                } else {
                    quotient
                }
            }
            None => 0,
        }
    };
    u64::try_from(scaled).map_err(|_| format!("`{text}` is out of range"))
}

fn power_of_ten(exponent: i64) -> Option<u128> {
    let exponent = u32::try_from(exponent).ok()?;
    10u128.checked_pow(exponent)
}

#[cfg(test)]
mod tests {
    use super::usd_per_token_to_micros_per_million as convert;

    #[test]
    fn litellm_number_spellings_convert_without_float_rounding() {
        let cases = [
            ("3e-06", 3_000_000),
            ("1.25e-07", 125_000),
            ("1.5e-05", 15_000_000),
            ("0.0000025", 2_500_000),
            ("4.4e-08", 44_000),
            ("6e-09", 6_000),
            ("1.875e-06", 1_875_000),
            ("2.19e-06", 2_190_000),
            ("0.00018", 180_000_000),
            ("1E-6", 1_000_000),
            ("1e-06", 1_000_000),
            ("1.0e-6", 1_000_000),
            ("0", 0),
            ("0.0", 0),
            ("0e0", 0),
            ("1", 1_000_000_000_000),
            ("1e-12", 1),
            ("4e-13", 0),
            ("5e-13", 1),
            ("1.4999e-12", 1),
            ("1.5e-12", 2),
            ("1e-40", 0),
            ("1e-60", 0),
        ];
        for (text, micros) in cases {
            assert_eq!(convert(text), Ok(micros), "{text}");
        }
        assert_eq!(
            convert("0.1").map(|m| m + convert("0.2").unwrap_or(0)),
            convert("0.3"),
            "0.1 + 0.2 equals 0.3 in micros; binary floats would disagree"
        );
    }

    #[test]
    fn text_that_is_not_a_plain_non_negative_number_is_rejected() {
        for text in [
            "", "-1e-06", "+1", "1e", "e5", ".5", "5.", "1.2.3", "0x10", "NaN", "1e400", " 1",
            "1 ", "\"1\"", "null",
        ] {
            assert!(convert(text).is_err(), "{text:?}");
        }
    }
}
