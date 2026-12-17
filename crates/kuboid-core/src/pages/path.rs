//! Field paths of page definitions: `.status.conditions[type=Ready].status`.
//!
//! ```text
//! path    = [ "$" ] *segment            ; "." alone is the current value
//! segment = "." key
//!         | "[" int "]"                 ; index; negative counts from the end
//!         | "[*]"                       ; every element of an array (or value of an object)
//!         | "[" key "=" lit "]"         ; first array element whose field `key` equals `lit`
//! key     = 1*( ALPHA / DIGIT / "_" / "-" ) | quoted
//! lit     = 1*( ALPHA / DIGIT / "_" / "-" / "." / "/" ) | quoted
//! quoted  = DQUOTE *( char | "\\" DQUOTE | "\\\\" ) DQUOTE
//! ```
//!
//! A path is relative to its scope (the object, or a table row); a leading `$` starts at the
//! object from any scope. Evaluation never fails: a missing key, an index out of range or a
//! type mismatch yields nothing. A path with `[*]` yields a list.

use std::fmt;

use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
enum Segment {
    Key(String),
    Index(i64),
    All,
    Find { key: String, literal: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    /// Starts at the object (`$`) rather than at the current scope.
    root: bool,
    segments: Vec<Segment>,
}

/// Why a path (or a template) could not be parsed. `column` is 1-based, in characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub column: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (column {})", self.message, self.column)
    }
}

/// What a path found.
#[derive(Clone, Debug, PartialEq)]
pub enum Found<'a> {
    Nothing,
    One(&'a Value),
    /// The path contains `[*]`: every match, in document order (possibly none).
    Many(Vec<&'a Value>),
}

impl<'a> Found<'a> {
    /// The value as JSON: the value itself, or an array of the matches. `None` for nothing.
    pub fn into_value(self) -> Option<Value> {
        match self {
            Found::Nothing => None,
            Found::One(value) => Some(value.clone()),
            Found::Many(values) => Some(Value::Array(values.into_iter().cloned().collect())),
        }
    }

    /// The single value found (not for `[*]` paths).
    pub fn one(&self) -> Option<&'a Value> {
        match self {
            Found::One(value) => Some(value),
            _ => None,
        }
    }

    /// Every value found: one, the matches of `[*]`, or none.
    pub fn all(self) -> Vec<&'a Value> {
        match self {
            Found::Nothing => Vec::new(),
            Found::One(value) => vec![value],
            Found::Many(values) => values,
        }
    }

    /// `when` / `unless`: anything but nothing, `null`, `false`, `0`, `""`, `[]` and `{}`.
    pub fn truthy(&self) -> bool {
        match self {
            Found::Nothing => false,
            Found::One(value) => truthy(value),
            Found::Many(values) => !values.is_empty(),
        }
    }
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// A scalar as it reads in a definition: strings verbatim, numbers and booleans printed.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

struct Parser<'a> {
    chars: Vec<char>,
    at: usize,
    /// Column of the first character of the path within the enclosing text (templates).
    offset: usize,
    _text: &'a str,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError { column: self.offset + self.at + 1, message: message.into() })
    }

    fn word(&mut self, extra: &[char]) -> String {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || extra.contains(&c)) {
            self.at += 1;
        }
        self.chars[start..self.at].iter().collect()
    }

    fn quoted(&mut self) -> Result<String, ParseError> {
        self.at += 1; // opening quote
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return self.error("unterminated quoted name"),
                Some('"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some('\\') => {
                    self.at += 1;
                    match self.peek() {
                        Some(c @ ('"' | '\\')) => out.push(c),
                        _ => return self.error("only \\\" and \\\\ can be escaped in a quoted name"),
                    }
                    self.at += 1;
                }
                Some(c) => {
                    out.push(c);
                    self.at += 1;
                }
            }
        }
    }

    /// A key or literal: quoted, or a bare word (which may also contain `extra`).
    fn name(&mut self, what: &str, extra: &[char]) -> Result<String, ParseError> {
        if self.peek() == Some('"') {
            return self.quoted();
        }
        let word = self.word(extra);
        if word.is_empty() {
            return match self.peek() {
                Some(c) => self.error(format!("expected {what}, found {c:?} (quote names containing dots or slashes)")),
                None => self.error(format!("expected {what}")),
            };
        }
        Ok(word)
    }

    fn bracket(&mut self) -> Result<Segment, ParseError> {
        self.at += 1; // [
        if self.peek() == Some('*') {
            self.at += 1;
            return self.close(Segment::All);
        }
        let start = self.at;
        let negative = self.peek() == Some('-');
        if negative {
            self.at += 1;
        }
        let digits_start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        if self.at > digits_start && self.peek() == Some(']') {
            let text: String = self.chars[start..self.at].iter().collect();
            return match text.parse() {
                Ok(index) => self.close(Segment::Index(index)),
                Err(_) => {
                    self.at = start;
                    self.error("index out of range")
                }
            };
        }
        self.at = start;
        let key = self.name("an index, `*` or `key=value`", &[])?;
        if self.peek() != Some('=') {
            return self.error("expected `=` (as in `[type=Ready]`) or `]`");
        }
        self.at += 1;
        let literal = self.name("a value", &['.', '/'])?;
        self.close(Segment::Find { key, literal })
    }

    fn close(&mut self, segment: Segment) -> Result<Segment, ParseError> {
        if self.peek() != Some(']') {
            return self.error("expected `]`");
        }
        self.at += 1;
        Ok(segment)
    }
}

impl Path {
    pub fn parse(text: &str) -> Result<Path, ParseError> {
        Self::parse_at(text, 0)
    }

    /// Parses `text`, reporting columns as if it started `offset` characters into a longer text.
    pub(super) fn parse_at(text: &str, offset: usize) -> Result<Path, ParseError> {
        let mut parser = Parser { chars: text.chars().collect(), at: 0, offset, _text: text };
        if parser.chars.is_empty() {
            return parser.error("empty path (use `.` for the current value)");
        }
        let root = parser.peek() == Some('$');
        if root {
            parser.at += 1;
        }
        let mut segments = Vec::new();
        // "." alone (or "$" alone) is the scope itself.
        if parser.chars[parser.at..] == ['.'] {
            return Ok(Path { root, segments });
        }
        while let Some(c) = parser.peek() {
            match c {
                '.' => {
                    parser.at += 1;
                    segments.push(Segment::Key(parser.name("a field name", &[])?));
                }
                '[' => segments.push(parser.bracket()?),
                c if parser.at == usize::from(root) => {
                    return parser.error(format!("a path starts with `.`, `[` or `$`, not {c:?}"));
                }
                c => return parser.error(format!("unexpected {c:?} (quote names containing dots or slashes)")),
            }
        }
        Ok(Path { root, segments })
    }

    /// Evaluates against `scope`; a `$` path starts at `root` instead.
    pub fn eval<'a>(&self, scope: &'a Value, root: &'a Value) -> Found<'a> {
        let mut current = vec![if self.root { root } else { scope }];
        // A path with `[*]` yields a list, even an empty one when a field before it is missing.
        let many = self.segments.contains(&Segment::All);
        for segment in &self.segments {
            let mut next = Vec::with_capacity(current.len());
            for value in current {
                match segment {
                    Segment::Key(key) => next.extend(value.get(key.as_str())),
                    Segment::Index(index) => {
                        if let Some(items) = value.as_array() {
                            let at = if *index < 0 { items.len() as i64 + index } else { *index };
                            next.extend(usize::try_from(at).ok().and_then(|at| items.get(at)));
                        }
                    }
                    Segment::All => match value {
                        Value::Array(items) => next.extend(items),
                        Value::Object(map) => next.extend(map.values()),
                        _ => {}
                    },
                    Segment::Find { key, literal } => {
                        let found = value.as_array().and_then(|items| {
                            items.iter().find(|item| {
                                item.get(key.as_str()).and_then(scalar_text).is_some_and(|text| text == *literal)
                            })
                        });
                        next.extend(found);
                    }
                }
            }
            current = next;
            if current.is_empty() {
                break;
            }
        }
        if many { Found::Many(current) } else { current.pop().map_or(Found::Nothing, Found::One) }
    }

    /// The last plain field name of the path (`.spec.replicas` → `replicas`), for default ids.
    pub fn leaf(&self) -> Option<&str> {
        self.segments.iter().rev().find_map(|segment| match segment {
            Segment::Key(key) => Some(key.as_str()),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn object() -> Value {
        json!({
            "metadata": {
                "name": "api",
                "labels": {"app.kubernetes.io/name": "api", "tier": "backend"},
                "generation": 4
            },
            "spec": {
                "replicas": 3,
                "paused": false,
                "rules": [
                    {"host": "a.example.com", "http": {"paths": [
                        {"path": "/", "backend": {"service": {"name": "web"}}},
                        {"path": "/api", "backend": {"service": {"name": "api"}}}
                    ]}},
                    {"host": "b.example.com", "http": {"paths": [{"path": "/", "backend": {"service": {"name": "b"}}}]}},
                    {"host": "c.example.com"}
                ],
                "empty": [], "none": null, "text": ""
            },
            "status": {
                "conditions": [
                    {"type": "Available", "status": "True"},
                    {"type": "Ready", "status": "False", "observedGeneration": 4}
                ],
                "containerStatuses": [{"name": "app"}, {"name": "sidecar"}]
            }
        })
    }

    fn one(path: &str, value: &Value) -> Option<Value> {
        Path::parse(path).unwrap_or_else(|e| panic!("{path}: {e}")).eval(value, value).one().cloned()
    }

    fn many(path: &str, value: &Value) -> Vec<Value> {
        match Path::parse(path).unwrap_or_else(|e| panic!("{path}: {e}")).eval(value, value) {
            Found::Many(values) => values.into_iter().cloned().collect(),
            other => panic!("{path}: expected a list, got {other:?}"),
        }
    }

    #[test]
    fn keys_indexes_and_filters() {
        let o = object();
        assert_eq!(one(".metadata.name", &o), Some(json!("api")));
        assert_eq!(one("$.metadata.name", &o), Some(json!("api")));
        assert_eq!(one(".spec.replicas", &o), Some(json!(3)));
        assert_eq!(one(r#".metadata.labels."app.kubernetes.io/name""#, &o), Some(json!("api")));
        assert_eq!(one(r#".metadata."labels".tier"#, &o), Some(json!("backend")));
        assert_eq!(one(".status.containerStatuses[0].name", &o), Some(json!("app")));
        assert_eq!(one(".status.containerStatuses[-1].name", &o), Some(json!("sidecar")));
        assert_eq!(one(".status.containerStatuses[-2].name", &o), Some(json!("app")));
        assert_eq!(one(".status.conditions[type=Ready].status", &o), Some(json!("False")));
        assert_eq!(
            one(".status.conditions[observedGeneration=4].type", &o),
            Some(json!("Ready")),
            "numbers compare as printed"
        );
        assert_eq!(
            one(r#".spec.rules[host="b.example.com"].http.paths[0].backend.service.name"#, &o),
            Some(json!("b"))
        );
        assert_eq!(
            one(".spec.rules[host=a.example.com].http.paths[path=/api].backend.service.name", &o),
            Some(json!("api"))
        );
        assert_eq!(one(".", &o), Some(o.clone()));
        assert_eq!(one("$", &o), Some(o.clone()));
        assert_eq!(one("[0]", &json!(["x"])), Some(json!("x")));
    }

    #[test]
    fn wildcards_yield_lists() {
        let o = object();
        assert_eq!(
            many(".spec.rules[*].host", &o),
            [json!("a.example.com"), json!("b.example.com"), json!("c.example.com")]
        );
        assert_eq!(
            many(".spec.rules[*].http.paths[*].backend.service.name", &o),
            [json!("web"), json!("api"), json!("b")],
            "rules without paths contribute nothing"
        );
        assert_eq!(many(".metadata.labels[*]", &o), [json!("api"), json!("backend")], "values of an object");
        assert_eq!(many(".spec.empty[*]", &o), Vec::<Value>::new());
        assert_eq!(many(".spec.missing[*].x", &o), Vec::<Value>::new());
        assert_eq!(many(".spec.replicas[*]", &o), Vec::<Value>::new(), "a scalar has no elements");
        let found = Path::parse(".spec.rules[*].host").expect("valid").eval(&o, &o);
        assert_eq!(found.clone().into_value(), Some(json!(["a.example.com", "b.example.com", "c.example.com"])));
        assert_eq!(found.all().len(), 3);
    }

    #[test]
    fn missing_keys_and_type_mismatches_yield_nothing() {
        let o = object();
        for path in [
            ".nope",
            ".metadata.nope.deeper",
            ".metadata.name.deeper",
            ".spec.replicas[0]",
            ".status.containerStatuses[2]",
            ".status.containerStatuses[-3]",
            ".status.conditions[type=Nope].status",
            ".metadata[type=Ready]",
            ".spec.rules.host",
        ] {
            assert_eq!(one(path, &o), None, "{path}");
            assert_eq!(Path::parse(path).expect("valid").eval(&o, &o), Found::Nothing, "{path}");
        }
    }

    #[test]
    fn scope_and_root() {
        let o = object();
        let row = &o["spec"]["rules"][0];
        let eval = |path: &str| Path::parse(path).expect("valid").eval(row, &o).one().cloned();
        assert_eq!(eval(".host"), Some(json!("a.example.com")));
        assert_eq!(eval("$.metadata.name"), Some(json!("api")));
        assert_eq!(eval(".metadata.name"), None, "relative to the row");
        assert_eq!(eval("."), Some(row.clone()));
    }

    #[test]
    fn truthiness() {
        let o = object();
        let truthy = |path: &str| Path::parse(path).expect("valid").eval(&o, &o).truthy();
        assert!(truthy(".metadata.name") && truthy(".spec.replicas") && truthy(".spec.rules") && truthy(".metadata"));
        assert!(truthy(".spec.rules[*].host"));
        for path in [".spec.paused", ".spec.empty", ".spec.none", ".spec.text", ".nope", ".spec.empty[*]"] {
            assert!(!truthy(path), "{path}");
        }
        assert!(!super::truthy(&json!(0)) && !super::truthy(&json!({})) && super::truthy(&json!(0.5)));
    }

    #[test]
    fn parse_errors_name_their_column() {
        let error = |path: &str| Path::parse(path).expect_err(path);
        assert_eq!(error("").column, 1);
        assert_eq!(error("metadata.name").column, 1);
        assert!(error("metadata.name").message.contains("starts with"));
        assert_eq!(error(".metadata..name").column, 11);
        assert_eq!(error(".metadata.labels.app.kubernetes.io/name").column, 35, "the slash needs quoting");
        assert!(error(".metadata.labels.app.kubernetes.io/name").message.contains("quote"));
        assert_eq!(error(".a[").column, 4);
        assert_eq!(error(".a[1").column, 5);
        assert_eq!(error(".a[x]").column, 5);
        assert!(error(".a[x]").message.contains('='));
        assert_eq!(error(".a[type=]").column, 9);
        assert_eq!(error(".a[*").column, 5);
        assert_eq!(error(r#".a."unterminated"#).column, 17);
        assert_eq!(error(r#".a."bad\n""#).column, 9);
        assert_eq!(error(".a.").column, 4);
        assert_eq!(error(".a b").column, 3);
        assert_eq!(error("$x").column, 2);
        assert_eq!(error(".a[99999999999999999999]").column, 4);
        let shifted = Path::parse_at(".a..b", 10).expect_err("invalid");
        assert_eq!(shifted.column, 14);
        assert_eq!(
            shifted.to_string(),
            "expected a field name, found '.' (quote names containing dots or slashes) (column 14)"
        );
    }

    #[test]
    fn leaf_names() {
        assert_eq!(Path::parse(".spec.nodePools").expect("valid").leaf(), Some("nodePools"));
        assert_eq!(Path::parse(".status.conditions[type=Ready]").expect("valid").leaf(), Some("conditions"));
        assert_eq!(Path::parse(".").expect("valid").leaf(), None);
    }
}
