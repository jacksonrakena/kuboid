// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! Nanosecond timestamps for log lines: the RFC 3339 prefix the kubelet writes in front of
//! every line with `timestamps=true`, and the formats the UI shows.

const DAY: i64 = 86_400;
pub(crate) const NANOS: i64 = 1_000_000_000;

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let (era, yoe) = (year.div_euclid(400), year.rem_euclid(400));
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `(year, month, day)` of a day number (inverse of [`days_from_civil`]).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

#[inline]
fn two(b: &[u8], at: usize) -> Option<i64> {
    let (hi, lo) = (b[at].wrapping_sub(b'0'), b[at + 1].wrapping_sub(b'0'));
    (hi < 10 && lo < 10).then(|| i64::from(hi) * 10 + i64::from(lo))
}

/// Parses an RFC 3339 timestamp at the start of `line`: `2026-12-16T01:02:03.123456789Z`, with
/// zero to nine (or more, truncated) fractional digits and `Z` or a `±hh:mm` offset.
///
/// Returns unix nanoseconds and the number of bytes the timestamp occupies. Years outside
/// 1970..=2200 are refused, which keeps the result well inside an `i64`.
pub fn parse_timestamp_prefix(b: &[u8]) -> Option<(i64, usize)> {
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year = two(b, 0)? * 100 + two(b, 2)?;
    let (month, day) = (two(b, 5)?, two(b, 8)?);
    let (hour, minute, second) = (two(b, 11)?, two(b, 14)?, two(b, 17)?);
    if !(1970..=2200).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut at = 19;
    let mut nanos = 0i64;
    if b[at] == b'.' {
        at += 1;
        let start = at;
        let mut scale = 100_000_000i64;
        while let Some(digit) = b.get(at).map(|c| c.wrapping_sub(b'0')).filter(|d| *d < 10) {
            nanos += i64::from(digit) * scale;
            scale /= 10;
            at += 1;
        }
        if at == start {
            return None;
        }
    }
    let offset = match *b.get(at)? {
        b'Z' => {
            at += 1;
            0
        }
        sign @ (b'+' | b'-') => {
            if b.len() < at + 6 || b[at + 3] != b':' {
                return None;
            }
            let (h, m) = (two(b, at + 1)?, two(b, at + 4)?);
            if h > 23 || m > 59 {
                return None;
            }
            at += 6;
            let secs = h * 3600 + m * 60;
            if sign == b'-' { -secs } else { secs }
        }
        _ => return None,
    };
    let secs = days_from_civil(year, month, day) * DAY + hour * 3600 + minute * 60 + second - offset;
    Some((secs * NANOS + nanos, at))
}

/// How [`format_timestamp`] writes a line's timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimestampStyle {
    /// `2026-12-16T01:02:03.123456789Z`, what `kubectl logs --timestamps` prints.
    Rfc3339Nanos,
    /// `2026-12-16T01:02:03.123Z`.
    Rfc3339Millis,
    /// `2026-12-16 01:02:03.123` on a clock `utc_offset_secs` ahead of UTC.
    DateTime { utc_offset_secs: i32 },
    /// `01:02:03.123` on a clock `utc_offset_secs` ahead of UTC.
    Time { utc_offset_secs: i32 },
}

/// Appends `unix_nanos` in `style` to `out`.
pub fn write_timestamp(out: &mut String, unix_nanos: i64, style: TimestampStyle) {
    use std::fmt::Write as _;
    let offset = match style {
        TimestampStyle::DateTime { utc_offset_secs } | TimestampStyle::Time { utc_offset_secs } => {
            i64::from(utc_offset_secs)
        }
        _ => 0,
    };
    let (secs, nanos) = (unix_nanos.div_euclid(NANOS) + offset, unix_nanos.rem_euclid(NANOS));
    let (days, second_of_day) = (secs.div_euclid(DAY), secs.rem_euclid(DAY));
    let (hour, minute, second) = (second_of_day / 3600, second_of_day / 60 % 60, second_of_day % 60);
    let millis = nanos / 1_000_000;
    // Writing to a String cannot fail.
    let _ = match style {
        TimestampStyle::Time { .. } => write!(out, "{hour:02}:{minute:02}:{second:02}.{millis:03}"),
        TimestampStyle::DateTime { .. } => {
            let (y, m, d) = civil_from_days(days);
            write!(out, "{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}.{millis:03}")
        }
        TimestampStyle::Rfc3339Millis => {
            let (y, m, d) = civil_from_days(days);
            write!(out, "{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
        }
        TimestampStyle::Rfc3339Nanos => {
            let (y, m, d) = civil_from_days(days);
            write!(out, "{y:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09}Z")
        }
    };
}

/// `unix_nanos` formatted in `style`.
pub fn format_timestamp(unix_nanos: i64, style: TimestampStyle) -> String {
    let mut out = String::with_capacity(30);
    write_timestamp(&mut out, unix_nanos, style);
    out
}

/// `2026-12-16T01:02:03Z` for the second `unix_nanos` falls in: the form `sinceTime` takes.
pub(crate) fn rfc3339_seconds(unix_nanos: i64) -> String {
    let mut text = format_timestamp(unix_nanos.div_euclid(NANOS) * NANOS, TimestampStyle::Rfc3339Millis);
    // Drop the `.000` in front of the `Z`.
    text.replace_range(19..23, "");
    text
}

/// The current wall-clock time in unix nanoseconds.
pub(crate) fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_kubelet_prefix_in_all_its_shapes() {
        let base = 1_797_382_923; // 2026-12-16T01:02:03Z
        assert_eq!(crate::format::parse_rfc3339("2026-12-16T01:02:03Z"), Some(base));
        let cases: &[(&str, i64, usize)] = &[
            ("2026-12-16T01:02:03.123456789Z hello", base * NANOS + 123_456_789, 30),
            ("2026-12-16T01:02:03Z hello", base * NANOS, 20),
            ("2026-12-16T01:02:03.5Z", base * NANOS + 500_000_000, 22),
            ("2026-12-16T01:02:03.000000001Z x", base * NANOS + 1, 30),
            // More than nine digits: truncated, but consumed.
            ("2026-12-16T01:02:03.1234567891234Z x", base * NANOS + 123_456_789, 34),
            ("2026-12-16T12:02:03.25+11:00 x", base * NANOS + 250_000_000, 28),
            ("2026-12-15T22:32:03-02:30 x", base * NANOS, 25),
            ("1970-01-01T00:00:00Z", 0, 20),
        ];
        for (text, nanos, len) in cases {
            assert_eq!(parse_timestamp_prefix(text.as_bytes()), Some((*nanos, *len)), "{text}");
        }
        for text in [
            "",
            "hello world, this is not a timestamp",
            "2026-12-16 01:02:03Z with a space",
            "2026-13-16T01:02:03Z",
            "2026-12-16T25:02:03Z",
            "2026-12-16T01:02:03",
            "2026-12-16T01:02:03.Z",
            "2026-12-16T01:02:03+1100",
            "20x6-12-16T01:02:03Z",
            "1066-12-16T01:02:03Z",
        ] {
            assert_eq!(parse_timestamp_prefix(text.as_bytes()), None, "{text:?}");
        }
    }

    #[test]
    fn formats_round_trip_through_the_parser() {
        for nanos in [0, 1, 999_999_999, 1_797_382_923_123_456_789, 951_782_400 * NANOS, 4_102_444_799 * NANOS + 7] {
            let text = format_timestamp(nanos, TimestampStyle::Rfc3339Nanos);
            assert_eq!(parse_timestamp_prefix(text.as_bytes()), Some((nanos, 30)), "{text}");
        }
        let nanos = 1_797_382_923_123_456_789;
        assert_eq!(format_timestamp(nanos, TimestampStyle::Rfc3339Nanos), "2026-12-16T01:02:03.123456789Z");
        assert_eq!(format_timestamp(nanos, TimestampStyle::Rfc3339Millis), "2026-12-16T01:02:03.123Z");
        assert_eq!(format_timestamp(nanos, TimestampStyle::Time { utc_offset_secs: 0 }), "01:02:03.123");
        assert_eq!(
            format_timestamp(nanos, TimestampStyle::DateTime { utc_offset_secs: 11 * 3600 }),
            "2026-12-16 12:02:03.123"
        );
        assert_eq!(format_timestamp(nanos, TimestampStyle::Time { utc_offset_secs: -2 * 3600 }), "23:02:03.123");
        assert_eq!(rfc3339_seconds(nanos), "2026-12-16T01:02:03Z");
        assert_eq!(rfc3339_seconds(-1), "1969-12-31T23:59:59Z");
        // Leap day.
        assert_eq!(format_timestamp(951_782_400 * NANOS, TimestampStyle::Rfc3339Millis), "2000-02-29T00:00:00.000Z");
    }
}
