//! The detail side: one full object at a time.
//!
//! Tables never hold full objects; the detail pane fetches the one object it shows
//! ([`Session::get_object`]), keeps it fresh with a single-object watch
//! ([`Session::watch_object`]), renders it as YAML ([`to_yaml`]) and lists its events
//! ([`Session::object_events`]).

use std::cmp::Reverse;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::session::{
    ACCEPT_JSON, ActiveGuard, ByteStream, Core, Session, Task, WatchGauge, closed_error, status_error,
};
use crate::table::{TABLE_ACCEPT, TableDecoder, parse_rfc3339};
use crate::types::{ApiError, ApiErrorKind, Cell, ColumnDef, ObjectRef, ResourceType, Row, TypeKey, WatchStatus};
use crate::watch::{Backoff, LineBuffer, QUICK_END, idle_limit, list_url, push_param, watch_timeout_secs, watch_url};

/// Updates the consumer may lag behind; beyond that only the latest state is kept.
const CHANNEL_CAPACITY: usize = 8;
/// Refresh interval for types that support `get` but not `watch`.
const POLL_INTERVAL: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------------------------
// KubeObject
// ---------------------------------------------------------------------------------------------

/// A full API object as the server sent it. Key order is the server's (`preserve_order`).
#[derive(Clone, Debug, PartialEq)]
pub struct KubeObject {
    value: Value,
}

/// One entry of `metadata.ownerReferences`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerRef<'a> {
    pub api_version: &'a str,
    pub kind: &'a str,
    pub name: &'a str,
    pub uid: &'a str,
    pub controller: bool,
}

impl KubeObject {
    pub fn new(value: Value) -> Self {
        Self { value }
    }

    /// Parses a response body (the single parse of that body).
    pub fn from_slice(body: &[u8]) -> Result<Self, ApiError> {
        serde_json::from_slice(body).map(Self::new).map_err(|e| {
            ApiError::new(ApiErrorKind::Decode, None, format!("unexpected response from the API server: {e}"))
        })
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    fn meta_str(&self, field: &str) -> Option<&str> {
        self.value.get("metadata")?.get(field)?.as_str()
    }

    fn meta_strings(&self, field: &str) -> impl Iterator<Item = (&str, &str)> {
        self.value
            .get("metadata")
            .and_then(|m| m.get(field))
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| Some((key.as_str(), value.as_str()?)))
    }

    pub fn uid(&self) -> Option<&str> {
        self.meta_str("uid")
    }

    pub fn name(&self) -> Option<&str> {
        self.meta_str("name")
    }

    pub fn namespace(&self) -> Option<&str> {
        self.meta_str("namespace").filter(|ns| !ns.is_empty())
    }

    pub fn kind(&self) -> Option<&str> {
        self.value.get("kind")?.as_str()
    }

    pub fn api_version(&self) -> Option<&str> {
        self.value.get("apiVersion")?.as_str()
    }

    pub fn resource_version(&self) -> Option<&str> {
        self.meta_str("resourceVersion")
    }

    /// `metadata.creationTimestamp` as unix seconds.
    pub fn creation_timestamp(&self) -> Option<i64> {
        self.meta_str("creationTimestamp").and_then(parse_rfc3339)
    }

    /// `metadata.deletionTimestamp` as unix seconds; set while the object is terminating.
    pub fn deletion_timestamp(&self) -> Option<i64> {
        self.meta_str("deletionTimestamp").and_then(parse_rfc3339)
    }

    /// Labels in server order.
    pub fn labels(&self) -> impl Iterator<Item = (&str, &str)> {
        self.meta_strings("labels")
    }

    /// Annotations in server order.
    pub fn annotations(&self) -> impl Iterator<Item = (&str, &str)> {
        self.meta_strings("annotations")
    }

    pub fn owner_references(&self) -> Vec<OwnerRef<'_>> {
        self.value
            .get("metadata")
            .and_then(|m| m.get("ownerReferences"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|owner| OwnerRef {
                api_version: str_field(owner, "apiVersion"),
                kind: str_field(owner, "kind"),
                name: str_field(owner, "name"),
                uid: str_field(owner, "uid"),
                controller: owner.get("controller").and_then(Value::as_bool).unwrap_or(false),
            })
            .collect()
    }
}

fn str_field<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct YamlOptions {
    /// Omit `metadata.managedFields`.
    pub hide_managed_fields: bool,
    /// For `kind: Secret`, show `data` values base64-decoded where they are valid UTF-8.
    pub decode_secrets: bool,
}

/// Renders the object as block-style YAML in server key order.
///
/// The output parses back to the same data under both YAML 1.1 and 1.2: every string that a
/// parser could read as something else (`yes`, `123`, `null`, `1e3`, `""`, `a: b`, ...) is
/// double-quoted, and multi-line strings use literal block scalars where those are lossless.
pub fn to_yaml(obj: &KubeObject, opts: YamlOptions) -> String {
    let mut writer = YamlWriter {
        out: String::with_capacity(4096),
        hide_managed_fields: opts.hide_managed_fields,
        decode_secrets: opts.decode_secrets && obj.kind() == Some("Secret"),
    };
    match obj.value() {
        Value::Object(map) if writer.has_visible(map, Ctx::Top) => writer.map(map, 0, false, Ctx::Top),
        Value::Array(items) if !items.is_empty() => writer.seq(items, 0, false),
        other => writer.leaf(other, 2, false),
    }
    writer.out
}

/// Where in the document a mapping sits; only the places with special handling are told apart.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Top,
    Metadata,
    SecretData,
    Other,
}

struct YamlWriter {
    out: String,
    hide_managed_fields: bool,
    decode_secrets: bool,
}

impl YamlWriter {
    fn hidden(&self, ctx: Ctx, key: &str) -> bool {
        self.hide_managed_fields && ctx == Ctx::Metadata && key == "managedFields"
    }

    fn has_visible(&self, map: &Map<String, Value>, ctx: Ctx) -> bool {
        map.keys().any(|key| !self.hidden(ctx, key))
    }

    fn child(&self, ctx: Ctx, key: &str) -> Ctx {
        match (ctx, key) {
            (Ctx::Top, "metadata") => Ctx::Metadata,
            (Ctx::Top, "data") if self.decode_secrets => Ctx::SecretData,
            _ => Ctx::Other,
        }
    }

    fn pad(&mut self, indent: usize) {
        self.out.extend(std::iter::repeat_n(' ', indent));
    }

    /// Writes the entries of a non-empty mapping at `indent`. With `inline`, the first key
    /// continues the current line (after a sequence dash).
    fn map(&mut self, map: &Map<String, Value>, indent: usize, mut inline: bool, ctx: Ctx) {
        for (key, value) in map {
            if self.hidden(ctx, key) {
                continue;
            }
            if !inline {
                self.pad(indent);
            }
            inline = false;
            match string_style(key) {
                Style::Plain => self.out.push_str(key),
                _ => self.double_quoted(key),
            }
            self.out.push(':');
            let child = self.child(ctx, key);
            match value {
                Value::Object(inner) if self.has_visible(inner, child) => {
                    self.out.push('\n');
                    self.map(inner, indent + 2, false, child);
                }
                // Like kubectl, sequences sit at the indentation of their key.
                Value::Array(items) if !items.is_empty() => {
                    self.out.push('\n');
                    self.seq(items, indent, false);
                }
                other => {
                    self.out.push(' ');
                    self.leaf(other, indent + 2, ctx == Ctx::SecretData);
                }
            }
        }
    }

    fn seq(&mut self, items: &[Value], indent: usize, mut inline: bool) {
        for item in items {
            if !inline {
                self.pad(indent);
            }
            inline = false;
            self.out.push_str("- ");
            match item {
                Value::Object(inner) if !inner.is_empty() => self.map(inner, indent + 2, true, Ctx::Other),
                Value::Array(inner) if !inner.is_empty() => self.seq(inner, indent + 2, true),
                other => self.leaf(other, indent + 2, false),
            }
        }
    }

    /// Writes a scalar (or an empty collection) and ends the line. `block_indent` is where the
    /// lines of a block scalar go; `decode` marks the direct values of a Secret's `data`.
    fn leaf(&mut self, value: &Value, block_indent: usize, decode: bool) {
        match value {
            Value::Null => self.out.push_str("null\n"),
            Value::Bool(b) => self.out.push_str(if *b { "true\n" } else { "false\n" }),
            Value::Number(n) => {
                self.out.push_str(&n.to_string());
                self.out.push('\n');
            }
            Value::String(s) => match decode.then(|| decode_secret(s)).flatten() {
                Some(decoded) => self.string(&decoded, block_indent),
                None => self.string(s, block_indent),
            },
            Value::Object(_) => self.out.push_str("{}\n"),
            Value::Array(_) => self.out.push_str("[]\n"),
        }
    }

    fn string(&mut self, text: &str, block_indent: usize) {
        match string_style(text) {
            Style::Plain => self.out.push_str(text),
            Style::Double => self.double_quoted(text),
            Style::Block => return self.block(text, block_indent),
        }
        self.out.push('\n');
    }

    /// Literal block scalar. The chomping indicator records how the text ends: `|-` no final
    /// newline, `|` exactly one, `|+` several.
    fn block(&mut self, text: &str, indent: usize) {
        let (body, chomp) = match text.strip_suffix('\n') {
            None => (text, "-"),
            Some(body) if body.ends_with('\n') => (body, "+"),
            Some(body) => (body, ""),
        };
        self.out.push('|');
        self.out.push_str(chomp);
        self.out.push('\n');
        for line in body.split('\n') {
            if !line.is_empty() {
                self.pad(indent);
                self.out.push_str(line);
            }
            self.out.push('\n');
        }
    }

    fn double_quoted(&mut self, text: &str) {
        self.out.push('"');
        for c in text.chars() {
            match c {
                '"' => self.out.push_str("\\\""),
                '\\' => self.out.push_str("\\\\"),
                '\n' => self.out.push_str("\\n"),
                '\t' => self.out.push_str("\\t"),
                '\r' => self.out.push_str("\\r"),
                '\0' => self.out.push_str("\\0"),
                '\u{85}' => self.out.push_str("\\N"),
                '\u{2028}' => self.out.push_str("\\L"),
                '\u{2029}' => self.out.push_str("\\P"),
                c if needs_escape(c) => {
                    let code = c as u32;
                    self.out.push_str(&if code <= 0xff { format!("\\x{code:02X}") } else { format!("\\u{code:04X}") });
                }
                c => self.out.push(c),
            }
        }
        self.out.push('"');
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Style {
    Plain,
    Double,
    Block,
}

/// Characters YAML does not allow verbatim (C0/C1 controls, DEL, line/paragraph separators,
/// BOM and the two non-characters). All of these are in the BMP.
fn needs_escape(c: char) -> bool {
    matches!(c, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}')
}

fn string_style(text: &str) -> Style {
    if text.contains('\n') {
        // A literal block reproduces the text exactly unless it holds characters that need
        // escaping, has nothing but line breaks, or starts with a space (which YAML would take
        // for the block's indentation).
        let representable = !text.chars().any(|c| needs_escape(c) && c != '\n' && c != '\t');
        let first_line = text.split('\n').find(|line| !line.is_empty());
        return match first_line {
            Some(line) if representable && !line.starts_with([' ', '\t']) => Style::Block,
            _ => Style::Double,
        };
    }
    if plain_is_ambiguous(text) { Style::Double } else { Style::Plain }
}

/// Whether `text` (single line) would be misread, or rejected, as a plain scalar.
fn plain_is_ambiguous(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(first) = chars.next() else { return true };
    let second = chars.next();
    if first.is_whitespace() || text.ends_with(char::is_whitespace) || text.chars().any(needs_escape) {
        return true;
    }
    if text.contains(": ") || text.contains(" #") || text.ends_with(':') {
        return true;
    }
    match first {
        // Indicators that cannot start a plain scalar.
        ',' | '[' | ']' | '{' | '}' | '#' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`' => return true,
        // These may, unless followed by a space (or nothing): `- item`, `? key`, `: value`.
        '-' | '?' | ':' if second.is_none_or(char::is_whitespace) => return true,
        _ => {}
    }
    // Document markers, merge key and the YAML 1.1 value indicator.
    if text.starts_with("---") || text.starts_with("...") || text == "<<" || text == "=" {
        return true;
    }
    is_reserved_word(text) || looks_numeric(text)
}

/// null / boolean spellings of YAML 1.1 and 1.2, in any capitalisation.
fn is_reserved_word(text: &str) -> bool {
    const WORDS: [&str; 10] = ["null", "~", "true", "false", "yes", "no", "on", "off", "y", "n"];
    text.len() <= 5 && WORDS.iter().any(|word| text.eq_ignore_ascii_case(word))
}

/// Anything some YAML parser reads as a number or timestamp: integers (with `_`, `0x`, `0o`,
/// `0b`, leading zeros), floats, `.inf`/`.nan`, sexagesimals (`1:30`) and dates. Errs on the
/// side of quoting; `10.0.0.1`, `1Gi` and `100m` stay plain.
fn looks_numeric(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let bytes = unsigned.as_bytes();
    if unsigned.eq_ignore_ascii_case(".inf") || unsigned.eq_ignore_ascii_case(".nan") {
        return true;
    }
    let digits_follow = matches!(bytes, [b'0'..=b'9', ..] | [b'.', b'0'..=b'9', ..]);
    if !digits_follow {
        return false;
    }
    if let [b'0', b'x' | b'X' | b'o' | b'O' | b'b' | b'B', rest @ ..] = bytes {
        return !rest.is_empty() && rest.iter().all(|b| b.is_ascii_hexdigit() || *b == b'_');
    }
    // 2024-05-01 and 2024-05-01T12:30:00Z are timestamps in YAML 1.1.
    if let [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2, ..] = bytes
        && [y1, y2, y3, y4, m1, m2, d1, d2].iter().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    let numeric_chars =
        bytes.iter().all(|b| b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'e' | b'E' | b'+' | b'-' | b':'));
    let dots = bytes.iter().filter(|b| **b == b'.').count();
    numeric_chars && (dots <= 1 || bytes.contains(&b':'))
}

/// Base64-decodes a Secret value when the result is text. `None` for invalid base64 or binary
/// content, in which case the caller shows the original value.
fn decode_secret(encoded: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(encoded.trim_ascii()).ok()?;
    String::from_utf8(bytes).ok()
}

// ---------------------------------------------------------------------------------------------
// GET / events
// ---------------------------------------------------------------------------------------------

impl Session {
    /// Fetches one full object.
    pub async fn get_object(&self, r: &ObjectRef) -> Result<Arc<KubeObject>, ApiError> {
        let core = self.core().clone();
        let path = r.url_path();
        self.run(async move {
            let body = core.get(&path, ACCEPT_JSON).await?;
            KubeObject::from_slice(&body).map(Arc::new)
        })
        .await
    }

    /// The core/v1 events about `obj`, newest first, as a table (`Last Seen` and `First Seen`
    /// are live `Age` columns).
    pub async fn object_events(&self, obj: &KubeObject) -> Result<(Vec<ColumnDef>, Vec<Row>), ApiError> {
        let core = self.core().clone();
        let uid = obj.uid().map(str::to_owned);
        let namespace = obj.namespace().map(str::to_owned);
        self.run(async move {
            let uid =
                uid.ok_or_else(|| ApiError::new(ApiErrorKind::Other, None, "the object has no uid to find events by"))?;
            match list_events(&core, namespace.as_deref(), &uid).await {
                // Events about cluster-scoped objects are recorded in `default`; users without
                // cluster-wide event access can usually still read those.
                Err(e) if namespace.is_none() && e.kind == ApiErrorKind::Forbidden => {
                    list_events(&core, Some("default"), &uid).await
                }
                other => other,
            }
        })
        .await
    }
}

fn events_url(namespace: Option<&str>, uid: &str) -> String {
    let mut url = TypeKey::new("", "v1", "events").url_path(namespace);
    push_param(&mut url, "includeObject", "Object");
    push_param(&mut url, "fieldSelector", &format!("involvedObject.uid={uid}"));
    url
}

async fn list_events(core: &Core, namespace: Option<&str>, uid: &str) -> Result<(Vec<ColumnDef>, Vec<Row>), ApiError> {
    let base = events_url(namespace, uid);
    let mut decoder = TableDecoder::with_event_times();
    let mut rows = Vec::new();
    let mut continue_token: Option<String> = None;
    loop {
        let body = core.get(&list_url(&base, continue_token.as_deref()), TABLE_ACCEPT).await?;
        let page = decoder.decode_list(&body)?;
        rows.extend(page.rows);
        continue_token = page.continue_token;
        if continue_token.is_none() {
            break;
        }
    }
    let columns = decoder.columns().map(|c| c.to_vec()).unwrap_or_default();
    sort_newest_first(&columns, &mut rows);
    Ok((columns, rows))
}

fn sort_newest_first(columns: &[ColumnDef], rows: &mut [Row]) {
    let last_seen = columns.iter().position(|c| &*c.name == "Last Seen");
    rows.sort_by_key(|row| {
        let seen = match last_seen.and_then(|i| row.cells.get(i)) {
            Some(Cell::Time(time)) => Some(*time),
            _ => row.created,
        };
        Reverse(seen.unwrap_or(i64::MIN))
    });
}

// ---------------------------------------------------------------------------------------------
// Single-object watch
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum ObjectEvent {
    /// The object as of now (initial fetch and every change).
    Updated(Arc<KubeObject>),
    /// The object does not exist (any more). The watch keeps running and reports an
    /// `Updated` if an object of the same name appears again.
    Deleted,
    Status(WatchStatus),
}

/// A live view of one object. Dropping it stops the watch.
pub struct ObjectWatch {
    rx: mpsc::Receiver<ObjectEvent>,
    _task: Option<Task<()>>,
}

impl ObjectWatch {
    /// Next event; `None` once the watch has ended (after `WatchStatus::Failed`, or because
    /// the session was closed). Awaitable from any executor.
    pub async fn next(&mut self) -> Option<ObjectEvent> {
        self.rx.recv().await
    }

    /// An event that is already waiting, without blocking.
    pub fn try_next(&mut self) -> Option<ObjectEvent> {
        self.rx.try_recv().ok()
    }
}

impl Session {
    /// Follows one object: a LIST narrowed to its name (which, unlike a GET, yields a resource
    /// version a watch can start from however old the object is), then a watch, resumed and
    /// retried like table watches. Under backpressure only the latest state is delivered.
    pub fn watch_object(&self, ty: &ResourceType, r: &ObjectRef) -> ObjectWatch {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let mut watch_base = r.ty.url_path(r.namespace.as_deref());
        push_param(&mut watch_base, "fieldSelector", &format!("metadata.name={}", escape_selector_value(&r.name)));
        let engine = ObjectEngine {
            core: self.core().clone(),
            object_url: r.url_path(),
            watch_base,
            target: Target { namespace: r.namespace.clone(), name: r.name.clone() },
            api_version: r.ty.api_version(),
            kind: ty.kind.clone(),
            // Discovery leaves `verbs` empty only for hand-built types; assume those can watch.
            watchable: ty.verbs.is_empty() || ty.supports("watch"),
            tx: tx.clone(),
            backoff: Backoff::default(),
            latest: Latest::default(),
            live: false,
        };
        let task = self.spawn(engine.run());
        if task.is_none() {
            let _ = tx.try_send(ObjectEvent::Status(WatchStatus::Failed(closed_error())));
        }
        ObjectWatch { rx, _task: task }
    }
}

/// Escapes a field selector value the way the API server unescapes it (`\`, `,` and `=` are
/// the selector syntax; names of some kinds may contain them).
fn escape_selector_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | ',' | '=') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// The one object a single-object watch is about.
///
/// The watch asks for it with a `metadata.name` field selector, but whether that selector is
/// honoured is up to the server, and some aggregated APIs ignore it and answer with the whole
/// collection. Everything that comes back is therefore checked against the target, so the
/// detail pane can never show (or report as deleted) a different object than the one selected.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    namespace: Option<Arc<str>>,
    name: Arc<str>,
}

impl Target {
    fn matches(&self, object: &KubeObject) -> bool {
        // A namespaced collection URL already confines the answer to the namespace; an object
        // that names another one is still not ours.
        object.name() == Some(&*self.name)
            && match (self.namespace.as_deref(), object.namespace()) {
                (Some(expected), Some(actual)) => expected == actual,
                (None, Some(_)) => false,
                (_, None) => true,
            }
    }
}

/// One decoded line of a single-object watch stream.
#[derive(Debug, PartialEq)]
enum ObjectLine {
    Changed(KubeObject),
    /// The deleted object's last state.
    Deleted(KubeObject),
    Bookmark {
        resource_version: Option<String>,
    },
    Error(ApiError),
}

fn parse_object_line(line: &[u8]) -> Result<ObjectLine, ApiError> {
    #[derive(Deserialize)]
    struct Wire {
        #[serde(rename = "type")]
        ty: String,
        #[serde(default)]
        object: Value,
    }
    let Wire { ty, object } = serde_json::from_slice(line)
        .map_err(|e| ApiError::new(ApiErrorKind::Decode, None, format!("unexpected watch event: {e}")))?;
    let object = KubeObject::new(object);
    Ok(match ty.as_str() {
        "ADDED" | "MODIFIED" => ObjectLine::Changed(object),
        "DELETED" => ObjectLine::Deleted(object),
        "BOOKMARK" => ObjectLine::Bookmark { resource_version: version_of(&object) },
        "ERROR" => {
            let status = object.value();
            let code = status.get("code").and_then(Value::as_u64).and_then(|c| u16::try_from(c).ok()).unwrap_or(0);
            ObjectLine::Error(status_error(code, str_field(status, "message"), str_field(status, "reason")))
        }
        other => return Err(ApiError::new(ApiErrorKind::Decode, None, format!("unknown watch event type {other:?}"))),
    })
}

fn version_of(object: &KubeObject) -> Option<String> {
    object.resource_version().filter(|v| !v.is_empty()).map(str::to_owned)
}

/// Decodes a LIST narrowed to one name: the target object, if it is among the items, and the
/// list's version. Items that are not the target (a server that ignored the field selector)
/// are skipped.
fn parse_single_list(
    body: &[u8],
    api_version: &str,
    kind: &str,
    target: &Target,
) -> Result<(Option<KubeObject>, Option<String>), ApiError> {
    #[derive(Deserialize)]
    struct Wire {
        #[serde(default)]
        metadata: Value,
        #[serde(default)]
        items: Option<Vec<Value>>,
    }
    let Wire { metadata, items } = serde_json::from_slice(body).map_err(|e| {
        ApiError::new(ApiErrorKind::Decode, None, format!("unexpected response from the API server: {e}"))
    })?;
    let version = Some(str_field(&metadata, "resourceVersion")).filter(|v| !v.is_empty()).map(str::to_owned);
    let item = items.into_iter().flatten().map(KubeObject::new).find(|item| target.matches(item));
    let object = item.map(|item| match item.value {
        Value::Object(fields) if !(fields.contains_key("apiVersion") && fields.contains_key("kind")) => {
            // Typed lists leave these out of their items; put them where a GET has them.
            let mut complete = serde_json::Map::with_capacity(fields.len() + 2);
            complete.insert("apiVersion".to_owned(), api_version.into());
            complete.insert("kind".to_owned(), kind.into());
            complete.extend(fields.into_iter().filter(|(key, _)| key != "apiVersion" && key != "kind"));
            KubeObject::new(Value::Object(complete))
        }
        other => KubeObject::new(other),
    });
    Ok((object, version))
}

struct ConsumerGone;

enum StreamEnd {
    Ended,
    /// `410 Gone`: fetch the object again and watch from there.
    Refetch,
    Error(ApiError),
    ConsumerGone,
}

struct ObjectEngine {
    core: Arc<Core>,
    object_url: String,
    /// Collection URL with the `metadata.name` field selector.
    watch_base: String,
    /// What the selector asks for; every answer is checked against it.
    target: Target,
    /// List items of built-in kinds come without `apiVersion`/`kind`; these fill them in.
    api_version: String,
    kind: Arc<str>,
    watchable: bool,
    tx: mpsc::Sender<ObjectEvent>,
    backoff: Backoff,
    latest: Latest,
    live: bool,
}

/// The newest known state of the object, waiting for room in the channel.
#[derive(Default)]
struct Latest {
    /// Not yet handed to the consumer; overwritten by newer states (latest wins).
    pending: Option<ObjectEvent>,
    /// Resource version of the last `Updated` queued, to drop replays of the same state.
    delivered_version: Option<String>,
}

impl Latest {
    /// Records a new state and returns its resource version.
    fn changed(&mut self, object: KubeObject) -> Option<String> {
        let version = object.resource_version().filter(|v| !v.is_empty()).map(str::to_owned);
        if version.is_none() || version != self.delivered_version {
            self.delivered_version.clone_from(&version);
            self.pending = Some(ObjectEvent::Updated(Arc::new(object)));
        }
        version
    }

    fn deleted(&mut self) {
        self.delivered_version = None;
        self.pending = Some(ObjectEvent::Deleted);
    }
}

impl ObjectEngine {
    async fn run(mut self) {
        let _active = ActiveGuard::new(&self.core, WatchGauge::Object);
        let _: Result<(), ConsumerGone> = async {
            self.status(WatchStatus::Listing).await?;
            loop {
                let Some(resource_version) = self.fetch().await? else { return Ok(()) };
                if self.watchable {
                    if !self.watch(resource_version).await? {
                        return Ok(());
                    }
                } else {
                    self.status(WatchStatus::Live).await?;
                    self.sleep(POLL_INTERVAL).await?;
                }
            }
        }
        .await;
    }

    async fn status(&mut self, status: WatchStatus) -> Result<(), ConsumerGone> {
        let live = status == WatchStatus::Live;
        if live && self.live {
            return Ok(());
        }
        self.live = live;
        self.tx.send(ObjectEvent::Status(status)).await.map_err(|_| ConsumerGone)
    }

    async fn sleep(&self, duration: Duration) -> Result<(), ConsumerGone> {
        tokio::select! {
            _ = tokio::time::sleep(duration) => Ok(()),
            _ = self.tx.closed() => Err(ConsumerGone),
        }
    }

    async fn retry_or_fail(&mut self, error: ApiError) -> Result<bool, ConsumerGone> {
        if !error.retryable() {
            self.status(WatchStatus::Failed(error)).await?;
            return Ok(false);
        }
        let (attempt, retry_in) = self.backoff.next();
        self.status(WatchStatus::Retrying { error, attempt, retry_in }).await?;
        self.sleep(retry_in).await?;
        Ok(true)
    }

    async fn flush(&mut self) -> Result<(), ConsumerGone> {
        match self.latest.pending.take() {
            Some(event) => self.tx.send(event).await.map_err(|_| ConsumerGone),
            None => Ok(()),
        }
    }

    /// Fetches the object until that works. Returns the version to watch from (`Some(None)`
    /// when the server gave none), or `None` when the watch failed permanently.
    async fn fetch(&mut self) -> Result<Option<Option<String>>, ConsumerGone> {
        loop {
            let (object, version) = match self.fetch_once().await {
                Ok(fetched) => fetched,
                Err(error) => {
                    if !self.retry_or_fail(error).await? {
                        return Ok(None);
                    }
                    continue;
                }
            };
            match object {
                Some(object) => {
                    self.latest.changed(object);
                }
                None => self.latest.deleted(),
            }
            self.flush().await?;
            return Ok(Some(version));
        }
    }

    /// The object (if it exists) and the collection's resource version.
    ///
    /// An object's own `metadata.resourceVersion` is no good for starting a watch: for anything
    /// not modified recently it is older than the server's watch window and answered with
    /// `410 Gone`. A list's version is always current, so the object is read through a list
    /// narrowed to its name, as `kubectl get -w` does.
    async fn fetch_once(&self) -> Result<(Option<KubeObject>, Option<String>), ApiError> {
        match self.core.get(&self.watch_base, ACCEPT_JSON).await {
            Ok(body) => parse_single_list(&body, &self.api_version, &self.kind, &self.target),
            // RBAC that grants `get` on this one object but not `list`: a watch without a
            // version then starts by replaying the current state.
            Err(error) if error.kind == ApiErrorKind::Forbidden => {
                match self.core.get(&self.object_url, ACCEPT_JSON).await {
                    Ok(body) => Ok((Some(KubeObject::from_slice(&body)?).filter(|o| self.target.matches(o)), None)),
                    Err(error) if error.kind == ApiErrorKind::NotFound => Ok((None, None)),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Watches until a re-fetch is needed (`Ok(true)`) or the watch failed for good.
    async fn watch(&mut self, mut resource_version: Option<String>) -> Result<bool, ConsumerGone> {
        loop {
            let timeout_secs = watch_timeout_secs();
            // Without a version the server first replays the current state (if any) as ADDED.
            let url = watch_url(&self.watch_base, resource_version.as_deref(), timeout_secs);
            let opened = Instant::now();
            let end = match self.core.open_stream(&url, ACCEPT_JSON).await {
                Ok(mut stream) => {
                    self.status(WatchStatus::Live).await?;
                    self.pump(&mut stream, &mut resource_version, idle_limit(timeout_secs)).await
                }
                Err(error) if error.kind == ApiErrorKind::Gone => StreamEnd::Refetch,
                Err(error) => StreamEnd::Error(error),
            };
            self.backoff.reset_if_healthy(opened);
            if matches!(end, StreamEnd::ConsumerGone) {
                return Err(ConsumerGone);
            }
            self.flush().await?;
            match end {
                StreamEnd::ConsumerGone => return Err(ConsumerGone),
                StreamEnd::Refetch => {
                    // A server that calls even a fresh version expired must not be hammered.
                    if opened.elapsed() < QUICK_END {
                        let (_, delay) = self.backoff.next();
                        self.sleep(delay).await?;
                    }
                    return Ok(true);
                }
                StreamEnd::Error(error) if error.kind == ApiErrorKind::Decode => {
                    // Resuming would skip the event that failed to decode.
                    self.core.count_error();
                    let (attempt, retry_in) = self.backoff.next();
                    self.status(WatchStatus::Retrying { error, attempt, retry_in }).await?;
                    self.sleep(retry_in).await?;
                    return Ok(true);
                }
                StreamEnd::Error(error) => {
                    if !self.retry_or_fail(error).await? {
                        return Ok(false);
                    }
                }
                StreamEnd::Ended if opened.elapsed() < QUICK_END => {
                    let (_, delay) = self.backoff.next();
                    self.sleep(delay).await?;
                }
                StreamEnd::Ended => {}
            }
        }
    }

    async fn pump(
        &mut self,
        stream: &mut ByteStream,
        resource_version: &mut Option<String>,
        idle: Duration,
    ) -> StreamEnd {
        let ObjectEngine { core, tx, latest, target, .. } = self;
        let mut lines = LineBuffer::default();
        loop {
            tokio::select! {
                biased;
                permit = tx.reserve(), if latest.pending.is_some() => match permit {
                    Ok(permit) => {
                        if let Some(event) = latest.pending.take() {
                            permit.send(event);
                        }
                    }
                    Err(_) => return StreamEnd::ConsumerGone,
                },
                _ = tx.closed() => return StreamEnd::ConsumerGone,
                chunk = tokio::time::timeout(idle, stream.chunk()) => {
                    let chunk = match chunk {
                        Ok(Ok(Some(chunk))) => chunk,
                        Ok(Ok(None)) | Err(_) => return StreamEnd::Ended,
                        Ok(Err(error)) => return StreamEnd::Error(error),
                    };
                    let flow = lines.feed(&chunk, |line| {
                        core.stats.watch_events.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        match parse_object_line(line) {
                            // Events about other objects (a server ignoring the selector) still
                            // move the collection's version forward, and nothing else.
                            Ok(ObjectLine::Changed(object) | ObjectLine::Deleted(object)) if !target.matches(&object) => {
                                if let Some(version) = version_of(&object) {
                                    *resource_version = Some(version);
                                }
                            }
                            Ok(ObjectLine::Changed(object)) => {
                                if let Some(version) = latest.changed(object) {
                                    *resource_version = Some(version);
                                }
                            }
                            Ok(ObjectLine::Deleted(object)) => {
                                latest.deleted();
                                if let Some(version) = version_of(&object) {
                                    *resource_version = Some(version);
                                }
                            }
                            Ok(ObjectLine::Bookmark { resource_version: version }) => {
                                if version.is_some() {
                                    *resource_version = version;
                                }
                            }
                            Ok(ObjectLine::Error(error)) if error.kind == ApiErrorKind::Gone => {
                                return ControlFlow::Break(StreamEnd::Refetch);
                            }
                            Ok(ObjectLine::Error(error)) | Err(error) => return ControlFlow::Break(StreamEnd::Error(error)),
                        }
                        ControlFlow::Continue(())
                    });
                    match flow {
                        Ok(ControlFlow::Continue(())) => {}
                        Ok(ControlFlow::Break(end)) => return end,
                        Err(too_long) => return StreamEnd::Error(too_long.into_error()),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::ColumnKind;

    fn object(value: Value) -> KubeObject {
        KubeObject::new(value)
    }

    fn yaml(value: Value) -> String {
        to_yaml(&object(value), YamlOptions::default())
    }

    /// Parses our YAML with an independent parser and requires the original data back.
    fn assert_round_trip(value: &Value) {
        let text = to_yaml(&object(value.clone()), YamlOptions::default());
        let parsed: Value =
            serde_saphyr::from_str(&text).unwrap_or_else(|e| panic!("emitted invalid YAML: {e}\n---\n{text}"));
        assert_eq!(&parsed, value, "round trip changed the data\n---\n{text}");
    }

    #[test]
    fn accessors() {
        let obj = KubeObject::from_slice(
            br#"{"apiVersion":"apps/v1","kind":"ReplicaSet","metadata":{"name":"web-5d","namespace":"team-a","uid":"u-1",
              "resourceVersion":"42","creationTimestamp":"2024-05-01T12:30:00Z","deletionTimestamp":"2024-05-02T12:30:00Z",
              "labels":{"app":"web","tier":"fe","weird":7},"annotations":{"note":"hello"},
              "ownerReferences":[{"apiVersion":"apps/v1","kind":"Deployment","name":"web","uid":"u-0","controller":true,"blockOwnerDeletion":true},{"kind":"Other"}]},
              "spec":{"replicas":2}}"#,
        )
        .expect("valid object");
        assert_eq!(obj.uid(), Some("u-1"));
        assert_eq!(obj.name(), Some("web-5d"));
        assert_eq!(obj.namespace(), Some("team-a"));
        assert_eq!(obj.kind(), Some("ReplicaSet"));
        assert_eq!(obj.api_version(), Some("apps/v1"));
        assert_eq!(obj.resource_version(), Some("42"));
        assert_eq!(obj.creation_timestamp(), Some(1_714_566_600));
        assert_eq!(obj.deletion_timestamp(), Some(1_714_566_600 + 86_400));
        assert_eq!(obj.labels().collect::<Vec<_>>(), [("app", "web"), ("tier", "fe")]);
        assert_eq!(obj.annotations().collect::<Vec<_>>(), [("note", "hello")]);
        let owners = obj.owner_references();
        assert_eq!(
            owners[0],
            OwnerRef { api_version: "apps/v1", kind: "Deployment", name: "web", uid: "u-0", controller: true }
        );
        assert_eq!(owners[1], OwnerRef { api_version: "", kind: "Other", name: "", uid: "", controller: false });
        assert_eq!(obj.value()["spec"]["replicas"], 2);

        let bare = object(json!({"metadata": {"namespace": ""}}));
        assert_eq!((bare.uid(), bare.namespace(), bare.kind()), (None, None, None));
        assert!(bare.owner_references().is_empty());
        assert_eq!(bare.labels().count(), 0);
        assert_eq!(object(json!([1, 2])).name(), None);
        assert_eq!(KubeObject::from_slice(b"{").expect_err("invalid").kind, ApiErrorKind::Decode);
    }

    #[test]
    fn yaml_layout_matches_kubectl() {
        let value = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "web", "labels": {"app": "web"}, "annotations": {}, "finalizers": []},
            "spec": {
                "containers": [
                    {"name": "app", "image": "nginx:1.27", "args": ["--port=8080", "-v"], "ports": [{"containerPort": 8080}],
                     "resources": {"limits": {"cpu": "100m", "memory": "1Gi"}}},
                    {"name": "sidecar", "env": []}
                ],
                "nested": [[1, 2], [], [[true]]],
                "hostNetwork": false,
                "priority": 0,
                "ratio": 0.5,
                "nothing": null,
                "podIP": "10.0.0.1"
            }
        });
        let expected = "\
apiVersion: v1
kind: Pod
metadata:
  name: web
  labels:
    app: web
  annotations: {}
  finalizers: []
spec:
  containers:
  - name: app
    image: nginx:1.27
    args:
    - --port=8080
    - -v
    ports:
    - containerPort: 8080
    resources:
      limits:
        cpu: 100m
        memory: 1Gi
  - name: sidecar
    env: []
  nested:
  - - 1
    - 2
  - []
  - - - true
  hostNetwork: false
  priority: 0
  ratio: 0.5
  nothing: null
  podIP: 10.0.0.1
";
        assert_eq!(yaml(value.clone()), expected);
        assert_round_trip(&value);
    }

    #[test]
    fn yaml_keeps_server_key_order() {
        let obj = KubeObject::from_slice(br#"{"zeta":1,"alpha":{"m":1,"b":2,"a":3},"kind":"X"}"#).expect("valid");
        assert_eq!(to_yaml(&obj, YamlOptions::default()), "zeta: 1\nalpha:\n  m: 1\n  b: 2\n  a: 3\nkind: X\n");
    }

    #[test]
    fn yaml_quotes_ambiguous_scalars() {
        let quoted = [
            "",
            " ",
            "yes",
            "No",
            "ON",
            "off",
            "y",
            "N",
            "true",
            "False",
            "null",
            "NULL",
            "~",
            "123",
            "-1",
            "+7",
            "0",
            "007",
            "1.5",
            ".5",
            "1e3",
            "1E-3",
            "0x1F",
            "0o17",
            "0b101",
            "1_000",
            ".inf",
            "-.INF",
            ".NaN",
            "12:30:00",
            "2024-05-01",
            "2024-05-01T12:30:00Z",
            "a: b",
            "key:",
            "a #comment",
            "#comment",
            " leading",
            "trailing ",
            "- item",
            "-",
            "?",
            ": x",
            "[a]",
            "{a}",
            "&anchor",
            "*alias",
            "!tag",
            "|",
            ">",
            "'single'",
            "\"double\"",
            "%directive",
            "@at",
            "`tick`",
            ",comma",
            "---",
            "...",
            "<<",
            "=",
            "tab\there",
            "bell\u{7}",
            "nel\u{85}",
            "bom\u{feff}",
            "sep\u{2028}",
        ];
        for text in quoted {
            let out = yaml(json!({"v": text}));
            assert!(out.starts_with("v: \""), "{text:?} must be double-quoted, got {out:?}");
            assert_round_trip(&json!({"v": text, "list": [text]}));
            // The same rules protect keys.
            assert_round_trip(&json!({text: "value"}));
        }
        let plain = [
            "web",
            "nginx:1.27",
            "10.0.0.1",
            "1.2.3",
            "100m",
            "1Gi",
            "v1",
            "--port=8080",
            "-v",
            "a:b",
            "a#b",
            "team-a/web",
            "kubernetes.io/hostname",
            "héllo wörld",
            "日本語",
            "e3",
            "yesterday",
            "nullable",
            "\\\"",
            "+",
            ".",
            "..",
            "app=web,tier=fe",
            "https://example.com:8443/path?q=1",
            "it's",
            "say \"hi\"",
            "(parens)",
            "$VAR",
            "~/.kube",
            "a,b",
            "50%",
        ];
        for text in plain {
            assert_eq!(yaml(json!({"v": text})), format!("v: {text}\n"), "{text:?} should stay plain");
            assert_round_trip(&json!({"v": text, "list": [text], text: text}));
        }
        assert_eq!(
            yaml(json!({"v": "a\tb\u{1}\u{85}\u{2028}\u{feff}\\\"\r"})),
            "v: \"a\\tb\\x01\\N\\L\\uFEFF\\\\\\\"\\r\"\n"
        );
        // Numbers, booleans and null are emitted bare, so they stay what they are.
        assert_eq!(
            yaml(json!({"a": 123, "b": true, "c": null, "d": -1.5e-7, "e": 18446744073709551615u64})),
            "a: 123\nb: true\nc: null\nd: -1.5e-7\ne: 18446744073709551615\n"
        );
    }

    #[test]
    fn yaml_block_scalars() {
        assert_eq!(yaml(json!({"script": "#!/bin/sh\necho hi\n"})), "script: |\n  #!/bin/sh\n  echo hi\n");
        assert_eq!(yaml(json!({"a": {"b": "one\ntwo"}})), "a:\n  b: |-\n    one\n    two\n");
        assert_eq!(yaml(json!({"k": "one\n\ntwo\n\n\n", "next": 1})), "k: |+\n  one\n\n  two\n\n\nnext: 1\n");
        assert_eq!(yaml(json!({"l": ["x\ny\n", "z"]})), "l:\n- |\n  x\n  y\n- z\n");
        assert_eq!(yaml(json!({"l": [{"k": "x\n\ty: 1\n"}]})), "l:\n- k: |\n    x\n    \ty: 1\n");
        // Not representable as a literal block: leading space, only line breaks, control chars, CRLF.
        assert_eq!(yaml(json!({"v": " indented\nfirst"})), "v: \" indented\\nfirst\"\n");
        assert_eq!(yaml(json!({"v": "\n\n"})), "v: \"\\n\\n\"\n");
        assert_eq!(yaml(json!({"v": "a\r\nb"})), "v: \"a\\r\\nb\"\n");
        assert_eq!(yaml(json!({"multi\nline": 1})), "\"multi\\nline\": 1\n");

        for text in [
            "one\ntwo",
            "one\ntwo\n",
            "one\ntwo\n\n",
            "one\n\n\ntwo\n\n\n\n",
            "\nstarts blank",
            "\n\nstarts blank twice\n",
            "x\n  indented later\n\ttabbed\n",
            "trailing spaces  \n  \nend",
            "a: b\n- c\n# d\n---\n...\n",
            "k\n ",
            "é\n日本\n",
            " leading space\nx",
            "\tleading tab\nx",
            "\n",
            "\n\n\n",
            "a\r\nb\r\n",
            "bell\u{7}\nx",
            "x\n\u{85}y",
            "\"q\"\n'q'\n\\\n",
        ] {
            assert_round_trip(&json!({"v": text, "after": 1}));
            assert_round_trip(&json!({"outer": {"list": [text, {"k": text, "z": [text]}], "end": "e"}}));
            assert_round_trip(&json!([text, [text]]));
        }
    }

    #[test]
    fn yaml_round_trips_a_realistic_object() {
        let value = json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {
                "name": "cfg", "namespace": "team-a", "uid": "0f3a-1", "resourceVersion": "123456",
                "creationTimestamp": "2024-05-01T12:30:00Z",
                "annotations": {"kubectl.kubernetes.io/last-applied-configuration": "{\"apiVersion\":\"v1\",\"data\":{\"k\":\"v\"}}\n", "empty": "", "bool": "true", "n": "42"},
                "managedFields": [{"manager": "kubectl", "operation": "Apply", "time": "2024-05-01T12:30:00Z", "fieldsV1": {"f:data": {".": {}, "f:k": {}}}}]
            },
            "data": {"config.yaml": "server:\n  port: 8080\n  hosts:\n  - a\n  - b\n", "flag": "on", "version": "1.10", "empty.txt": "", "Makefile": "all:\n\tgo build ./...\n"},
            "binaryData": {},
            "immutable": false,
            "numbers": [0, -1, 1.5, 1e100, 9007199254740993i64],
            "deep": {"a": [{"b": [{"c": {"d": [[], {}, null, "x"]}}]}]}
        });
        assert_round_trip(&value);
        assert_round_trip(&json!({}));
        assert_round_trip(&json!([]));
        assert_round_trip(&json!("just a string"));
        assert_round_trip(&json!([{"a": 1}, [2, [3]], "x"]));
        assert_eq!(yaml(json!({})), "{}\n");
        assert_eq!(yaml(json!(null)), "null\n");
    }

    #[test]
    fn yaml_hides_managed_fields_only_under_metadata() {
        let obj = object(json!({
            "kind": "Pod",
            "metadata": {"name": "p", "managedFields": [{"manager": "kubelet"}]},
            "spec": {"managedFields": "kept"}
        }));
        let hidden = to_yaml(&obj, YamlOptions { hide_managed_fields: true, decode_secrets: false });
        assert_eq!(hidden, "kind: Pod\nmetadata:\n  name: p\nspec:\n  managedFields: kept\n");
        let shown = to_yaml(&obj, YamlOptions::default());
        assert!(shown.contains("  managedFields:\n  - manager: kubelet\n"));

        let only = object(json!({"metadata": {"managedFields": [1]}, "kind": "X"}));
        assert_eq!(
            to_yaml(&only, YamlOptions { hide_managed_fields: true, decode_secrets: false }),
            "metadata: {}\nkind: X\n"
        );
    }

    #[test]
    fn yaml_decodes_secrets() {
        let secret = object(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "s"},
            "data": {
                "user": "YWRtaW4=",
                "multi": "bGluZTEKbGluZTIK",
                "binary": "//79",
                "invalid": "not base64!!",
                "unpadded": "YWRtaW4",
                "empty": "",
                "number": 5,
                "yes": "eWVz"
            },
            "stringData": {"plain": "YWRtaW4="},
            "type": "Opaque"
        }));
        let opts = YamlOptions { hide_managed_fields: false, decode_secrets: true };
        assert_eq!(
            to_yaml(&secret, opts),
            "apiVersion: v1\nkind: Secret\nmetadata:\n  name: s\ndata:\n  user: admin\n  multi: |\n    line1\n    line2\n  binary: //79\n  invalid: not base64!!\n  unpadded: YWRtaW4\n  empty: \"\"\n  number: 5\n  \"yes\": \"yes\"\nstringData:\n  plain: YWRtaW4=\ntype: Opaque\n"
        );
        assert!(to_yaml(&secret, YamlOptions::default()).contains("  user: YWRtaW4=\n"));

        // Only Secrets are decoded.
        let config_map = object(json!({"kind": "ConfigMap", "data": {"user": "YWRtaW4="}}));
        assert_eq!(to_yaml(&config_map, opts), "kind: ConfigMap\ndata:\n  user: YWRtaW4=\n");
        // Odd shapes never panic.
        for value in [
            json!({"kind": "Secret", "data": "YWRtaW4="}),
            json!({"kind": "Secret", "data": ["YWRtaW4="]}),
            json!({"kind": "Secret", "data": null}),
        ] {
            let _ = to_yaml(&object(value), opts);
        }
        assert_eq!(decode_secret(" YWRtaW4=\n").as_deref(), Some("admin"));
        assert_eq!(decode_secret("===="), None);
    }

    #[test]
    fn object_watch_lines() {
        let added = br#"{"type":"ADDED","object":{"kind":"Pod","metadata":{"name":"p","uid":"u","resourceVersion":"7"},"spec":{"z":1,"a":2}}}"#;
        let ObjectLine::Changed(obj) = parse_object_line(added).expect("valid") else { panic!("changed") };
        assert_eq!((obj.name(), obj.resource_version()), (Some("p"), Some("7")));
        assert_eq!(
            to_yaml(&obj, YamlOptions::default()),
            "kind: Pod\nmetadata:\n  name: p\n  uid: u\n  resourceVersion: \"7\"\nspec:\n  z: 1\n  a: 2\n"
        );
        assert!(matches!(
            parse_object_line(br#"{"type":"MODIFIED","object":{"metadata":{}}}"#),
            Ok(ObjectLine::Changed(_))
        ));
        let ObjectLine::Deleted(gone) =
            parse_object_line(br#"{"type":"DELETED","object":{"metadata":{"name":"p","resourceVersion":"8"}}}"#)
                .expect("valid")
        else {
            panic!("deleted")
        };
        assert_eq!((gone.name(), version_of(&gone).as_deref()), (Some("p"), Some("8")));
        assert_eq!(version_of(&object(json!({"metadata": {"resourceVersion": ""}}))), None);
        assert_eq!(
            parse_object_line(br#"{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"9"}}}"#).expect("valid"),
            ObjectLine::Bookmark { resource_version: Some("9".into()) }
        );
        let gone = parse_object_line(
            br#"{"type":"ERROR","object":{"kind":"Status","code":410,"reason":"Expired","message":"too old"}}"#,
        );
        assert!(matches!(gone, Ok(ObjectLine::Error(ref e)) if e.kind == ApiErrorKind::Gone));
        let odd = parse_object_line(br#"{"type":"ERROR","object":{"code":"x","message":5}}"#);
        assert!(matches!(odd, Ok(ObjectLine::Error(ref e)) if e.kind == ApiErrorKind::Other));
        for bad in [&b"{"[..], b"{\"type\":\"NOPE\",\"object\":{}}", b"{\"object\":{}}", b"null"] {
            assert_eq!(parse_object_line(bad).expect_err("invalid").kind, ApiErrorKind::Decode);
        }
    }

    #[test]
    fn answers_are_checked_against_the_watched_object() {
        let target = Target { namespace: Some("team-a".into()), name: "web".into() };
        let named =
            |namespace: Option<&str>, name: &str| object(json!({"metadata": {"namespace": namespace, "name": name}}));
        assert!(target.matches(&named(Some("team-a"), "web")));
        assert!(target.matches(&named(None, "web")), "the URL already confines the namespace");
        assert!(!target.matches(&named(Some("team-b"), "web")));
        assert!(!target.matches(&named(Some("team-a"), "web-2")));
        assert!(!target.matches(&object(json!({"metadata": {}}))));
        let cluster_scoped = Target { namespace: None, name: "node-1".into() };
        assert!(cluster_scoped.matches(&named(None, "node-1")));
        assert!(!cluster_scoped.matches(&named(Some("team-a"), "node-1")));

        // A server that ignored `fieldSelector=metadata.name=web` and returned the collection.
        let list = br#"{"kind":"PodList","apiVersion":"v1","metadata":{"resourceVersion":"900"},"items":[
            {"metadata":{"name":"aaa","namespace":"team-a","uid":"u-a"}},
            {"metadata":{"name":"web","namespace":"team-b","uid":"u-other-ns"}},
            {"metadata":{"name":"web","namespace":"team-a","uid":"u-web"},"spec":{"x":1}},
            {"metadata":{"name":"zzz","namespace":"team-a","uid":"u-z"}}]}"#;
        let (found, version) = parse_single_list(list, "v1", "Pod", &target).expect("valid list");
        let found = found.expect("the watched object is in the list");
        assert_eq!((found.uid(), found.kind(), found.api_version()), (Some("u-web"), Some("Pod"), Some("v1")));
        assert_eq!(version.as_deref(), Some("900"));
        // Not there: absent, whatever else the list holds.
        let other = Target { namespace: Some("team-a".into()), name: "nope".into() };
        assert_eq!(parse_single_list(list, "v1", "Pod", &other).expect("valid list"), (None, Some("900".into())));
        let empty = br#"{"metadata":{"resourceVersion":"901"},"items":[]}"#;
        assert_eq!(parse_single_list(empty, "v1", "Pod", &target).expect("valid list"), (None, Some("901".into())));

        assert_eq!(escape_selector_value("web-1"), "web-1");
        assert_eq!(escape_selector_value(r"a,b=c\d"), r"a\,b\=c\\d");
    }

    #[test]
    fn event_urls_and_ordering() {
        assert_eq!(
            events_url(Some("team-a"), "0f3a-1"),
            "/api/v1/namespaces/team-a/events?includeObject=Object&fieldSelector=involvedObject.uid%3D0f3a-1"
        );
        assert_eq!(events_url(None, "u"), "/api/v1/events?includeObject=Object&fieldSelector=involvedObject.uid%3Du");

        let column = |name: &str, kind| ColumnDef {
            name: name.into(),
            kind,
            format: "".into(),
            description: "".into(),
            priority: 0,
        };
        let columns = [column("Last Seen", ColumnKind::Age), column("Reason", ColumnKind::Text)];
        let row = |uid: &str, seen: Cell, created| Row {
            uid: uid.into(),
            name: uid.into(),
            namespace: None,
            created,
            deleting: false,
            cells: Box::new([seen, Cell::Text("r".into())]),
        };
        let mut rows = vec![
            row("old", Cell::Time(100), None),
            row("unknown", Cell::Empty, None),
            row("new", Cell::Time(300), None),
            row("by-created", Cell::Empty, Some(200)),
        ];
        sort_newest_first(&columns, &mut rows);
        assert_eq!(rows.iter().map(|r| &*r.uid).collect::<Vec<_>>(), ["new", "by-created", "old", "unknown"]);
    }
}
