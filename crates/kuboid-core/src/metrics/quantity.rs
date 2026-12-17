//! Kubernetes resource quantities: the one parser, and the short forms shown in cells.
//!
//! A quantity is a decimal number with an optional decimal exponent (`2e-3`) or one suffix:
//! `n u m` (10⁻⁹, 10⁻⁶, 10⁻³), `k M G T P E` (powers of 1000) or `Ki Mi Gi Ti Pi Ei` (powers of
//! 1024). [`parse_cpu`] and [`parse_memory`] are exact (integer arithmetic, rounded up like
//! the API server does, saturating); [`parse_f64`] is the loose form the capacity table uses.

/// A quantity taken apart: sign, digits, where the decimal point was, and the scale.
struct Parts<'a> {
    negative: bool,
    /// Digits before the decimal point.
    whole: &'a str,
    /// Digits after it.
    fraction: &'a str,
    /// Power of ten from an exponent or a decimal suffix.
    exponent: i32,
    /// Multiplier of a binary suffix (1 when there is none).
    binary: u64,
}

fn split(text: &str) -> Option<Parts<'_>> {
    let text = text.trim();
    let (negative, rest) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let whole_len = digits(rest);
    let (whole, mut rest) = rest.split_at(whole_len);
    let mut fraction = "";
    if let Some(after) = rest.strip_prefix('.') {
        let len = digits(after);
        fraction = &after[..len];
        rest = &after[len..];
    }
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    // `E` is exa unless a number follows it: `1E3` is 1000, `1E` is 10^18, `1Ei` is 2^60.
    if let Some(after) = rest.strip_prefix(['e', 'E']) {
        let (sign, number) = match after.as_bytes().first() {
            Some(b'-') => (-1, &after[1..]),
            Some(b'+') => (1, &after[1..]),
            _ => (1, after),
        };
        if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) {
            // An exponent beyond this is zero or saturated whatever the digits are.
            let exponent = number.parse::<i32>().unwrap_or(10_000).min(10_000) * sign;
            return Some(Parts { negative, whole, fraction, exponent, binary: 1 });
        }
    }
    let (exponent, binary) = match rest {
        "" => (0, 1),
        "n" => (-9, 1),
        "u" => (-6, 1),
        "m" => (-3, 1),
        "k" => (3, 1),
        "M" => (6, 1),
        "G" => (9, 1),
        "T" => (12, 1),
        "P" => (15, 1),
        "E" => (18, 1),
        "Ki" => (0, 1 << 10),
        "Mi" => (0, 1 << 20),
        "Gi" => (0, 1 << 30),
        "Ti" => (0, 1 << 40),
        "Pi" => (0, 1 << 50),
        "Ei" => (0, 1 << 60),
        _ => return None,
    };
    Some(Parts { negative, whole, fraction, exponent, binary })
}

/// The quantity times `10^shift`, rounded up, saturating at `u64::MAX`. `None` when the text
/// is not a quantity or is negative.
fn scaled(text: &str, shift: i32) -> Option<u64> {
    let parts = split(text)?;
    let mut mantissa: u128 = 0;
    let mut saturated = false;
    for digit in parts.whole.bytes().chain(parts.fraction.bytes()) {
        match mantissa.checked_mul(10).and_then(|m| m.checked_add(u128::from(digit - b'0'))) {
            Some(next) => mantissa = next,
            None => saturated = true,
        }
    }
    if parts.negative {
        // "-0" is zero; anything below is not a usage or a budget.
        return (mantissa == 0 && !saturated).then_some(0);
    }
    if mantissa == 0 && !saturated {
        return Some(0);
    }
    let exponent = i64::from(parts.exponent) + i64::from(shift) - parts.fraction.len() as i64;
    if saturated {
        // More than 38 significant digits: only a large negative exponent could bring that
        // back into range, and nothing a cluster reports looks like that.
        return Some(u64::MAX);
    }
    let mut value = mantissa.saturating_mul(u128::from(parts.binary));
    if exponent >= 0 {
        for _ in 0..exponent.min(40) {
            value = value.saturating_mul(10);
        }
    } else {
        let mut divisor: u128 = 1;
        for _ in 0..(-exponent).min(39) {
            divisor = divisor.saturating_mul(10);
        }
        value = value.div_ceil(divisor);
    }
    Some(u64::try_from(value).unwrap_or(u64::MAX))
}

/// CPU in nanocores: `1532011n`, `250m`, `0.5`, `2`, `2e-3`.
pub fn parse_cpu(text: &str) -> Option<u64> {
    scaled(text, 9)
}

/// Memory in bytes: `14388Ki`, `1.5Gi`, `128M`, `1000`, `1500m` (millibytes, rounded up).
pub fn parse_memory(text: &str) -> Option<u64> {
    scaled(text, 0)
}

/// A quantity as a plain number (`64291740Ki` → bytes, `1500m` → 1.5, `-1` → -1.0): what the
/// capacity table of the node page reads, where the resource may be anything.
pub fn parse_f64(text: &str) -> Option<f64> {
    let parts = split(text)?;
    let digits = if parts.fraction.is_empty() {
        parts.whole.to_owned()
    } else {
        format!("{}.{}", if parts.whole.is_empty() { "0" } else { parts.whole }, parts.fraction)
    };
    let number: f64 = digits.parse().ok()?;
    let value = if parts.binary > 1 {
        number * parts.binary as f64
    } else if parts.exponent < 0 {
        // Dividing by a power of ten is exact where multiplying by its inverse is not.
        number / 10f64.powi(-parts.exponent)
    } else {
        number * 10f64.powi(parts.exponent)
    };
    Some(if parts.negative { -value } else { value })
}

fn trimmed(value: f64, decimals: usize) -> String {
    let text = format!("{value:.decimals$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
}

/// `850m` below one core, else cores: `1.25`, `12.5`, `128`.
pub fn format_cpu(nanos: u64) -> String {
    const MILLI: u64 = 1_000_000;
    if nanos == 0 {
        return "0".to_owned();
    }
    let millis = ((nanos + MILLI / 2) / MILLI).max(1);
    if millis < 1000 {
        return format!("{millis}m");
    }
    let cores = nanos as f64 / 1e9;
    if cores < 9.995 {
        trimmed(cores, 2)
    } else if cores < 99.95 {
        trimmed(cores, 1)
    } else {
        format!("{cores:.0}")
    }
}

/// `512Mi`, `1.5Gi`: binary units, whole numbers below a gibibyte.
pub fn format_memory(bytes: u64) -> String {
    const KI: u64 = 1 << 10;
    const MI: u64 = 1 << 20;
    const GI: u64 = 1 << 30;
    const TI: u64 = 1 << 40;
    let rounded = |unit: u64| (bytes + unit / 2) / unit;
    let fractional = |unit: u64, suffix: &str| {
        let value = bytes as f64 / unit as f64;
        if value < 99.95 { format!("{}{suffix}", trimmed(value, 1)) } else { format!("{value:.0}{suffix}") }
    };
    if bytes < KI {
        bytes.to_string()
    } else if rounded(KI) < 1024 {
        format!("{}Ki", rounded(KI))
    } else if rounded(MI) < 1024 {
        format!("{}Mi", rounded(MI))
    } else if bytes as f64 / (GI as f64) < 1023.5 {
        fractional(GI, "Gi")
    } else {
        fractional(TI, "Ti")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_suffixes_decimals_and_exponents() {
        let cases = [
            ("1532011n", 1_532_011),
            ("250u", 250_000),
            ("100m", 100_000_000),
            ("1", 1_000_000_000),
            ("0.5", 500_000_000),
            (".5", 500_000_000),
            ("2.", 2_000_000_000),
            ("2e-3", 2_000_000),
            ("2E3", 2_000_000_000_000),
            ("1.5e0", 1_500_000_000),
            ("+3", 3_000_000_000),
            (" 16 ", 16_000_000_000),
            ("0", 0),
            ("-0", 0),
            ("1k", 1_000_000_000_000),
            ("0.5n", 1),
            ("1Ki", 1_024_000_000_000),
        ];
        for (text, nanos) in cases {
            assert_eq!(parse_cpu(text), Some(nanos), "{text}");
        }
    }

    #[test]
    fn memory_suffixes_and_millibytes() {
        let cases = [
            ("14388Ki", 14_388 * 1024),
            ("128Mi", 128 << 20),
            ("1.5Gi", 3 << 29),
            ("2Ti", 2 << 40),
            ("1Pi", 1 << 50),
            ("1Ei", 1 << 60),
            ("1k", 1_000),
            ("128M", 128_000_000),
            ("1G", 1_000_000_000),
            ("1T", 1_000_000_000_000),
            ("1P", 1_000_000_000_000_000),
            ("1E", 1_000_000_000_000_000_000),
            ("1000", 1_000),
            ("1500m", 2),
            ("1m", 1),
            ("1e3", 1_000),
            ("1.5e9", 1_500_000_000),
            ("64291740Ki", 64_291_740 * 1024),
        ];
        for (text, bytes) in cases {
            assert_eq!(parse_memory(text), Some(bytes), "{text}");
        }
    }

    #[test]
    fn garbage_negative_and_overflow() {
        for text in ["", " ", "many", "5Xi", "1.2.3", "m", "-1", "-250m", "1 Gi", "1e", "1e+", "0x10", "1mi", "NaN"] {
            assert_eq!((parse_cpu(text), parse_memory(text)), (None, None), "{text:?}");
        }
        // `1e` and `1e+` are not exponents, and `e` is not a suffix.
        assert_eq!(parse_memory("1E"), Some(1_000_000_000_000_000_000));
        assert_eq!(parse_memory("99999999999999999999999999"), Some(u64::MAX));
        assert_eq!(parse_memory("16Ei"), Some(u64::MAX));
        assert_eq!(parse_memory("1e30"), Some(u64::MAX));
        assert_eq!(parse_memory("1e9999999999"), Some(u64::MAX));
        assert_eq!(parse_cpu("18446744073709551616"), Some(u64::MAX));
        assert_eq!(parse_cpu(&"9".repeat(60)), Some(u64::MAX));
        assert_eq!(parse_cpu("1e-30"), Some(1), "rounded up, like the API server");
        assert_eq!(parse_cpu("0e-30"), Some(0));
    }

    #[test]
    fn loose_numbers_for_the_capacity_table() {
        assert_eq!(parse_f64("64291740Ki"), Some(64_291_740.0 * 1024.0));
        assert_eq!(parse_f64("32Gi"), Some(32.0 * 1024.0 * 1024.0 * 1024.0));
        assert_eq!(parse_f64("7910m"), Some(7.91));
        assert_eq!(parse_f64("95551679124"), Some(95_551_679_124.0));
        assert_eq!(parse_f64("1.5G"), Some(1.5e9));
        assert_eq!(parse_f64(" 110 "), Some(110.0));
        assert_eq!(parse_f64("-2"), Some(-2.0));
        assert_eq!(parse_f64("2e3"), Some(2000.0));
        assert_eq!((parse_f64("many"), parse_f64(""), parse_f64("5Xi")), (None, None, None));
    }

    #[test]
    fn formatting() {
        let cpu = [
            (0, "0"),
            (1, "1m"),
            (400_000, "1m"),
            (850_000_000, "850m"),
            (999_400_000, "999m"),
            (999_600_000, "1"),
            (1_000_000_000, "1"),
            (1_250_000_000, "1.25"),
            (1_500_000_000, "1.5"),
            (12_500_000_000, "12.5"),
            (128_000_000_000, "128"),
        ];
        for (nanos, text) in cpu {
            assert_eq!(format_cpu(nanos), text, "{nanos}");
        }
        let memory = [
            (0, "0"),
            (512, "512"),
            (14_388 * 1024, "14Mi"),
            (100 * 1024, "100Ki"),
            (512 << 20, "512Mi"),
            ((1 << 30) - 1, "1Gi"),
            (3 << 29, "1.5Gi"),
            (1_288_490_189, "1.2Gi"),
            (64 << 30, "64Gi"),
            (200 << 30, "200Gi"),
            (3 << 40, "3Ti"),
        ];
        for (bytes, text) in memory {
            assert_eq!(format_memory(bytes), text, "{bytes}");
        }
    }

    #[test]
    fn formatted_values_parse_back_close_to_the_original() {
        for nanos in [1_000_000u64, 37_000_000, 850_000_000, 1_250_000_000, 12_500_000_000, 128_000_000_000] {
            let back = parse_cpu(&format_cpu(nanos)).expect("a formatted value is a quantity");
            assert!(back.abs_diff(nanos) * 100 <= nanos, "{nanos} -> {} -> {back}", format_cpu(nanos));
        }
        for bytes in [2048u64, 14_388 * 1024, 512 << 20, 3 << 29, 64 << 30, 3 << 40] {
            let back = parse_memory(&format_memory(bytes)).expect("a formatted value is a quantity");
            assert!(back.abs_diff(bytes) * 20 <= bytes, "{bytes} -> {} -> {back}", format_memory(bytes));
        }
    }
}
