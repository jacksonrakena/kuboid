//! Text formatting for the UI thread: kubectl-style ages, timestamp tooltips, RFC 3339 parsing
//! and cell rendering. Pure and allocation-free on the hot paths (an age is formatted for every
//! visible row on every tick).

use std::borrow::Cow;
use std::fmt;
use std::ops::Deref;
use std::time::Duration;

use crate::types::Cell;

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
/// Ages use a fixed 365-day year, like kubectl.
const YEAR: i64 = 365 * DAY;

const UNITS: [(i64, u8); 5] = [(YEAR, b'y'), (DAY, b'd'), (HOUR, b'h'), (MINUTE, b'm'), (1, b's')];

/// A short age string (`21d 3h`) stored inline, so formatting never touches the heap.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AgeText {
    // Worst case is `292471208677y 364d` (18 bytes) for an `i64::MAX` second span.
    buf: [u8; 23],
    len: u8,
}

impl AgeText {
    const fn empty() -> Self {
        Self { buf: [0; 23], len: 0 }
    }

    fn push(&mut self, byte: u8) {
        if let Some(slot) = self.buf.get_mut(self.len as usize) {
            *slot = byte;
            self.len += 1;
        }
    }

    fn push_number(&mut self, mut n: u64) {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        for &d in &digits[at..] {
            self.push(d);
        }
    }

    pub fn as_str(&self) -> &str {
        // Only ASCII digits, unit letters and spaces are ever pushed.
        std::str::from_utf8(&self.buf[..self.len as usize]).unwrap_or_default()
    }
}

impl Deref for AgeText {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for AgeText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for AgeText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for AgeText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

/// Formats the time elapsed between `then_unix` and `now_unix` as its two most significant
/// non-zero units out of `y` (365 days), `d`, `h`, `m`, `s`: `21d 3h`, `6h 50m`, `34m 33s`,
/// `1y 12d`. The two units need not be adjacent (`1d 5s`). Zero or future timestamps give `0s`.
pub fn format_age(now_unix: i64, then_unix: i64) -> AgeText {
    format_duration(now_unix.saturating_sub(then_unix))
}

/// [`format_age`] for an already computed span in seconds.
pub fn format_duration(secs: i64) -> AgeText {
    let mut out = AgeText::empty();
    let mut rest = secs.max(0);
    let mut shown = 0;
    for (unit, suffix) in UNITS {
        let n = rest / unit;
        rest %= unit;
        if n == 0 {
            continue;
        }
        if shown > 0 {
            out.push(b' ');
        }
        out.push_number(n as u64);
        out.push(suffix);
        shown += 1;
        if shown == 2 {
            break;
        }
    }
    if shown == 0 {
        out.push(b'0');
        out.push(b's');
    }
    out
}

/// How long the text produced by [`format_age`] for an age of `age_secs` stays valid, so the UI
/// can schedule one coarse timer for the soonest change instead of repainting every second.
///
/// The text shows the first two non-zero units, so it changes when the smaller of the two
/// rolls over; while fewer than two units are non-zero the very next second changes it.
pub fn age_refresh_interval(age_secs: i64) -> Duration {
    let mut rest = age_secs.max(0);
    let mut shown = 0;
    for (unit, _) in UNITS {
        let n = rest / unit;
        rest %= unit;
        if n == 0 {
            continue;
        }
        shown += 1;
        if shown == 2 {
            // `rest` is how far we are into the current value of this unit.
            return Duration::from_secs((unit - rest) as u64);
        }
    }
    Duration::from_secs(1)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`]: `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 31,
    }
}

/// Parses `len` ASCII digits at `at`.
fn digits(bytes: &[u8], at: usize, len: usize) -> Option<i64> {
    let slice = bytes.get(at..at + len)?;
    slice.iter().try_fold(0i64, |acc, b| b.is_ascii_digit().then(|| acc * 10 + i64::from(b - b'0')))
}

/// Parses an RFC 3339 timestamp (`2025-11-09T04:23:11Z`, optional fractional seconds, `Z` or a
/// `±hh:mm` offset) into unix seconds. Fractions are truncated. Returns `None` for anything else.
pub fn parse_rfc3339(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (year, month, day) = (digits(b, 0, 4)?, digits(b, 5, 2)?, digits(b, 8, 2)?);
    let (hour, minute, second) = (digits(b, 11, 2)?, digits(b, 14, 2)?, digits(b, 17, 2)?);
    // `second == 60` is a leap second; it folds into the next minute like everywhere else.
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut at = 19;
    if b[at] == b'.' {
        at += 1;
        let start = at;
        while b.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
        if at == start {
            return None;
        }
    }
    let offset = match *b.get(at)? {
        b'Z' | b'z' if at + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if at + 6 == b.len() && b[at + 3] == b':' => {
            let (h, m) = (digits(b, at + 1, 2)?, digits(b, at + 4, 2)?);
            if h > 23 || m > 59 {
                return None;
            }
            let secs = h * HOUR + m * MINUTE;
            if sign == b'-' { -secs } else { secs }
        }
        _ => return None,
    };
    Some(days_from_civil(year, month, day) * DAY + hour * HOUR + minute * MINUTE + second - offset)
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// `3:23 PM` for a second-of-day.
fn clock_12h(second_of_day: i64) -> String {
    let (hour, minute) = (second_of_day / HOUR, second_of_day % HOUR / MINUTE);
    let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    format!("{hour12}:{minute:02} {}", if hour < 12 { "AM" } else { "PM" })
}

/// `GMT+11:00`, `GMT-03:30`, or plain `GMT` for a zero offset.
fn gmt_offset(offset_secs: i32) -> String {
    if offset_secs == 0 {
        return "GMT".to_owned();
    }
    let abs = offset_secs.unsigned_abs();
    format!("GMT{}{:02}:{:02}", if offset_secs < 0 { '-' } else { '+' }, abs / 3600, abs % 3600 / 60)
}

/// The UTC offset, in seconds, of the system time zone at `unix`. Falls back to UTC when the
/// zone cannot be determined or the instant is out of range.
pub fn local_utc_offset(unix: i64) -> i32 {
    jiff::Timestamp::from_second(unix).map(|ts| jiff::tz::TimeZone::system().to_offset(ts).seconds()).unwrap_or(0)
}

/// The three lines of the age hover card, in the system time zone:
/// `Sun, 9 Nov 2025`, `3:23 PM local (GMT+11:00)`, `4:23 AM UTC`.
pub fn timestamp_tooltip(unix: i64) -> [String; 3] {
    timestamp_tooltip_at(unix, local_utc_offset(unix))
}

/// [`timestamp_tooltip`] with an explicit local UTC offset (the date line is the local date).
pub fn timestamp_tooltip_at(unix: i64, local_offset_secs: i32) -> [String; 3] {
    let local = unix.saturating_add(i64::from(local_offset_secs));
    let days = local.div_euclid(DAY);
    let (year, month, day) = civil_from_days(days);
    // 1970-01-01 was a Thursday.
    let weekday = WEEKDAYS[(days + 4).rem_euclid(7) as usize];
    [
        format!("{weekday}, {day} {} {year}", MONTHS[(month - 1) as usize]),
        format!("{} local ({})", clock_12h(local.rem_euclid(DAY)), gmt_offset(local_offset_secs)),
        format!("{} UTC", clock_12h(unix.rem_euclid(DAY))),
    ]
}

/// Display text for a table cell. Text cells are borrowed; [`Cell::Time`] renders as an age
/// relative to `now_unix`, and [`Cell::Empty`] as an empty string.
pub fn cell_text(cell: &Cell, now_unix: i64) -> Cow<'_, str> {
    match cell {
        Cell::Empty => Cow::Borrowed(""),
        Cell::Text(text) => Cow::Borrowed(text),
        Cell::Int(n) => Cow::Owned(n.to_string()),
        Cell::Num(n) => Cow::Owned(n.to_string()),
        Cell::Bool(true) => Cow::Borrowed("True"),
        Cell::Bool(false) => Cow::Borrowed("False"),
        Cell::Time(then) => Cow::Owned(format_age(now_unix, *then).as_str().to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_table() {
        let cases: &[(i64, &str)] = &[
            (-5, "0s"),
            (0, "0s"),
            (1, "1s"),
            (59, "59s"),
            (60, "1m"),
            (61, "1m 1s"),
            (34 * MINUTE + 33, "34m 33s"),
            (HOUR, "1h"),
            (HOUR + 5, "1h 5s"),
            (6 * HOUR + 50 * MINUTE + 12, "6h 50m"),
            (DAY, "1d"),
            (DAY + 5, "1d 5s"),
            (21 * DAY + 3 * HOUR + 59 * MINUTE, "21d 3h"),
            (364 * DAY + 23 * HOUR, "364d 23h"),
            (YEAR, "1y"),
            (YEAR + 12 * DAY + 7 * HOUR, "1y 12d"),
            (YEAR + 3 * HOUR, "1y 3h"),
            (12 * YEAR + 200 * DAY, "12y 200d"),
        ];
        for &(secs, want) in cases {
            assert_eq!(&*format_age(1_000_000_000, 1_000_000_000 - secs), want, "{secs}s");
        }
    }

    #[test]
    fn age_extremes_do_not_overflow() {
        assert_eq!(&*format_age(i64::MAX, 0), "292471208677y 195d");
        assert_eq!(&*format_age(i64::MAX, i64::MIN), "292471208677y 195d");
        assert_eq!(&*format_age(i64::MIN, i64::MAX), "0s");
        assert_eq!(format_age(100, 39).to_string(), "1m 1s");
        assert_eq!(format!("{:?}", format_age(100, 39)), "\"1m 1s\"");
    }

    /// The refresh interval must be exactly the time until the text next changes.
    #[test]
    fn refresh_interval_is_exact() {
        let samples = (0..3 * HOUR).chain((DAY - 100..DAY + 4000).step_by(7)).chain([
            YEAR - 1,
            YEAR,
            YEAR + DAY + 30,
            400 * DAY + 5,
        ]);
        for age in samples {
            let step = age_refresh_interval(age).as_secs() as i64;
            assert!(step >= 1, "age {age}");
            let text = format_duration(age);
            // Checking every second is too slow for day-sized steps; the boundary is what matters.
            for probe in [1, step / 2, step - 1] {
                if probe >= 1 && probe < step {
                    assert_eq!(format_duration(age + probe), text, "age {age} + {probe} changed early");
                }
            }
            assert_ne!(format_duration(age + step), text, "age {age} did not change after {step}s");
        }
        assert_eq!(age_refresh_interval(-10), Duration::from_secs(1));
        assert_eq!(age_refresh_interval(6 * HOUR + 50 * MINUTE + 12), Duration::from_secs(48));
        assert_eq!(age_refresh_interval(2 * DAY + 3 * HOUR + 1), Duration::from_secs(3599));
    }

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2025-11-09T04:23:11Z"), Some(1_762_662_191));
        assert_eq!(parse_rfc3339("2025-11-09T15:23:11+11:00"), Some(1_762_662_191));
        assert_eq!(parse_rfc3339("2025-11-08T23:53:11-04:30"), Some(1_762_662_191));
        assert_eq!(parse_rfc3339("2025-11-09T04:23:11.123456789Z"), Some(1_762_662_191));
        assert_eq!(parse_rfc3339("2025-11-09t04:23:11z"), Some(1_762_662_191));
        assert_eq!(parse_rfc3339("2024-02-29T12:00:00Z"), Some(1_709_208_000));
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59Z"), Some(-1));
        assert_eq!(parse_rfc3339("2000-01-01T00:00:00Z"), Some(946_684_800));
        for bad in [
            "",
            "2025-11-09",
            "2025-11-09T04:23:11",
            "2025-11-09T04:23:11+1100",
            "2025-13-09T04:23:11Z",
            "2025-02-29T04:23:11Z",
            "2025-11-09T24:00:00Z",
            "2025-11-09T04:23:11.Z",
            "2025-11-09T04:23:11Zjunk",
            "2025-11-09T04:23:1ÅZ",
            "20a5-11-09T04:23:11Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn civil_round_trip() {
        for days in (-800_000..800_000).step_by(373) {
            let (y, m, d) = civil_from_days(days);
            assert!((1..=12).contains(&m) && (1..=days_in_month(y, m)).contains(&d));
            assert_eq!(days_from_civil(y, m, d), days);
        }
    }

    #[test]
    fn tooltip() {
        // 2025-11-09 04:23:11 UTC, viewed from GMT+11.
        assert_eq!(
            timestamp_tooltip_at(1_762_662_191, 11 * 3600),
            ["Sun, 9 Nov 2025".to_owned(), "3:23 PM local (GMT+11:00)".to_owned(), "4:23 AM UTC".to_owned()]
        );
        // The local date can differ from the UTC date.
        assert_eq!(
            timestamp_tooltip_at(1_762_662_191, -(4 * 3600 + 1800)),
            ["Sat, 8 Nov 2025".to_owned(), "11:53 PM local (GMT-04:30)".to_owned(), "4:23 AM UTC".to_owned()]
        );
        assert_eq!(
            timestamp_tooltip_at(0, 0),
            ["Thu, 1 Jan 1970".to_owned(), "12:00 AM local (GMT)".to_owned(), "12:00 AM UTC".to_owned()]
        );
        assert_eq!(timestamp_tooltip_at(12 * HOUR + 5 * MINUTE, 0)[2], "12:05 PM UTC");
        assert_eq!(timestamp_tooltip_at(-1, 0)[0], "Wed, 31 Dec 1969");
        // Whatever the machine's zone is, the UTC line is fixed and nothing panics.
        assert_eq!(timestamp_tooltip(1_762_662_191)[2], "4:23 AM UTC");
        let _ = timestamp_tooltip(i64::MAX);
        let _ = timestamp_tooltip(i64::MIN);
    }

    #[test]
    fn cells() {
        assert_eq!(cell_text(&Cell::Empty, 0), "");
        assert_eq!(cell_text(&Cell::Text("Running".into()), 0), "Running");
        assert_eq!(cell_text(&Cell::Int(-3), 0), "-3");
        assert_eq!(cell_text(&Cell::Num(1.5), 0), "1.5");
        assert_eq!(cell_text(&Cell::Bool(false), 0), "False");
        assert_eq!(cell_text(&Cell::Time(100), 3700), "1h");
    }
}
