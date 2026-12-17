//! Templates (`"{.status.version}"`), value formats (`as:`) and tones keyed on values.
//!
//! ```text
//! template = *( text | "{" path [ "|" default ] "}" )     ; "{{" and "}}" are literal braces
//! ```
//!
//! * A template that is exactly one `{path}` yields the JSON value itself (numbers stay
//!   numbers, arrays stay arrays).
//! * Any other template yields a string: strings verbatim, numbers and booleans printed, lists
//!   joined with `, `, objects as compact JSON.
//! * `null`, `""` and "nothing" are *missing*. A missing placeholder without a `|default` makes
//!   the whole template missing.
//! * A default that is itself a path is tried next: `{.spec.policyId|.metadata.name}`, and
//!   `{.a|.b|none}` ends in literal text. (A default is a path when it starts with `.` or `$`
//!   and parses as one.)
//! * There are no functions, operators or conditionals.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value as Json;

use super::def::Format;
use super::health::{ready_ratio, status_tone};
use super::model::{Badge, Tone, Value, limits, tone_rank};
use super::path::{ParseError, Path};
use crate::format::{format_duration, parse_rfc3339};

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    /// The first of `paths` that finds something, else `default`.
    Hole {
        paths: Vec<Path>,
        default: Option<String>,
    },
}

/// The value a placeholder finds: its paths in order, skipping what is missing.
fn hole_value(paths: &[Path], scope: &Json, root: &Json) -> Option<Json> {
    paths.iter().find_map(|path| path.eval(scope, root).into_value().filter(|value| !is_missing(value)))
}

/// Whether the text after a `|` is another path rather than literal text.
fn is_fallback_path(text: &str) -> bool {
    let text = text.trim();
    let rest = text.strip_prefix('$').unwrap_or(text);
    (text.starts_with('$') && (rest.is_empty() || rest.starts_with(['.', '['])))
        || rest
            .strip_prefix('.')
            .is_some_and(|key| key.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '"' || c == '_'))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Template {
    parts: Vec<Part>,
}

impl Template {
    pub fn parse(text: &str) -> Result<Template, ParseError> {
        let chars: Vec<char> = text.chars().collect();
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut at = 0;
        while at < chars.len() {
            match chars[at] {
                '{' if chars.get(at + 1) == Some(&'{') => {
                    literal.push('{');
                    at += 2;
                }
                '}' if chars.get(at + 1) == Some(&'}') => {
                    literal.push('}');
                    at += 2;
                }
                '{' => {
                    let Some(len) = hole_len(&chars[at + 1..]) else {
                        return Err(ParseError { column: at + 1, message: "`{` without a closing `}`".into() });
                    };
                    let inner: String = chars[at + 1..at + 1 + len].iter().collect();
                    // `path|path|...|default`: alternatives that are paths, then literal text.
                    let mut paths = Vec::new();
                    let mut default = None;
                    let mut rest = inner.as_str();
                    let mut offset = at + 1;
                    loop {
                        let (head, tail) = match split_default(rest) {
                            Some((head, tail)) => (head, Some(tail)),
                            None => (rest, None),
                        };
                        let lead = head.chars().take_while(|c| c.is_whitespace()).count();
                        match Path::parse_at(head.trim(), offset + lead) {
                            Ok(path) => paths.push(path),
                            // Only the first alternative has to be a path.
                            Err(error) if paths.is_empty() => return Err(error),
                            Err(_) => {
                                default = Some(rest.to_owned());
                                break;
                            }
                        }
                        match tail {
                            Some(tail) if is_fallback_path(tail.split('|').next().unwrap_or(tail)) => {
                                offset += head.chars().count() + 1;
                                rest = tail;
                            }
                            Some(tail) => {
                                default = Some(tail.to_owned());
                                break;
                            }
                            None => break,
                        }
                    }
                    if !literal.is_empty() {
                        parts.push(Part::Text(std::mem::take(&mut literal)));
                    }
                    parts.push(Part::Hole { paths, default });
                    at += len + 2;
                }
                '}' => {
                    return Err(ParseError {
                        column: at + 1,
                        message: "`}` without an opening `{` (write `}}` for a literal brace)".into(),
                    });
                }
                c => {
                    literal.push(c);
                    at += 1;
                }
            }
        }
        if !literal.is_empty() {
            parts.push(Part::Text(literal));
        }
        Ok(Template { parts })
    }

    /// A template without placeholders.
    pub fn literal(text: &str) -> Template {
        Template { parts: if text.is_empty() { Vec::new() } else { vec![Part::Text(text.to_owned())] } }
    }

    /// The fixed text of a template without placeholders.
    pub fn as_literal(&self) -> Option<&str> {
        match &self.parts[..] {
            [] => Some(""),
            [Part::Text(text)] => Some(text),
            _ => None,
        }
    }

    /// The value of the template in `scope` (`$` paths start at `root`); `None` when missing.
    pub fn eval(&self, scope: &Json, root: &Json) -> Option<Json> {
        if let [Part::Hole { paths, default }] = &self.parts[..] {
            let found = hole_value(paths, scope, root);
            return found.or_else(|| default.clone().filter(|default| !default.is_empty()).map(Json::String));
        }
        let mut out = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => out.push_str(text),
                Part::Hole { paths, default } => match hole_value(paths, scope, root) {
                    Some(value) => out.push_str(&print(&value)),
                    None => out.push_str(default.as_deref()?),
                },
            }
        }
        (!out.is_empty()).then_some(Json::String(out))
    }

    /// The template as text; `None` when missing.
    pub fn text(&self, scope: &Json, root: &Json) -> Option<String> {
        self.eval(scope, root).map(|value| print(&value)).filter(|text| !text.is_empty())
    }
}

/// Length of the placeholder starting right after a `{`: up to the `}` that is not inside a
/// quoted name.
fn hole_len(chars: &[char]) -> Option<usize> {
    let mut quoted = false;
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '\\' if quoted => at += 1,
            '"' => quoted = !quoted,
            '}' if !quoted => return Some(at),
            _ => {}
        }
        at += 1;
    }
    None
}

/// Splits `path|default` at the first `|` outside a quoted name.
fn split_default(inner: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    let mut escaped = false;
    for (at, c) in inner.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '|' if !quoted => return Some((&inner[..at], &inner[at + 1..])),
            _ => {}
        }
    }
    None
}

/// `null` and `""`: treated like a field that is not there.
pub fn is_missing(value: &Json) -> bool {
    matches!(value, Json::Null) || matches!(value, Json::String(s) if s.is_empty())
}

/// A value as text: strings verbatim, numbers and booleans printed, lists joined with `, `,
/// objects as compact JSON.
pub fn print(value: &Json) -> String {
    match value {
        Json::Null => String::new(),
        Json::String(s) => s.clone(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.to_string(),
        Json::Array(items) => items.iter().map(print).collect::<Vec<_>>().join(", "),
        Json::Object(_) => value.to_string(),
    }
}

/// A number out of a value: a JSON number, or a string holding one.
pub fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Number(n) => n.as_f64(),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// The largest count a page reckons with. Counts come straight from objects (`replicas:
/// 9000000000000000000` is valid JSON), and sums of them must not overflow.
pub const MAX_COUNT: i64 = 1_000_000_000;

/// A count out of a value: a number, a numeric string, or the sum of a list of them, within
/// `±MAX_COUNT` (sums saturate).
pub fn count(value: &Json) -> Option<i64> {
    let one = |value: &Json| number(value).map(|n| (n as i64).clamp(-MAX_COUNT, MAX_COUNT));
    match value {
        Json::Array(items) => {
            items.iter().try_fold(0i64, |sum, item| one(item).map(|n| (sum + n).clamp(-MAX_COUNT, MAX_COUNT)))
        }
        other => one(other),
    }
}

/// The sum of two counts, within `±MAX_COUNT`.
pub fn add_counts(a: i64, b: i64) -> i64 {
    a.saturating_add(b).clamp(-MAX_COUNT, MAX_COUNT)
}

/// `text` cut to at most `max` characters, with an ellipsis.
pub fn clip(text: &str, max: usize) -> Arc<str> {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]).into(),
        None => text.into(),
    }
}

// ---------------------------------------------------------------------------------------------
// Tones
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Compare {
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
}

/// A compiled `tones:` map. Matching is order-independent: an exact key (ignoring case), else
/// the numeric keys that hold (worst tone wins), else `"*"`, else neutral.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tones {
    exact: Vec<(String, Tone)>,
    numeric: Vec<(Compare, f64, Tone)>,
    any: Option<Tone>,
}

impl Tones {
    /// Fails with the offending key when a numeric key (`">3"`) does not hold a number.
    pub fn compile(map: &BTreeMap<String, Tone>) -> Result<Tones, String> {
        let mut tones = Tones::default();
        for (key, tone) in map {
            let compare = [
                (">=", Compare::GreaterEqual),
                ("<=", Compare::LessEqual),
                (">", Compare::Greater),
                ("<", Compare::Less),
            ]
            .into_iter()
            .find_map(|(prefix, compare)| key.strip_prefix(prefix).map(|rest| (compare, rest)));
            match compare {
                _ if key == "*" => tones.any = Some(*tone),
                Some((compare, rest)) => match bound(rest.trim()) {
                    Some(bound) => tones.numeric.push((compare, bound, *tone)),
                    None => return Err(format!("tone key {key:?} is not a comparison with a number")),
                },
                None => tones.exact.push((key.to_lowercase(), *tone)),
            }
        }
        Ok(tones)
    }

    pub fn tone(&self, value: &Json) -> Tone {
        let text = print(value);
        if let Some((_, tone)) = self.exact.iter().find(|(key, _)| *key == text.to_lowercase()) {
            return *tone;
        }
        self.numeric_tone(number(value))
    }

    /// The tone of a number by the comparison keys alone (else `"*"`, else neutral).
    pub fn numeric_tone(&self, value: Option<f64>) -> Tone {
        if let Some(n) = value {
            let holds = self.numeric.iter().filter(|(compare, bound, _)| match compare {
                Compare::Greater => n > *bound,
                Compare::GreaterEqual => n >= *bound,
                Compare::Less => n < *bound,
                Compare::LessEqual => n <= *bound,
            });
            if let Some(worst) = holds.map(|(_, _, tone)| *tone).min_by_key(|tone| tone_rank(*tone)) {
                return worst;
            }
        }
        self.any.unwrap_or(Tone::Neutral)
    }
}

/// The number of a comparison key: plain (`3`, `0.5`) or a duration in seconds (`30d`, `12h`,
/// `90m`, `45s`, `2w`, `1y`), for `as: age` values.
fn bound(text: &str) -> Option<f64> {
    if let Ok(number) = text.parse::<f64>() {
        return Some(number);
    }
    let unit = match text.chars().last()? {
        's' => 1.0,
        'm' => 60.0,
        'h' => 3600.0,
        'd' => 86_400.0,
        'w' => 604_800.0,
        'y' => 31_536_000.0,
        _ => return None,
    };
    text[..text.len() - 1].trim().parse::<f64>().ok().map(|number| number * unit)
}

/// A compiled `map:`: the text shown for a value. Keys compare ignoring case; `"*"` is
/// anything else.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextMap {
    exact: Vec<(String, Arc<str>)>,
    any: Option<Arc<str>>,
}

impl TextMap {
    pub fn compile(map: &BTreeMap<String, String>) -> TextMap {
        let mut out = TextMap::default();
        for (key, text) in map {
            match key.as_str() {
                "*" => out.any = Some(text.as_str().into()),
                key => out.exact.push((key.to_lowercase(), text.as_str().into())),
            }
        }
        out
    }

    /// The text for `value`; `None` when the map has nothing to say (the value shows as it is).
    pub fn text(&self, value: &Json) -> Option<Arc<str>> {
        let printed = print(value).to_lowercase();
        self.exact.iter().find(|(key, _)| *key == printed).map(|(_, text)| text.clone()).or_else(|| self.any.clone())
    }
}

/// Tone of a value without a `tones:` map: the status heuristic of the tables, plus cluster
/// colours, `n/m` and booleans.
pub fn default_tone(text: &str) -> Tone {
    match text {
        "green" | "Green" | "GREEN" => Tone::Good,
        "yellow" | "Yellow" | "YELLOW" => Tone::Warn,
        "red" | "Red" | "RED" => Tone::Bad,
        "True" | "true" => Tone::Good,
        "False" | "false" => Tone::Warn,
        _ => match ready_ratio(text) {
            Some((have, want)) if want > 0 && have >= want => Tone::Good,
            Some(_) => Tone::Warn,
            None => status_tone(text),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Formats
// ---------------------------------------------------------------------------------------------

/// `1536` → `1.5 KiB`.
pub fn format_bytes(bytes: f64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes;
    let mut unit = 0;
    while value.abs() >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{value:.0} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

fn text_value(text: String) -> Value {
    if text.is_empty() { Value::Missing } else { Value::Text(clip(&text, limits::MAX_TEXT)) }
}

fn list_items(items: &[Json], item: impl Fn(&Json) -> Value) -> Value {
    let mut values: Vec<Value> = items.iter().take(limits::MAX_LIST_ITEMS).map(item).collect();
    if items.len() > limits::MAX_LIST_ITEMS {
        values.push(Value::text(format!("+{}", items.len() - limits::MAX_LIST_ITEMS)));
    }
    if values.is_empty() { Value::Missing } else { Value::List(values) }
}

/// Unix seconds of a timestamp value: RFC 3339 text, or a number of seconds (milliseconds
/// when it is too large to be seconds), also as a numeric string.
fn unix_time(value: &Json) -> Option<i64> {
    if let Some(unix) = value.as_str().and_then(parse_rfc3339) {
        return Some(unix);
    }
    let n = number(value).filter(|n| n.is_finite() && *n > 0.0)? as i64;
    Some(if n >= 100_000_000_000 { n / 1000 } else { n })
}

/// Turns an evaluated template into what the page shows. A value with `tones` is a badge
/// whatever its format, except a time (`as: age`), which keeps ticking and gets a status dot
/// by how far away it is. `map` replaces the text shown; tones are keyed on the value itself.
pub fn format_value(
    value: &Json,
    format: Option<Format>,
    tones: Option<&Tones>,
    map: Option<&TextMap>,
    now: i64,
) -> Value {
    // The tones of a time are keyed on how far away it is (negative once it has passed), not
    // on its text. What is not a time stays plain text.
    if format == Some(Format::Age)
        && let Some(tones) = tones
    {
        return match unix_time(value) {
            Some(at) => Value::TimeTone { at, tone: tones.numeric_tone(Some((at - now) as f64)) },
            None => text_value(print(value)),
        };
    }
    let mapped = map.and_then(|map| map.text(value));
    if let Some(tones) = tones {
        if let Some(text) = &mapped {
            return Value::Badge(Badge::new(text.clone(), tones.tone(value)));
        }
        // `as: bool` keeps its Yes/No wording under a tone.
        let text = match (format, value) {
            (Some(Format::Bool), _) => match bool_text(value) {
                Some(text) => text.to_owned(),
                None => print(value),
            },
            _ => print(value),
        };
        return if text.is_empty() { Value::Missing } else { Value::Badge(Badge::new(text, tones.tone(value))) };
    }
    if let Some(text) = mapped {
        return match format {
            Some(Format::Mono) => Value::Mono(text),
            Some(Format::Badge) => {
                let tone = default_tone(&text);
                Value::Badge(Badge::new(text, tone))
            }
            _ => Value::Text(text),
        };
    }
    match format.unwrap_or(Format::Text) {
        Format::Text => text_value(print(value)),
        Format::Mono => match print(value) {
            text if text.is_empty() => Value::Missing,
            text => Value::Mono(clip(&text, limits::MAX_TEXT)),
        },
        Format::Badge => match print(value) {
            text if text.is_empty() => Value::Missing,
            text => {
                let tone = default_tone(&text);
                Value::Badge(Badge::new(text, tone))
            }
        },
        Format::Age => match unix_time(value) {
            Some(unix) => Value::Time(unix),
            None => text_value(print(value)),
        },
        Format::Duration => match number(value).filter(|n| n.is_finite()) {
            Some(secs) => Value::text(format_duration(secs as i64).as_str()),
            None => text_value(print(value)),
        },
        Format::Bool => match bool_text(value) {
            Some(text) => Value::text(text),
            None => text_value(print(value)),
        },
        Format::Bytes => match number(value) {
            Some(bytes) => Value::text(format_bytes(bytes)),
            None => text_value(print(value)),
        },
        Format::Count => match value {
            Json::Array(items) => Value::text(items.len().to_string()),
            Json::Object(map) => Value::text(map.len().to_string()),
            other => text_value(print(other)),
        },
        Format::List => match value {
            Json::Array(items) => list_items(items, |item| text_value(print(item))),
            other => text_value(print(other)),
        },
        Format::Keys => match value {
            Json::Object(map) => {
                let keys: Vec<Json> = map.keys().map(|key| Json::String(key.clone())).collect();
                list_items(&keys, |key| text_value(print(key)))
            }
            other => text_value(print(other)),
        },
        Format::Pairs => match value {
            Json::Object(map) if map.is_empty() => Value::Missing,
            Json::Object(map) => {
                Value::Pairs(map.iter().map(|(k, v)| (Arc::from(k.as_str()), Arc::from(print(v)))).collect())
            }
            other => text_value(print(other)),
        },
        Format::Json => Value::Mono(clip(&value.to_string(), limits::MAX_TEXT)),
    }
}

fn bool_text(value: &Json) -> Option<&'static str> {
    match value {
        Json::Bool(true) => Some("Yes"),
        Json::Bool(false) => Some("No"),
        Json::String(s) if s == "true" => Some("Yes"),
        Json::String(s) if s == "false" => Some("No"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn eval(template: &str, value: &Json) -> Option<Json> {
        Template::parse(template).unwrap_or_else(|e| panic!("{template}: {e}")).eval(value, value)
    }

    fn object() -> Json {
        json!({
            "metadata": {"name": "search-main", "generation": 51, "labels": {"a/b": "c|d"}},
            "spec": {"replicas": 3, "roles": ["data", "ingest"], "resources": {"cpu": "2"}, "paused": false, "empty": ""},
            "status": {"observedGeneration": 50, "health": "green", "retryCount": 0}
        })
    }

    #[test]
    fn counts_saturate() {
        // A `want` of several huge numbers used to overflow the sum and panic in debug builds.
        let huge = json!([i64::MAX, i64::MAX, 9.9e300]);
        assert_eq!(count(&huge), Some(MAX_COUNT));
        assert_eq!(count(&json!([i64::MIN, i64::MIN])), Some(-MAX_COUNT));
        assert_eq!(count(&json!(u64::MAX)), Some(MAX_COUNT));
        assert_eq!(count(&json!([2, 3])), Some(5));
        assert_eq!(add_counts(MAX_COUNT, MAX_COUNT), MAX_COUNT);
        assert_eq!(add_counts(i64::MAX, i64::MAX), MAX_COUNT);
        assert_eq!(add_counts(2, 3), 5);
    }

    #[test]
    fn ages_take_tones_by_how_far_away_they_are() {
        let tones =
            Tones::compile(&[("<30d".to_owned(), Tone::Warn), ("<0s".to_owned(), Tone::Bad)].into_iter().collect())
                .expect("valid tones");
        let now = 1_750_000_000;
        let at = |value: Json| format_value(&value, Some(Format::Age), Some(&tones), None, now);
        let day = 86_400;
        assert_eq!(at(json!(now + 31 * day)), Value::TimeTone { at: now + 31 * day, tone: Tone::Neutral });
        assert_eq!(at(json!(now + 29 * day)), Value::TimeTone { at: now + 29 * day, tone: Tone::Warn });
        assert_eq!(at(json!(now - 1)), Value::TimeTone { at: now - 1, tone: Tone::Bad });
        // RFC 3339, unix seconds and unix milliseconds are all times.
        assert_eq!(at(json!("2025-06-15T15:06:40Z")), Value::TimeTone { at: 1_750_000_000, tone: Tone::Warn });
        assert_eq!(at(json!(1_750_000_000_000_i64)), Value::TimeTone { at: 1_750_000_000, tone: Tone::Warn });
        // What is not a time stays text and takes no tone.
        assert_eq!(at(json!("soon")), Value::text("soon"));
        // Without tones a unix time is a plain time.
        assert_eq!(format_value(&json!(now), Some(Format::Age), None, None, now), Value::Time(now));
        assert_eq!(format_value(&json!(300), Some(Format::Duration), None, None, now), Value::text("5m"));
        assert_eq!(
            format_value(&json!({"only": {"nested": true}}), Some(Format::Keys), None, None, now),
            Value::List(vec![Value::text("only")])
        );
    }

    #[test]
    fn a_single_placeholder_keeps_the_json_type() {
        let o = object();
        assert_eq!(eval("{.spec.replicas}", &o), Some(json!(3)));
        assert_eq!(eval("{.spec.roles}", &o), Some(json!(["data", "ingest"])));
        assert_eq!(eval("{.spec.paused}", &o), Some(json!(false)), "false is a value, not missing");
        assert_eq!(eval("{.status.retryCount}", &o), Some(json!(0)));
        assert_eq!(eval("{.spec.resources}", &o), Some(json!({"cpu": "2"})));
        assert_eq!(eval("{.spec.roles[*]}", &o), Some(json!(["data", "ingest"])));
        assert_eq!(eval("{ .spec.replicas }", &o), Some(json!(3)), "spaces around the path are fine");
    }

    #[test]
    fn mixed_templates_yield_strings() {
        let o = object();
        assert_eq!(
            eval("{.status.observedGeneration} observed of {.metadata.generation}", &o),
            Some(json!("50 observed of 51"))
        );
        assert_eq!(eval("roles: {.spec.roles}", &o), Some(json!("roles: data, ingest")));
        assert_eq!(eval("{.spec.resources}!", &o), Some(json!("{\"cpu\":\"2\"}!")));
        assert_eq!(eval("opster.io/cluster={.metadata.name}", &o), Some(json!("opster.io/cluster=search-main")));
        assert_eq!(eval("plain text", &o), Some(json!("plain text")));
        assert_eq!(eval("{{literal}} {.metadata.name}", &o), Some(json!("{literal} search-main")));
        assert_eq!(eval("", &o), None);
        assert_eq!(Template::parse("{{x}}").expect("valid").as_literal(), Some("{x}"));
        assert_eq!(Template::parse("{.x}").expect("valid").as_literal(), None);
        assert_eq!(Template::literal("abc").text(&o, &o).as_deref(), Some("abc"));
    }

    #[test]
    fn missing_values_and_defaults() {
        let o = object();
        assert_eq!(eval("{.status.reason}", &o), None);
        assert_eq!(eval("{.spec.empty}", &o), None, "an empty string is missing");
        assert_eq!(eval("{.status.reason|No reason given}", &o), Some(json!("No reason given")));
        assert_eq!(eval("{.spec.replicas|1}", &o), Some(json!(3)), "the default is only for a missing value");
        assert_eq!(eval("{.spec.nope|1}", &o), Some(json!("1")));
        assert_eq!(eval("{.spec.nope|}", &o), None, "an empty default is still missing alone");
        assert_eq!(eval("x{.spec.nope|}y", &o), Some(json!("xy")), "but fills a longer template");
        assert_eq!(eval("{.status.reason} (retries: {.status.retryCount})", &o), None, "missing propagates");
        assert_eq!(
            eval("{.status.reason|No reason given} (retries: {.status.retryCount|0})", &o),
            Some(json!("No reason given (retries: 0)"))
        );
        assert_eq!(eval(r#"{.metadata.labels."a/b"|x}"#, &o), Some(json!("c|d")), "a quoted | is not a default");
        assert_eq!(
            eval(r#"{.metadata.labels."a}b"|x}"#, &o),
            Some(json!("x")),
            "a quoted }} does not end the placeholder"
        );
    }

    #[test]
    fn template_errors_name_their_column() {
        let error = |template: &str| Template::parse(template).expect_err(template);
        assert_eq!(error("{.a").column, 1);
        assert!(error("{.a").message.contains("closing"));
        assert_eq!(error("abc }").column, 5);
        assert_eq!(error("Version {status.version}").column, 10);
        assert_eq!(error("{.a..b}").column, 5);
        assert_eq!(error("x {.a} {.b[}").column, 12);
        assert_eq!(error("{}").column, 2);
    }

    #[test]
    fn tones_match_exactly_then_numerically_then_any() {
        let tones = |pairs: &[(&str, Tone)]| {
            Tones::compile(&pairs.iter().map(|(k, t)| ((*k).to_owned(), *t)).collect()).expect("valid tones")
        };
        let health = tones(&[("green", Tone::Good), ("yellow", Tone::Warn), ("red", Tone::Bad)]);
        assert_eq!(health.tone(&json!("green")), Tone::Good);
        assert_eq!(health.tone(&json!("RED")), Tone::Bad, "case is ignored");
        assert_eq!(health.tone(&json!("purple")), Tone::Neutral);

        let phase = tones(&[("RUNNING", Tone::Good), ("*", Tone::Info)]);
        assert_eq!(phase.tone(&json!("running")), Tone::Good);
        assert_eq!(phase.tone(&json!("UPGRADING")), Tone::Info);

        let boolean = tones(&[("true", Tone::Warn)]);
        assert_eq!(boolean.tone(&json!(true)), Tone::Warn);
        assert_eq!(boolean.tone(&json!("true")), Tone::Warn);
        assert_eq!(boolean.tone(&json!(false)), Tone::Neutral);

        let retries = tones(&[(">0", Tone::Warn), (">=10", Tone::Bad), ("<0", Tone::Info), ("*", Tone::Good)]);
        assert_eq!(retries.tone(&json!(0)), Tone::Good, "no comparison holds: any");
        assert_eq!(retries.tone(&json!(3)), Tone::Warn);
        assert_eq!(retries.tone(&json!(12)), Tone::Bad, "several hold: the worst wins");
        assert_eq!(retries.tone(&json!("12")), Tone::Bad, "numeric strings compare as numbers");
        assert_eq!(retries.tone(&json!(-1)), Tone::Info);
        assert_eq!(retries.tone(&json!("n/a")), Tone::Good);
        let zero = tones(&[("0", Tone::Warn), ("<=5", Tone::Info)]);
        assert_eq!(zero.tone(&json!(0)), Tone::Warn, "an exact key beats a comparison");
        assert_eq!(zero.tone(&json!(5)), Tone::Info);
        assert_eq!(zero.tone(&json!(6)), Tone::Neutral);

        let error = Tones::compile(&[(">many".to_owned(), Tone::Bad)].into_iter().collect()).expect_err("invalid");
        assert!(error.contains(">many"), "{error}");
    }

    #[test]
    fn default_tones() {
        assert_eq!(default_tone("green"), Tone::Good);
        assert_eq!(default_tone("yellow"), Tone::Warn);
        assert_eq!(default_tone("red"), Tone::Bad);
        assert_eq!(default_tone("3/3"), Tone::Good);
        assert_eq!(default_tone("2/3"), Tone::Warn);
        assert_eq!(default_tone("True"), Tone::Good);
        assert_eq!(default_tone("False"), Tone::Warn);
        assert_eq!(default_tone("Running"), Tone::Good);
        assert_eq!(default_tone("CrashLoopBackOff"), Tone::Bad);
        assert_eq!(default_tone("EnforcedZoneAwareness"), Tone::Neutral);
    }

    #[test]
    fn formats() {
        let f = |value: Json, format: Format| format_value(&value, Some(format), None, None, 0);
        assert_eq!(format_value(&json!("x"), None, None, None, 0), Value::text("x"));
        assert_eq!(f(json!(3), Format::Text), Value::text("3"));
        assert_eq!(f(json!(["a", "b"]), Format::Text), Value::text("a, b"));
        assert_eq!(f(json!("2.19.6"), Format::Mono), Value::mono("2.19.6"));
        assert_eq!(f(json!("Running"), Format::Badge), Value::badge("Running", Tone::Good));
        assert_eq!(f(json!("Odd"), Format::Badge), Value::badge("Odd", Tone::Neutral));
        assert_eq!(f(json!("2024-05-01T12:30:00Z"), Format::Age), Value::Time(1_714_566_600));
        assert_eq!(f(json!("5d"), Format::Age), Value::text("5d"), "unparsable text stays text");
        assert_eq!(f(json!(true), Format::Bool), Value::text("Yes"));
        assert_eq!(f(json!("false"), Format::Bool), Value::text("No"));
        assert_eq!(f(json!("maybe"), Format::Bool), Value::text("maybe"));
        assert_eq!(f(json!(1_288_490_189), Format::Bytes), Value::text("1.2 GiB"));
        assert_eq!(f(json!(512), Format::Bytes), Value::text("512 B"));
        assert_eq!(f(json!("10Gi"), Format::Bytes), Value::text("10Gi"), "a quantity is not a byte count");
        assert_eq!(f(json!([1, 2, 3]), Format::Count), Value::text("3"));
        assert_eq!(f(json!({"a": 1}), Format::Count), Value::text("1"));
        assert_eq!(f(json!(7), Format::Count), Value::text("7"));
        assert_eq!(
            f(json!(["data", "ingest"]), Format::List),
            Value::List(vec![Value::text("data"), Value::text("ingest")])
        );
        assert_eq!(f(json!([]), Format::List), Value::Missing);
        assert_eq!(f(json!("single"), Format::List), Value::text("single"));
        let Value::List(items) = f(Json::Array((0..25).map(Json::from).collect()), Format::List) else {
            panic!("list")
        };
        assert_eq!((items.len(), items.last()), (21, Some(&Value::text("+5"))));
        assert_eq!(
            f(json!({"app": "api", "replicas": 2}), Format::Pairs),
            Value::Pairs(vec![("app".into(), "api".into()), ("replicas".into(), "2".into())])
        );
        assert_eq!(f(json!({}), Format::Pairs), Value::Missing);
        assert_eq!(f(json!({"a": [1, 2]}), Format::Json), Value::mono("{\"a\":[1,2]}"));
        let Value::Mono(long) = f(json!("x".repeat(1000)), Format::Json) else { panic!("mono") };
        assert_eq!(long.chars().count(), limits::MAX_TEXT + 1);
        assert_eq!(f(json!(""), Format::Mono), Value::Missing);

        // A value with tones is a badge whatever its format.
        let tones = Tones::compile(&[("true".to_owned(), Tone::Warn)].into_iter().collect()).expect("valid");
        assert_eq!(
            format_value(&json!(true), Some(Format::Bool), Some(&tones), None, 0),
            Value::badge("Yes", Tone::Warn)
        );
        assert_eq!(
            format_value(&json!(false), Some(Format::Bool), Some(&tones), None, 0),
            Value::badge("No", Tone::Neutral)
        );
        assert_eq!(format_value(&json!("true"), None, Some(&tones), None, 0), Value::badge("true", Tone::Warn));
    }

    #[test]
    fn numbers_and_counts() {
        assert_eq!(count(&json!(3)), Some(3));
        assert_eq!(count(&json!("3")), Some(3));
        assert_eq!(count(&json!([3, 3, 2])), Some(8));
        assert_eq!(count(&json!([3, "x"])), None);
        assert_eq!(count(&json!([])), Some(0));
        assert_eq!(count(&json!("many")), None);
        assert_eq!(&*clip("héllo wörld", 5), "héllo…");
        assert_eq!(&*clip("short", 5), "short");
    }
}
