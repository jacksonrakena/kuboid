// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! What a log line *is*: its level, whether it is JSON, whether it continues the line before
//! it, and (for the few lines that are actually rendered) its structured form.
//!
//! Two tiers, by cost:
//!
//! * [`sniff`] runs on every line at ingest. It never allocates and never builds a JSON tree:
//!   a line that starts with `{` gets one linear structural walk (balanced, properly quoted,
//!   nothing after the closing brace) that also picks up a top-level level key; plain lines
//!   get a bounded look at their first [`SNIFF_WINDOW`] bytes.
//! * [`parse_line`] / [`expand_line`] run only for rows the UI renders or expands. They do the
//!   real `serde_json` parse and the format-specific field extraction.

use std::borrow::Cow;

use serde_json::{Map, Value};

/// Severity of a log line, ordered from least to most severe. `Unknown` sorts lowest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Level {
    /// No level could be recognised.
    #[default]
    Unknown = 0,
    Trace = 1,
    Debug = 2,
    Info = 3,
    Warn = 4,
    Error = 5,
    Fatal = 6,
}

impl Level {
    /// Every level, least severe first.
    pub const ALL: [Level; 7] =
        [Level::Unknown, Level::Trace, Level::Debug, Level::Info, Level::Warn, Level::Error, Level::Fatal];

    /// Fixed-width-friendly upper-case label; empty for `Unknown`.
    pub fn label(self) -> &'static str {
        match self {
            Level::Unknown => "",
            Level::Trace => "TRACE",
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
            Level::Fatal => "FATAL",
        }
    }

    /// Recognises a level name in any case, including the usual abbreviations and synonyms
    /// (`warning`, `err`, `crit`, `panic`, ...).
    pub fn parse(token: &str) -> Option<Level> {
        level_from_token(token.as_bytes(), false)
    }

    pub(crate) fn from_bits(bits: u8) -> Level {
        Level::ALL[usize::from(bits & META_LEVEL).min(6)]
    }
}

// Per-line metadata byte, as stored in the index.
pub(crate) const META_LEVEL: u8 = 0x07;
/// The line is a well-formed-looking JSON object.
pub(crate) const META_JSON: u8 = 0x08;
/// The line continues the previous line of its container (stack frame, `Caused by:`, ...).
pub(crate) const META_CONT: u8 = 0x10;
/// The line was longer than the cap and its tail was dropped.
pub(crate) const META_TRUNCATED: u8 = 0x20;
/// Not a log line: a note from the viewer itself (lines skipped, reconnected, restarted).
pub(crate) const META_MARKER: u8 = 0x40;
/// The line arrived without a timestamp and carries the previous line's.
pub(crate) const META_NO_TS: u8 = 0x80;

/// How far into a plain-text line the level sniffer looks.
pub(crate) const SNIFF_WINDOW: usize = 200;

/// Result of the ingest-time look at a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sniff {
    pub level: Level,
    pub json: bool,
    pub continuation: bool,
}

/// Classifies one (already ANSI-stripped) line. Cheap enough for every line of a firehose.
pub(crate) fn sniff(line: &[u8]) -> Sniff {
    let trimmed = line.trim_ascii_start();
    if trimmed.first() == Some(&b'{')
        && let Some(level) = scan_json_object(trimmed)
    {
        return Sniff { level, json: true, continuation: false };
    }
    let level = sniff_plain_level(line);
    Sniff { level, json: false, continuation: level == Level::Unknown && is_continuation(line) }
}

/// True for the lines of a multi-line record after its first: indented text (stack frames,
/// pretty-printed payloads) and the unindented joints of a Java stack trace.
fn is_continuation(line: &[u8]) -> bool {
    match line.first() {
        Some(b' ' | b'\t') => {
            // An indented line that opens with a timestamp, a bracketed header or an object is
            // a record of its own in a log whose lines all happen to be padded.
            line.trim_ascii_start().first().is_some_and(|c| !c.is_ascii_digit() && !matches!(c, b'[' | b'{'))
        }
        _ => {
            line.starts_with(b"Caused by:")
                || line.starts_with(b"at ")
                || line.starts_with(b"Suppressed: ")
                || (line.starts_with(b"... ") && line.ends_with(b" more"))
                || is_java_exception(line)
        }
    }
}

/// `org.opensearch.transport.RemoteTransportException: ...`, `java.lang.NullPointerException`:
/// the line a Java logger prints between a record and its stack frames.
fn is_java_exception(line: &[u8]) -> bool {
    let end =
        line.iter().position(|c| !(c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'$'))).unwrap_or(line.len());
    let name = &line[..end];
    matches!(line.get(end), None | Some(b':'))
        && name.contains(&b'.')
        && (name.ends_with(b"Exception") || name.ends_with(b"Error") || name.ends_with(b"Throwable"))
}

/// Index of the quote that closes a JSON string whose content starts at `from`.
fn string_end(b: &[u8], mut from: usize) -> Option<usize> {
    loop {
        let at = from + memchr::memchr2(b'"', b'\\', b.get(from..)?)?;
        if b[at] == b'"' {
            return Some(at);
        }
        from = at + 2;
    }
}

fn is_level_key(key: &[u8]) -> bool {
    matches!(key, b"level" | b"lvl" | b"severity" | b"log.level" | b"loglevel" | b"levelname" | b"@level")
}

/// Walks a line that starts with `{`. `None` unless brackets balance, strings are terminated
/// and nothing but whitespace follows the closing brace; otherwise the level found under a
/// top-level level key (`Unknown` when there is none).
fn scan_json_object(b: &[u8]) -> Option<Level> {
    let mut level = Level::Unknown;
    let mut depth = 0u32;
    let mut expect_key = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'{' => {
                depth += 1;
                expect_key = depth == 1;
                i += 1;
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                i += 1;
                if depth == 0 {
                    return b[i..].iter().all(u8::is_ascii_whitespace).then_some(level);
                }
            }
            b',' => {
                expect_key = depth == 1;
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                let end = string_end(b, start)?;
                i = end + 1;
                if depth == 1 && expect_key {
                    expect_key = false;
                    if level == Level::Unknown && is_level_key(&b[start..end]) {
                        level = json_level_value(b, i).unwrap_or(Level::Unknown);
                    }
                }
            }
            // Where a key belongs, only a string (or the end of the object) will do.
            other if expect_key && depth == 1 && !other.is_ascii_whitespace() => return None,
            _ => i += 1,
        }
    }
    None
}

/// The level in the value that follows a key ending just before `at` (`: "warn"`, `:30`).
fn json_level_value(b: &[u8], mut at: usize) -> Option<Level> {
    let skip_space = |at: &mut usize| {
        while b.get(*at).is_some_and(u8::is_ascii_whitespace) {
            *at += 1;
        }
    };
    skip_space(&mut at);
    if b.get(at) != Some(&b':') {
        return None;
    }
    at += 1;
    skip_space(&mut at);
    match *b.get(at)? {
        b'"' => level_from_token(&b[at + 1..string_end(b, at + 1)?], false),
        digit if digit.is_ascii_digit() => {
            let digits = b[at..].iter().take_while(|c| c.is_ascii_digit()).take(6);
            level_from_number(digits.fold(0i64, |n, c| n * 10 + i64::from(c - b'0')))
        }
        _ => None,
    }
}

/// bunyan/pino numeric levels: 10 trace, 20 debug, 30 info, 40 warn, 50 error, 60 fatal.
fn level_from_number(n: i64) -> Option<Level> {
    Some(match n {
        10..=19 => Level::Trace,
        20..=29 => Level::Debug,
        30..=39 => Level::Info,
        40..=49 => Level::Warn,
        50..=59 => Level::Error,
        60..=99 => Level::Fatal,
        _ => return None,
    })
}

/// A level name, case-insensitively. `strict` accepts only the unambiguous full names, for
/// bare words found in free text; otherwise abbreviations and synonyms count too.
fn level_from_token(token: &[u8], strict: bool) -> Option<Level> {
    let token = token.trim_ascii();
    if !(3..=13).contains(&token.len()) {
        return None;
    }
    let mut lower = [0u8; 13];
    let lower = &mut lower[..token.len()];
    lower.copy_from_slice(token);
    lower.make_ascii_lowercase();
    Some(match &*lower {
        b"trace" => Level::Trace,
        b"debug" => Level::Debug,
        b"info" => Level::Info,
        b"warn" | b"warning" => Level::Warn,
        b"error" => Level::Error,
        b"fatal" | b"critical" | b"panic" => Level::Fatal,
        b"severe" => Level::Error,
        b"notice" => Level::Info,
        _ if strict => return None,
        b"trc" | b"finest" | b"finer" | b"verbose" => Level::Trace,
        b"dbg" | b"debu" | b"fine" => Level::Debug,
        b"inf" | b"information" | b"informational" => Level::Info,
        b"wrn" => Level::Warn,
        b"err" | b"erro" => Level::Error,
        b"crit" | b"dpanic" | b"alert" | b"emerg" | b"emergency" | b"ftl" => Level::Fatal,
        _ => return None,
    })
}

/// klog header: `I1216 01:02:03.123456       1 file.go:42] message`.
fn klog_level(b: &[u8]) -> Option<Level> {
    if b.len() < 15
        || !b[1..5].iter().all(u8::is_ascii_digit)
        || b[5] != b' '
        || !b[6..8].iter().all(u8::is_ascii_digit)
        || b[8] != b':'
        || b[11] != b':'
    {
        return None;
    }
    Some(match b[0] {
        b'I' => Level::Info,
        b'W' => Level::Warn,
        b'E' => Level::Error,
        b'F' => Level::Fatal,
        _ => return None,
    })
}

/// Level of a plain-text line, from its first [`SNIFF_WINDOW`] bytes: a klog header, a
/// `level=` pair, a bracketed name (`[WARN ]`, `[ info]`) or a bare upper-case one (`ERROR`).
fn sniff_plain_level(line: &[u8]) -> Level {
    let b = &line[..line.len().min(SNIFF_WINDOW)];
    if let Some(level) = klog_level(b) {
        return level;
    }
    let mut previous: &[u8] = b"";
    let mut previous_end = 0;
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_alphabetic() {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_alphabetic() {
            i += 1;
        }
        let word = &b[start..i];
        let before = start.checked_sub(1).map(|at| b[at]);
        let glued = |c: Option<u8>| c.is_some_and(|c| c.is_ascii_digit() || matches!(c, b'_' | b'-' | b'.' | b'/'));
        if !glued(before) && !glued(b.get(i).copied()) {
            let gap = &b[previous_end..start];
            let keyed = matches!(gap, b"=" | b"=\"" | b": " | b":")
                && matches!(previous, b"level" | b"lvl" | b"severity" | b"loglevel" | b"Level" | b"LEVEL");
            let bracketed = b[..start].trim_ascii_end().last().is_some_and(|c| matches!(c, b'[' | b'<' | b'|'))
                && b[i..].trim_ascii_start().first().is_some_and(|c| matches!(c, b']' | b'>' | b'|'));
            if keyed || bracketed {
                if let Some(level) = level_from_token(word, false) {
                    return level;
                }
            } else if word.iter().all(u8::is_ascii_uppercase)
                && let Some(level) = level_from_token(word, true)
            {
                return level;
            }
        }
        previous = word;
        previous_end = i;
    }
    Level::Unknown
}

/// Removes terminal escape sequences (colours, cursor movement, OSC titles) and other control
/// characters except tab, so the stored text is what a person would read. Borrows when the
/// line has none.
pub(crate) fn strip_ansi<'a>(line: &'a [u8], scratch: &'a mut Vec<u8>) -> &'a [u8] {
    let is_control = |c: &u8| (*c < 0x20 && *c != b'\t') || *c == 0x7f;
    let Some(first) = line.iter().position(is_control) else { return line };
    scratch.clear();
    scratch.extend_from_slice(&line[..first]);
    let mut i = first;
    while i < line.len() {
        let c = line[i];
        if c != 0x1b {
            if !is_control(&c) {
                scratch.push(c);
            }
            i += 1;
            continue;
        }
        i += 1;
        match line.get(i) {
            // CSI: parameters and intermediates, then one final byte in `@`..=`~`.
            Some(b'[') => {
                i += 1;
                while i < line.len() && !(0x40..=0x7e).contains(&line[i]) {
                    i += 1;
                }
                i += 1;
            }
            // OSC and the other string sequences: up to BEL or ESC `\`.
            Some(b']' | b'P' | b'X' | b'^' | b'_') => {
                i += 1;
                while i < line.len() && line[i] != 0x07 && !(line[i] == 0x1b && line.get(i + 1) == Some(&b'\\')) {
                    i += 1;
                }
                i += if line.get(i) == Some(&0x1b) { 2 } else { 1 };
            }
            // Charset selection takes one more byte.
            Some(b'(' | b')' | b'*' | b'+') => i += 2,
            Some(_) => i += 1,
            None => {}
        }
    }
    scratch
}

// ---------------------------------------------------------------------------------------------
// Structured form (rendered rows only)
// ---------------------------------------------------------------------------------------------

/// The shape [`parse_line`] recognised.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LineFormat {
    Plain,
    /// One JSON object per line.
    Json,
    /// `[timestamp][LEVEL][logger] [node] message`, as OpenSearch and Elasticsearch write.
    Log4j,
    /// `I1216 01:02:03.123456       1 file.go:42] message`, as Kubernetes components write.
    Klog,
    /// `ts=... level=info msg="..." key=value`.
    Logfmt,
}

/// A line taken apart for display: level and message up front, everything else as ordered
/// `key=value` pairs.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedLine<'a> {
    pub format: LineFormat,
    /// The line's own idea of its level (`Unknown` when it does not say).
    pub level: Level,
    /// The line's own timestamp text, verbatim (the row's Kubernetes timestamp is separate).
    pub timestamp: Option<Cow<'a, str>>,
    pub logger: Option<Cow<'a, str>>,
    /// The human-readable message; for a plain line, the whole line.
    pub message: Cow<'a, str>,
    /// Error text and/or stack trace; may span several lines.
    pub error: Option<Cow<'a, str>>,
    /// Remaining fields in source order. Nested objects are flattened one level
    /// (`req.method`); anything deeper, and arrays, are compact JSON.
    pub fields: Vec<(Cow<'a, str>, Cow<'a, str>)>,
}

impl ParsedLine<'_> {
    fn plain(text: &str) -> ParsedLine<'_> {
        ParsedLine {
            format: LineFormat::Plain,
            level: sniff_plain_level(text.as_bytes()),
            timestamp: None,
            logger: None,
            message: Cow::Borrowed(text),
            error: None,
            fields: Vec::new(),
        }
    }

    /// One-line form: the message, then `key=value` pairs, then the first line of the error.
    /// Scalar values that are empty or contain whitespace, quotes or `=` are JSON-quoted.
    pub fn compact(&self) -> String {
        let mut out = String::with_capacity(self.message.len() + 16 * self.fields.len());
        self.write_compact(&mut out);
        out
    }

    /// [`Self::compact`], appended to `out`.
    pub fn write_compact(&self, out: &mut String) {
        out.push_str(&self.message);
        let pair = |out: &mut String, key: &str, value: &str| {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(key);
            out.push('=');
            // Nested values are already compact JSON and read best as they are.
            let nested = value.starts_with(['{', '[']);
            if value.is_empty() || (!nested && value.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '='))) {
                out.push_str(&Value::from(value).to_string());
            } else {
                out.push_str(value);
            }
        };
        for (key, value) in &self.fields {
            pair(out, key, value);
        }
        if let Some(error) = &self.error {
            pair(out, "error", error.lines().next().unwrap_or(""));
        }
    }
}

/// Takes a line apart for display. Never fails: a line that fits no known shape is `Plain`
/// with itself as the message.
pub fn parse_line(text: &str) -> ParsedLine<'_> {
    let trimmed = text.trim_start();
    let parsed = match trimmed.as_bytes().first() {
        Some(b'{') => parse_json(trimmed),
        Some(b'[') => parse_log4j(trimmed),
        Some(b'I' | b'W' | b'E' | b'F') if klog_level(trimmed.as_bytes()).is_some() => parse_klog(trimmed),
        _ => None,
    };
    parsed.or_else(|| parse_logfmt(trimmed)).unwrap_or_else(|| ParsedLine::plain(text))
}

/// The multi-line form for a detail view: JSON pretty-printed with two-space indentation and
/// keys in source order, followed by the error or stack trace as real lines when it has
/// several; any other line unchanged.
pub fn expand_line(text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return text.to_owned();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else { return text.to_owned() };
    let mut out = serde_json::to_string_pretty(&value).unwrap_or_else(|_| text.to_owned());
    if let Some(error) = value.as_object().and_then(json_error).filter(|e| e.contains('\n')) {
        out.push_str("\n\n");
        out.push_str(&error);
    }
    out
}

const TIMESTAMP_KEYS: [&str; 6] = ["time", "ts", "@timestamp", "timestamp", "t", "eventTime"];
const LEVEL_KEYS: [&str; 7] = ["level", "lvl", "severity", "log.level", "loglevel", "levelname", "@level"];
const MESSAGE_KEYS: [&str; 5] = ["msg", "message", "log", "text", "event"];
const LOGGER_KEYS: [&str; 7] = ["logger", "logger_name", "loggerName", "log.logger", "name", "component", "caller"];
const ERROR_KEYS: [&str; 5] = ["error", "err", "exception", "error.message", "error.type"];
const STACK_KEYS: [&str; 5] = ["stack", "stack_trace", "stacktrace", "error.stack_trace", "exception.stacktrace"];

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn json_level(value: &Value) -> Option<Level> {
    match value {
        Value::String(text) => level_from_token(text.as_bytes(), false),
        Value::Number(n) => level_from_number(n.as_i64()?),
        _ => None,
    }
}

/// Error text of a JSON record: the message-like keys first, then the stack-like ones, each
/// either a string or an object holding `message` / `stack`.
fn json_error(map: &Map<String, Value>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut add = |text: &str| {
        let text = text.trim_end();
        if !text.is_empty() && !parts.iter().any(|p| p.contains(text)) {
            parts.push(text.to_owned());
        }
    };
    for key in ERROR_KEYS.iter().chain(&STACK_KEYS) {
        match map.get(*key) {
            Some(Value::String(text)) => add(text),
            Some(Value::Object(inner)) => {
                let mut found = false;
                for key in ["message", "msg", "stack", "stack_trace", "stacktrace"] {
                    if let Some(Value::String(text)) = inner.get(key) {
                        add(text);
                        found = true;
                    }
                }
                if !found {
                    add(&Value::Object(inner.clone()).to_string());
                }
            }
            Some(Value::Null) | None => {}
            Some(other) => add(&other.to_string()),
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn parse_json(text: &str) -> Option<ParsedLine<'_>> {
    let map: Map<String, Value> = serde_json::from_str(text).ok()?;
    let mut used: Vec<&str> = Vec::with_capacity(8);
    let mut first = |keys: &'static [&'static str], accept: &dyn Fn(&Value) -> bool| {
        let key = *keys.iter().find(|key| map.get(**key).is_some_and(accept))?;
        used.push(key);
        map.get(key)
    };
    let scalar = |v: &Value| matches!(v, Value::String(_) | Value::Number(_));
    let mut level = first(&LEVEL_KEYS, &|v| json_level(v).is_some()).and_then(json_level);
    let timestamp = first(&TIMESTAMP_KEYS, &scalar).map(scalar_text);
    let message = first(&MESSAGE_KEYS, &|v| v.is_string()).map(scalar_text);
    let mut logger = first(&LOGGER_KEYS, &|v| v.is_string()).map(scalar_text);
    // ECS nests them: {"log": {"level": "warn", "logger": "x"}}.
    if let Some(Value::Object(log)) = map.get("log") {
        level = level.or_else(|| log.get("level").and_then(json_level));
        logger = logger.or_else(|| log.get("logger").and_then(Value::as_str).map(str::to_owned));
    }
    let error = json_error(&map);
    let mut fields = Vec::new();
    for (key, value) in &map {
        let consumed = used.contains(&key.as_str())
            || (error.is_some() && (ERROR_KEYS.contains(&key.as_str()) || STACK_KEYS.contains(&key.as_str())));
        if consumed {
            continue;
        }
        match value {
            Value::Object(inner) if !inner.is_empty() => {
                for (inner_key, inner_value) in inner {
                    fields.push((Cow::Owned(format!("{key}.{inner_key}")), Cow::Owned(scalar_text(inner_value))));
                }
            }
            other => fields.push((Cow::Owned(key.clone()), Cow::Owned(scalar_text(other)))),
        }
    }
    Some(ParsedLine {
        format: LineFormat::Json,
        level: level.unwrap_or_default(),
        timestamp: timestamp.map(Cow::Owned),
        logger: logger.map(Cow::Owned),
        message: Cow::Owned(message.unwrap_or_default()),
        error: error.map(Cow::Owned),
        fields,
    })
}

/// `[2026-12-16T01:02:03,456][WARN ][o.o.c.r.a.AllocationService] [node-1] message`.
fn parse_log4j(text: &str) -> Option<ParsedLine<'_>> {
    let (timestamp, rest) = text.strip_prefix('[')?.split_once(']')?;
    if !timestamp.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    let (level, rest) = rest.strip_prefix('[')?.split_once(']')?;
    let level = level_from_token(level.as_bytes(), false)?;
    let (logger, rest) = rest.strip_prefix('[')?.split_once(']')?;
    let rest = rest.trim_start();
    let (node, message) = match rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((node, message)) if !node.contains(' ') => (Some(node), message.trim_start()),
        _ => (None, rest),
    };
    Some(ParsedLine {
        format: LineFormat::Log4j,
        level,
        timestamp: Some(Cow::Borrowed(timestamp)),
        logger: Some(Cow::Borrowed(logger.trim())),
        message: Cow::Borrowed(message),
        error: None,
        fields: node.map(|node| (Cow::Borrowed("node"), Cow::Borrowed(node))).into_iter().collect(),
    })
}

/// `I1216 01:02:03.123456       1 controller.go:123] message`.
fn parse_klog(text: &str) -> Option<ParsedLine<'_>> {
    let level = klog_level(text.as_bytes())?;
    let (header, message) = text.split_once("] ").or_else(|| text.strip_suffix(']').map(|h| (h, "")))?;
    let mut parts = header[1..].split_ascii_whitespace();
    let (date, clock, _thread, source) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let timestamp = &header[1..1 + date.len() + 1 + clock.len()];
    Some(ParsedLine {
        format: LineFormat::Klog,
        level,
        timestamp: Some(Cow::Borrowed(timestamp)),
        logger: Some(Cow::Borrowed(source)),
        message: Cow::Borrowed(message),
        error: None,
        fields: Vec::new(),
    })
}

/// Splits `key=value key="quoted value"` pairs. `None` as soon as a token is not a pair.
fn logfmt_pairs(text: &str) -> Option<Vec<(&str, Cow<'_, str>)>> {
    let mut pairs = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let eq = rest.find('=')?;
        let key = &rest[..eq];
        if key.is_empty() || !key.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-' | b'@')) {
            return None;
        }
        let after = &rest[eq + 1..];
        let (value, tail) = if after.starts_with('"') {
            let end = string_end(after.as_bytes(), 1)?;
            let raw = &after[..=end];
            let value = match serde_json::from_str::<String>(raw) {
                Ok(unescaped) if unescaped.len() + 2 != raw.len() => Cow::Owned(unescaped),
                _ => Cow::Borrowed(&raw[1..raw.len() - 1]),
            };
            (value, &after[end + 1..])
        } else {
            let end = after.find(' ').unwrap_or(after.len());
            (Cow::Borrowed(&after[..end]), &after[end..])
        };
        if !tail.is_empty() && !tail.starts_with(' ') {
            return None;
        }
        pairs.push((key, value));
        rest = tail.trim_start();
    }
    Some(pairs)
}

fn parse_logfmt(text: &str) -> Option<ParsedLine<'_>> {
    let pairs = logfmt_pairs(text)?;
    // A lone `a=b` is more likely prose or an assignment than a logfmt record.
    if pairs.len() < 2 {
        return None;
    }
    let mut parsed = ParsedLine {
        format: LineFormat::Logfmt,
        level: Level::Unknown,
        timestamp: None,
        logger: None,
        message: Cow::Borrowed(""),
        error: None,
        fields: Vec::with_capacity(pairs.len()),
    };
    let mut has_message = false;
    for (key, value) in pairs {
        match key {
            "level" | "lvl" | "severity" if parsed.level == Level::Unknown => {
                match level_from_token(value.as_bytes(), false) {
                    Some(level) => parsed.level = level,
                    None => parsed.fields.push((Cow::Borrowed(key), value)),
                }
            }
            "msg" | "message" if !has_message => {
                has_message = true;
                parsed.message = value;
            }
            "ts" | "time" | "t" | "timestamp" if parsed.timestamp.is_none() => parsed.timestamp = Some(value),
            "logger" | "component" | "caller" if parsed.logger.is_none() => parsed.logger = Some(value),
            "err" | "error" if parsed.error.is_none() => parsed.error = Some(value),
            _ => parsed.fields.push((Cow::Borrowed(key), value)),
        }
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level_of(line: &str) -> Level {
        sniff(line.as_bytes()).level
    }

    #[test]
    fn sniffs_levels_of_plain_text() {
        let cases = [
            ("2026-12-16 01:02:03,456 INFO  [worker-3] com.example.Service - done", Level::Info),
            ("[2026-12-16T01:02:03,456][WARN ][o.o.c.r.a.AllocationService] [node-1] x", Level::Warn),
            ("[2026/12/16 01:02:03] [ info] [output:es:es.0] flushed", Level::Info),
            ("[2026/12/16 01:02:03] [error] [output:es:es.0] HTTP status=503", Level::Error),
            ("E1216 01:02:03.123456       1 reflector.go:158] Failed to watch", Level::Error),
            ("I1216 01:02:03.123456       1 controller.go:123] \"Syncing\" key=\"a/b\"", Level::Info),
            ("W1216 01:02:03.123456       1 warnings.go:70] deprecated", Level::Warn),
            ("F1216 01:02:03.123456       1 main.go:12] cannot start", Level::Fatal),
            ("ts=2026-12-16T01:02:03Z caller=main.go:1 level=warn msg=\"slow\"", Level::Warn),
            ("time=\"2026-12-16T01:02:03Z\" level=error msg=\"boom\"", Level::Error),
            ("level=crit msg=x", Level::Fatal),
            ("DEBUG:root:starting", Level::Debug),
            ("2026-12-16T01:02:03Z ERROR failed to connect", Level::Error),
            ("TRACE entering", Level::Trace),
            ("<warn> disk nearly full", Level::Warn),
            ("10.0.0.1 - - [16/Dec/2026:01:02:03 +0000] \"GET /error HTTP/1.1\" 200 12", Level::Unknown),
            ("no error was found, all information is fine", Level::Unknown),
            ("ERROR_COUNT=0 INFO-ish x.ERROR", Level::Unknown),
            ("just some text", Level::Unknown),
            ("", Level::Unknown),
        ];
        for (line, level) in cases {
            assert_eq!(level_of(line), level, "{line}");
        }
        // Only the head of a long line is searched.
        let far = format!("{} ERROR", "x".repeat(SNIFF_WINDOW));
        assert_eq!(level_of(&far), Level::Unknown);
    }

    #[test]
    fn sniffs_json_structurally_and_finds_the_level() {
        let cases = [
            (r#"{"level":"info","ts":1765846923.123,"msg":"ok"}"#, Level::Info),
            (r#"  {"msg":"spaces around", "lvl" : "WARN" }  "#, Level::Warn),
            (r#"{"@timestamp":"2026-12-16T01:02:03Z","log.level":"ERROR","message":"x"}"#, Level::Error),
            (r#"{"level":30,"time":1765846923123,"msg":"pino"}"#, Level::Info),
            (r#"{"level":50,"msg":"pino error"}"#, Level::Error),
            (r#"{"severity":"CRITICAL","message":"gcp"}"#, Level::Fatal),
            (r#"{"msg":"nested is ignored","ctx":{"level":"error"}}"#, Level::Unknown),
            (r#"{"msg":"a \"quoted\" } brace and level\":\"error","n":[1,{"a":"]"}]}"#, Level::Unknown),
            (r#"{"level":"nonsense","msg":"x"}"#, Level::Unknown),
            ("{}", Level::Unknown),
        ];
        for (line, level) in cases {
            let sniffed = sniff(line.as_bytes());
            assert!(sniffed.json, "{line}");
            assert_eq!(sniffed.level, level, "{line}");
            assert!(serde_json::from_str::<Value>(line).is_ok(), "the fixture itself is JSON: {line}");
        }
        for line in [
            r#"{"level":"info","msg":"cut off"#,
            r#"{"level":"info"} trailing"#,
            r#"{not json at all"#,
            r#"{"a":1}}"#,
            r#"{"unterminated":"string}"#,
            "{ERROR something in braces",
        ] {
            assert!(!sniff(line.as_bytes()).json, "{line}");
        }
        // A broken JSON line still gets a plain-text level.
        assert_eq!(level_of("{ERROR something in braces"), Level::Error);
    }

    #[test]
    fn recognises_continuation_lines() {
        for line in [
            "\tat org.opensearch.transport.TransportService.sendRequest(TransportService.java:123)",
            "    at Object.<anonymous> (/app/index.js:10:5)",
            "Caused by: java.lang.IllegalStateException: closed",
            "\t... 12 more",
            "... 3 more",
            "Suppressed: java.io.IOException: x",
            "at com.example.Main.main(Main.java:5)",
            "  File \"/app/main.py\", line 3, in <module>",
            "  \"key\": \"pretty printed json\",",
            "org.opensearch.transport.RemoteTransportException: [node-2][10.0.0.2:9300]",
            "java.lang.OutOfMemoryError",
        ] {
            assert!(sniff(line.as_bytes()).continuation, "{line:?}");
        }
        for line in [
            "ValueError: not dotted, so not taken for a Java exception",
            "com.example.Service started",
            "Traceback (most recent call last):",
            " 2026-12-16 01:02:03 padded but a record of its own",
            "  [2026-12-16T01:02:03,456][INFO ][x] padded log4j",
            "  ERROR indented but has a level",
            "",
            "   ",
            "attention: not a frame",
        ] {
            assert!(!sniff(line.as_bytes()).continuation, "{line:?}");
        }
    }

    #[test]
    fn strips_ansi_and_control_characters() {
        let mut scratch = Vec::new();
        let mut strip = |line: &str| String::from_utf8(strip_ansi(line.as_bytes(), &mut scratch).to_vec()).unwrap();
        assert_eq!(strip("plain\ttext"), "plain\ttext");
        assert_eq!(strip("\x1b[32mINFO\x1b[0m [x] \x1b[1;31mred\x1b[m done"), "INFO [x] red done");
        assert_eq!(strip("\x1b[38;2;255;100;0mtruecolor\x1b[0m"), "truecolor");
        assert_eq!(strip("\x1b]0;window title\x07after"), "after");
        assert_eq!(strip("\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ end"), "link end");
        assert_eq!(strip("progress\r 50%\x08\x08"), "progress 50%");
        assert_eq!(strip("\x1b(Bcharset"), "charset");
        assert_eq!(strip("dangling \x1b"), "dangling ");
        assert_eq!(strip("dangling csi \x1b[31"), "dangling csi ");
        assert_eq!(strip("caf\u{e9} \x1b[2Kunicode \u{1F600}"), "caf\u{e9} unicode \u{1F600}");
        // After stripping, the level is visible to the sniffer.
        let clean = strip("\x1b[33mWARN\x1b[0m slow request");
        assert_eq!(level_of(&clean), Level::Warn);
    }

    fn pairs(parsed: &ParsedLine<'_>) -> Vec<(String, String)> {
        parsed.fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn extracts_fields_from_each_json_schema() {
        // zap
        let zap = parse_line(
            r#"{"level":"info","ts":1765846923.123,"logger":"controller.pod","caller":"pod/reconcile.go:42","msg":"Reconciled","namespace":"team-a","duration":0.012,"retries":0}"#,
        );
        assert_eq!((zap.format, zap.level), (LineFormat::Json, Level::Info));
        assert_eq!(zap.timestamp.as_deref(), Some("1765846923.123"));
        assert_eq!(zap.logger.as_deref(), Some("controller.pod"));
        assert_eq!(zap.message, "Reconciled");
        assert_eq!(
            pairs(&zap),
            owned(&[
                ("caller", "pod/reconcile.go:42"),
                ("namespace", "team-a"),
                ("duration", "0.012"),
                ("retries", "0")
            ])
        );
        assert_eq!(zap.compact(), "Reconciled caller=pod/reconcile.go:42 namespace=team-a duration=0.012 retries=0");

        // ECS / logstash
        let ecs = parse_line(
            r#"{"@timestamp":"2026-12-16T01:02:03.456Z","log.level":"WARN","message":"slow query","logger_name":"o.o.s.SearchService","thread_name":"search-1","took_ms":5123,"tags":["a","b"]}"#,
        );
        assert_eq!(ecs.level, Level::Warn);
        assert_eq!(ecs.timestamp.as_deref(), Some("2026-12-16T01:02:03.456Z"));
        assert_eq!(ecs.logger.as_deref(), Some("o.o.s.SearchService"));
        assert_eq!(ecs.message, "slow query");
        assert_eq!(pairs(&ecs), owned(&[("thread_name", "search-1"), ("took_ms", "5123"), ("tags", r#"["a","b"]"#)]));

        // ECS, nested form
        let nested = parse_line(r#"{"log":{"level":"error","logger":"app.db"},"message":"lost","x":1}"#);
        assert_eq!((nested.level, nested.logger.as_deref()), (Level::Error, Some("app.db")));
        assert_eq!(nested.message, "lost");

        // pino / bunyan: numeric level, nested request, error object with a stack
        let pino = parse_line(
            r#"{"level":50,"time":1765846923123,"pid":17,"hostname":"api-1","name":"api","msg":"request failed","req":{"method":"GET","url":"/v1/items?id=1","headers":{"host":"x"}},"err":{"type":"Error","message":"boom","stack":"Error: boom\n    at handler (/app/a.js:1:2)"},"responseTime":12}"#,
        );
        assert_eq!(pino.level, Level::Error);
        assert_eq!(pino.logger.as_deref(), Some("api"));
        assert_eq!(pino.message, "request failed");
        assert_eq!(pino.error.as_deref(), Some("boom\nError: boom\n    at handler (/app/a.js:1:2)"));
        assert_eq!(
            pairs(&pino),
            owned(&[
                ("pid", "17"),
                ("hostname", "api-1"),
                ("req.method", "GET"),
                ("req.url", "/v1/items?id=1"),
                ("req.headers", r#"{"host":"x"}"#),
                ("responseTime", "12"),
            ])
        );
        assert_eq!(
            pino.compact(),
            r#"request failed pid=17 hostname=api-1 req.method=GET req.url="/v1/items?id=1" req.headers={"host":"x"} responseTime=12 error=boom"#
        );

        // GCP
        let gcp = parse_line(
            r#"{"severity":"ERROR","timestamp":"2026-12-16T01:02:03Z","message":"upstream reset","httpRequest":{"status":503},"stack_trace":"a\n\tat b"}"#,
        );
        assert_eq!((gcp.level, &*gcp.message), (Level::Error, "upstream reset"));
        assert_eq!(gcp.error.as_deref(), Some("a\n\tat b"));
        assert_eq!(pairs(&gcp), owned(&[("httpRequest.status", "503")]));

        // docker-style wrapper and a record with no message at all
        let wrapped = parse_line(r#"{"log":"plain text line","stream":"stderr","time":"2026-12-16T01:02:03Z"}"#);
        assert_eq!((&*wrapped.message, wrapped.level), ("plain text line", Level::Unknown));
        assert_eq!(pairs(&wrapped), owned(&[("stream", "stderr")]));
        let bare = parse_line(r#"{"user":"jo smith","ok":true,"n":null,"empty":""}"#);
        assert_eq!(bare.message, "");
        assert_eq!(bare.compact(), r#"user="jo smith" ok=true n=null empty="""#);

        // Not actually JSON: falls back to plain, never fails.
        let broken = parse_line(r#"{"level":"info","msg":"cut"#);
        assert_eq!(broken.format, LineFormat::Plain);
        assert_eq!(broken.message, r#"{"level":"info","msg":"cut"#);
    }

    #[test]
    fn parses_opensearch_log4j_lines() {
        let line = "[2026-12-16T01:02:03,456][WARN ][o.o.c.r.a.AllocationService] [logs-nodes-green-1] Cluster health status changed from [GREEN] to [YELLOW]";
        let parsed = parse_line(line);
        assert_eq!((parsed.format, parsed.level), (LineFormat::Log4j, Level::Warn));
        assert_eq!(parsed.timestamp.as_deref(), Some("2026-12-16T01:02:03,456"));
        assert_eq!(parsed.logger.as_deref(), Some("o.o.c.r.a.AllocationService"));
        assert_eq!(parsed.message, "Cluster health status changed from [GREEN] to [YELLOW]");
        assert_eq!(pairs(&parsed), owned(&[("node", "logs-nodes-green-1")]));
        assert_eq!(parsed.compact(), "Cluster health status changed from [GREEN] to [YELLOW] node=logs-nodes-green-1");

        // Without the node section the message is everything after the logger.
        let parsed = parse_line("[2026-12-16T01:02:03,456][INFO ][o.o.n.Node] [not a node] started");
        assert_eq!(parsed.message, "[not a node] started");
        assert!(parsed.fields.is_empty());
        // Bracketed text that is not this format stays plain.
        assert_eq!(parse_line("[main] starting [ok]").format, LineFormat::Plain);
        assert_eq!(parse_line("[2026/12/16 01:02:03] [ info] [output:es] done").format, LineFormat::Plain);
    }

    #[test]
    fn parses_klog_and_logfmt() {
        let klog = parse_line("E1216 01:02:03.123456       1 reflector.go:158] Failed to watch *v1.Pod: forbidden");
        assert_eq!((klog.format, klog.level), (LineFormat::Klog, Level::Error));
        assert_eq!(klog.timestamp.as_deref(), Some("1216 01:02:03.123456"));
        assert_eq!(klog.logger.as_deref(), Some("reflector.go:158"));
        assert_eq!(klog.message, "Failed to watch *v1.Pod: forbidden");

        let logfmt = parse_line(
            r#"ts=2026-12-16T01:02:03.456Z caller=head.go:123 level=info component=tsdb msg="head GC completed" duration=1.2ms note="a \"b\"""#,
        );
        assert_eq!((logfmt.format, logfmt.level), (LineFormat::Logfmt, Level::Info));
        assert_eq!(logfmt.timestamp.as_deref(), Some("2026-12-16T01:02:03.456Z"));
        assert_eq!(logfmt.logger.as_deref(), Some("head.go:123"));
        assert_eq!(logfmt.message, "head GC completed");
        assert_eq!(pairs(&logfmt), owned(&[("component", "tsdb"), ("duration", "1.2ms"), ("note", "a \"b\"")]));

        for plain in ["a=b", "x = y and z=1", "GET /a?b=c HTTP/1.1 200", "key=value trailing words"] {
            assert_eq!(parse_line(plain).format, LineFormat::Plain, "{plain}");
        }
    }

    #[test]
    fn expands_json_with_stable_key_order() {
        let line = r#"{"z":1,"a":{"y":[1,2],"b":null},"msg":"hi","stack_trace":"E: x\n\tat y"}"#;
        assert_eq!(
            expand_line(line),
            "{\n  \"z\": 1,\n  \"a\": {\n    \"y\": [\n      1,\n      2\n    ],\n    \"b\": null\n  },\n  \"msg\": \"hi\",\n  \"stack_trace\": \"E: x\\n\\tat y\"\n}\n\nE: x\n\tat y"
        );
        assert_eq!(expand_line(r#"{"a":1}"#), "{\n  \"a\": 1\n}");
        assert_eq!(expand_line("plain text"), "plain text");
        assert_eq!(expand_line("{broken"), "{broken");
    }

    #[test]
    fn level_names() {
        assert_eq!(Level::parse("WARNING"), Some(Level::Warn));
        assert_eq!(Level::parse(" err "), Some(Level::Error));
        assert_eq!(Level::parse("nope"), None);
        assert!(Level::Unknown < Level::Trace && Level::Error < Level::Fatal);
        for level in Level::ALL {
            assert_eq!(Level::from_bits(level as u8), level);
            assert!(level == Level::Unknown || Level::parse(level.label()) == Some(level));
        }
    }
}
