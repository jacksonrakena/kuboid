//! `meta.k8s.io/v1` Table wire types and their conversion into [`Row`]s.
//!
//! The API server renders the same columns `kubectl get` prints when asked for
//! `Accept: application/json;as=Table;v=v1;g=meta.k8s.io`. With `includeObject=Metadata` each row
//! carries only the object's metadata, so a table of 50k pods costs a few interned strings per
//! row instead of 50k full JSON objects.
//!
//! Decoding rules:
//! * Each response body / watch line is parsed exactly once, straight from the bytes into
//!   borrowed structs; nothing is routed through `serde_json::Value` and everything outside the
//!   handful of metadata fields we need is skipped by the parser.
//! * Cell text is interned per watch ([`Interner`]), so the thousands of `Running`, node names
//!   and namespaces in a table share one allocation each.
//! * Servers that ignore the Table `Accept` header (some aggregated APIs) answer with a plain
//!   list / plain objects; those decode into synthesized `Name` / `Age` columns.

use std::borrow::Cow;
use std::cell::Cell as Flag;
use std::fmt;
use std::sync::Arc;

use rustc_hash::FxHashSet;
use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use crate::session::status_error;
use crate::types::{ApiError, ApiErrorKind, Cell, ColumnDef, ColumnKind, OWNER_COLUMN, OWNER_FORMAT, Row, TableQuery};

/// `Accept` value for list and watch requests: Table if the server can, plain JSON otherwise.
pub const TABLE_ACCEPT: &str = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json";

// ---------------------------------------------------------------------------------------------
// Interner
// ---------------------------------------------------------------------------------------------

/// Deduplicates strings so equal values share one `Arc<str>`.
///
/// Entries nobody else references any more (rows were replaced or removed) are dropped once the
/// table has doubled since the last sweep, so a long-lived watch over churning data stays bounded.
#[derive(Default)]
pub struct Interner {
    set: FxHashSet<Arc<str>>,
    sweep_at: usize,
}

impl Interner {
    const MIN_SWEEP: usize = 4096;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern(&mut self, text: &str) -> Arc<str> {
        if let Some(existing) = self.set.get(text) {
            return existing.clone();
        }
        if self.set.len() >= self.sweep_at.max(Self::MIN_SWEEP) {
            self.set.retain(|s| Arc::strong_count(s) > 1);
            self.sweep_at = self.set.len() * 2;
        }
        let interned: Arc<str> = Arc::from(text);
        self.set.insert(interned.clone());
        interned
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }
}

// ---------------------------------------------------------------------------------------------
// Wire types (borrowed from the response bytes)
// ---------------------------------------------------------------------------------------------

/// A JSON string borrowed from the input when it has no escapes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Str<'a>(Cow<'a, str>);

impl<'de: 'a, 'a> Deserialize<'de> for Str<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;
        impl<'de> Visitor<'de> for StrVisitor {
            type Value = Str<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(Str(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Str(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Str(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(StrVisitor)
    }
}

/// Accepts any JSON value and keeps it only if it is the wanted scalar. Used for fields that
/// share a name with unrelated fields of arbitrary objects in the plain-object fallback
/// (`message`, `code`, `series`, ...), where a type mismatch must not fail the whole response.
trait LenientScalar: Sized {
    fn from_str(_: &str) -> Option<Self> {
        None
    }
    fn from_u64(_: u64) -> Option<Self> {
        None
    }
    /// Field of interest when the value is an object (only [`SeriesTime`] uses this).
    const MAP_KEY: Option<&'static str> = None;
}

struct Lenient<T>(Option<T>);

impl<T> Default for Lenient<T> {
    fn default() -> Self {
        Lenient(None)
    }
}

impl<'de, T: LenientScalar> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct AnyVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: LenientScalar> Visitor<'de> for AnyVisitor<T> {
            type Value = Lenient<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any value")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Lenient(T::from_str(v)))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Lenient(T::from_u64(v)))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(Lenient(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(Lenient(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Lenient(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Lenient(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Lenient(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut found = None;
                while let Some(key) = map.next_key::<Str>()? {
                    if Some(&*key.0) == T::MAP_KEY {
                        found = map.next_value::<Lenient<T>>()?.0;
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(Lenient(found))
            }
        }
        deserializer.deserialize_any(AnyVisitor(std::marker::PhantomData))
    }
}

/// An RFC 3339 timestamp as unix seconds.
struct Timestamp(i64);

impl LenientScalar for Timestamp {
    fn from_str(text: &str) -> Option<Self> {
        parse_rfc3339(text).map(Timestamp)
    }
}

/// `events.k8s.io` `series: { lastObservedTime }`.
struct SeriesTime(i64);

impl LenientScalar for SeriesTime {
    fn from_str(text: &str) -> Option<Self> {
        parse_rfc3339(text).map(SeriesTime)
    }
    const MAP_KEY: Option<&'static str> = Some("lastObservedTime");
}

impl LenientScalar for String {
    fn from_str(text: &str) -> Option<Self> {
        Some(text.to_owned())
    }
}

impl LenientScalar for u16 {
    fn from_u64(v: u64) -> Option<Self> {
        u16::try_from(v).ok()
    }
}

thread_local! {
    /// What the decoder running on this thread wants from `metadata` beyond the basics: a set
    /// of [`WANT_LABELS`] / [`WANT_OWNERS`]. Zero (the default, and every cluster-wide table)
    /// makes both fields skip their value like any unknown field.
    static WANTED: Flag<u8> = const { Flag::new(0) };
}

const WANT_LABELS: u8 = 1;
const WANT_OWNERS: u8 = 2;

/// Sets [`WANTED`] for the duration of one `serde_json::from_slice`.
struct Wanting(u8);

impl Wanting {
    fn new(wanted: u8) -> Self {
        Wanting(WANTED.replace(wanted))
    }
}

impl Drop for Wanting {
    fn drop(&mut self) {
        WANTED.set(self.0);
    }
}

/// `metadata.labels`, kept (borrowed) only when the decoder asked for label columns.
#[derive(Default)]
struct LabelsWire<'a>(Vec<(Str<'a>, Str<'a>)>);

impl<'de: 'a, 'a> Deserialize<'de> for LabelsWire<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LabelsVisitor;
        impl<'de> Visitor<'de> for LabelsVisitor {
            type Value = LabelsWire<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a label map")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LabelsWire(Vec::new()))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut labels = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(key) = map.next_key::<Str>()? {
                    labels.push((key, map.next_value::<Str>()?));
                }
                Ok(LabelsWire(labels))
            }
        }
        if WANTED.get() & WANT_LABELS == 0 {
            IgnoredAny::deserialize(deserializer)?;
            return Ok(LabelsWire(Vec::new()));
        }
        deserializer.deserialize_any(LabelsVisitor)
    }
}

/// The uids of `metadata.ownerReferences`, kept only when the query asks for the owner column.
#[derive(Default)]
struct OwnersWire<'a>(Vec<Str<'a>>);

impl<'de: 'a, 'a> Deserialize<'de> for OwnersWire<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct OwnerWire<'a> {
            #[serde(borrow)]
            uid: Option<Str<'a>>,
        }
        if WANTED.get() & WANT_OWNERS == 0 {
            IgnoredAny::deserialize(deserializer)?;
            return Ok(OwnersWire(Vec::new()));
        }
        let owners = Option::<Vec<OwnerWire<'a>>>::deserialize(deserializer)?.unwrap_or_default();
        Ok(OwnersWire(owners.into_iter().filter_map(|owner| owner.uid).collect()))
    }
}

/// `ObjectMeta` / `ListMeta`, reduced to what tables need. Everything else (annotations,
/// managedFields, ... and, unless the query asks for them, labels and owner references) is
/// skipped without allocating.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct MetaWire<'a> {
    #[serde(borrow)]
    labels: LabelsWire<'a>,
    #[serde(borrow)]
    owner_references: OwnersWire<'a>,
    #[serde(borrow)]
    name: Option<Str<'a>>,
    #[serde(borrow)]
    namespace: Option<Str<'a>>,
    #[serde(borrow)]
    uid: Option<Str<'a>>,
    creation_timestamp: Lenient<Timestamp>,
    deletion_timestamp: Option<IgnoredAny>,
    #[serde(borrow)]
    resource_version: Option<Str<'a>>,
    #[serde(borrow, rename = "continue")]
    continue_token: Option<Str<'a>>,
    remaining_item_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColumnWire<'a> {
    #[serde(borrow)]
    name: Str<'a>,
    #[serde(borrow, rename = "type", default)]
    ty: Str<'a>,
    #[serde(borrow, default)]
    format: Str<'a>,
    #[serde(borrow, default)]
    description: Str<'a>,
    #[serde(default)]
    priority: i32,
}

#[derive(Deserialize)]
struct RowWire<'a> {
    #[serde(borrow, default)]
    cells: Vec<CellWire<'a>>,
    #[serde(borrow, default)]
    object: Option<ObjectWire<'a>>,
}

/// The object attached to a row (`PartialObjectMetadata`, or the full object for events), or a
/// plain object in the non-Table fallback.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ObjectWire<'a> {
    #[serde(borrow)]
    metadata: MetaWire<'a>,
    // Event timing, present only when the row object is a full core/v1 or events.k8s.io Event.
    last_timestamp: Lenient<Timestamp>,
    first_timestamp: Lenient<Timestamp>,
    deprecated_last_timestamp: Lenient<Timestamp>,
    deprecated_first_timestamp: Lenient<Timestamp>,
    event_time: Lenient<Timestamp>,
    series: Lenient<SeriesTime>,
}

impl ObjectWire<'_> {
    fn last_seen(&self) -> Option<i64> {
        let last = self.series.0.as_ref().map(|t| t.0);
        let last = last.or(self.last_timestamp.0.as_ref().map(|t| t.0));
        let last = last.or(self.deprecated_last_timestamp.0.as_ref().map(|t| t.0));
        last.or(self.event_time.0.as_ref().map(|t| t.0)).or(self.metadata.creation_timestamp.0.as_ref().map(|t| t.0))
    }

    fn first_seen(&self) -> Option<i64> {
        let first = self.first_timestamp.0.as_ref().map(|t| t.0);
        let first = first.or(self.deprecated_first_timestamp.0.as_ref().map(|t| t.0));
        first.or(self.event_time.0.as_ref().map(|t| t.0)).or(self.metadata.creation_timestamp.0.as_ref().map(|t| t.0))
    }
}

/// A list response: a Table (`columnDefinitions` + `rows`) or a plain list (`items`).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ListWire<'a> {
    #[serde(borrow)]
    metadata: MetaWire<'a>,
    #[serde(borrow)]
    column_definitions: Option<Vec<ColumnWire<'a>>>,
    #[serde(borrow)]
    rows: Option<Vec<RowWire<'a>>>,
    #[serde(borrow)]
    items: Option<Vec<ObjectWire<'a>>>,
}

#[derive(Deserialize)]
struct WatchLineWire<'a> {
    #[serde(borrow, rename = "type")]
    ty: Str<'a>,
    #[serde(borrow, default)]
    object: WatchObjectWire<'a>,
}

/// The `object` of a watch event: a one-row Table, a plain object (fallback), a bookmark
/// (metadata only) or a `Status` (for `ERROR`).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct WatchObjectWire<'a> {
    #[serde(borrow)]
    metadata: MetaWire<'a>,
    #[serde(borrow)]
    column_definitions: Option<Vec<ColumnWire<'a>>>,
    #[serde(borrow)]
    rows: Option<Vec<RowWire<'a>>>,
    code: Lenient<u16>,
    message: Lenient<String>,
    reason: Lenient<String>,
    last_timestamp: Lenient<Timestamp>,
    first_timestamp: Lenient<Timestamp>,
    deprecated_last_timestamp: Lenient<Timestamp>,
    deprecated_first_timestamp: Lenient<Timestamp>,
    event_time: Lenient<Timestamp>,
    series: Lenient<SeriesTime>,
}

/// One table cell as sent by the server.
#[derive(Debug, PartialEq)]
enum CellWire<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Num(f64),
    Str(Cow<'a, str>),
}

impl<'de: 'a, 'a> Deserialize<'de> for CellWire<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CellVisitor;
        impl<'de> Visitor<'de> for CellVisitor {
            type Value = CellWire<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a table cell")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CellWire::Null)
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(CellWire::Bool(v))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(CellWire::Int(v))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(i64::try_from(v).map_or(CellWire::Num(v as f64), CellWire::Int))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(CellWire::Num(v))
            }
            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(CellWire::Str(Cow::Borrowed(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(CellWire::Str(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(CellWire::Str(Cow::Owned(v)))
            }
            // Arrays/objects only occur for CRD printer columns whose JSONPath selects a
            // composite; render them the way they would read in a cell.
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                let value = serde_json::Value::deserialize(de::value::SeqAccessDeserializer::new(seq))?;
                Ok(CellWire::Str(Cow::Owned(render_composite(&value))))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let value = serde_json::Value::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(CellWire::Str(Cow::Owned(render_composite(&value))))
            }
        }
        deserializer.deserialize_any(CellVisitor)
    }
}

/// `["a","b"]` → `a, b`; anything nested → compact JSON.
fn render_composite(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Array(items) if items.iter().all(|i| !i.is_array() && !i.is_object()) => items
            .iter()
            .map(|i| match i {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------------------------

/// How the cells of one column are converted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Text,
    /// `format: name`: the cell normally equals `metadata.name`, so reuse the row's `Arc`.
    Name,
    Integer,
    Number,
    Boolean,
    /// RFC 3339 cells become `Cell::Time`. `from_created` marks the built-in `Age` column, whose
    /// cells are pre-rendered (and instantly stale) durations: use `creationTimestamp` instead.
    Age {
        from_created: bool,
    },
    /// Event tables: `Last Seen` / `First Seen`, taken from the event object itself.
    LastSeen,
    FirstSeen,
}

impl Role {
    fn kind(self) -> ColumnKind {
        match self {
            Role::Text | Role::Name => ColumnKind::Text,
            Role::Integer => ColumnKind::Integer,
            Role::Number => ColumnKind::Number,
            Role::Boolean => ColumnKind::Boolean,
            Role::Age { .. } | Role::LastSeen | Role::FirstSeen => ColumnKind::Age,
        }
    }
}

/// Identity of a server column, used to detect layout changes between responses.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ColumnSig {
    name: Arc<str>,
    ty: Arc<str>,
    format: Arc<str>,
    description: Arc<str>,
    priority: i32,
}

struct Schema {
    /// Empty for the synthesized plain-object layout.
    signature: Vec<ColumnSig>,
    roles: Vec<Role>,
    /// Label columns asked for by the query, appended after the server's (or the plain) ones.
    extra: Vec<ColumnDef>,
    columns: Arc<[ColumnDef]>,
    /// Whether string columns have been checked for RFC 3339 content (needs at least one row).
    sniffed: bool,
}

impl Schema {
    fn from_wire(columns: &[ColumnWire], event_times: bool, extra: Vec<ColumnDef>) -> Self {
        let signature: Vec<ColumnSig> = columns
            .iter()
            .map(|c| ColumnSig {
                name: Arc::from(&*c.name.0),
                ty: Arc::from(&*c.ty.0),
                format: Arc::from(&*c.format.0),
                description: Arc::from(&*c.description.0),
                priority: c.priority,
            })
            .collect();
        let roles = signature.iter().map(|sig| initial_role(sig, event_times)).collect();
        let mut schema = Schema { signature, roles, extra, columns: Arc::from([]), sniffed: false };
        schema.rebuild_columns();
        schema
    }

    /// Layout for servers that answered with plain objects instead of a Table.
    fn plain(extra: Vec<ColumnDef>) -> Self {
        let column = |name: &str, kind, format: &str| ColumnDef {
            name: name.into(),
            kind,
            format: format.into(),
            description: "".into(),
            priority: 0,
        };
        let columns = [column("Name", ColumnKind::Text, "name"), column("Age", ColumnKind::Age, "")];
        Schema {
            signature: Vec::new(),
            roles: vec![Role::Name, Role::Age { from_created: true }],
            columns: columns.into_iter().chain(extra.iter().cloned()).collect(),
            extra,
            sniffed: true,
        }
    }

    fn is_plain(&self) -> bool {
        self.signature.is_empty()
    }

    fn rebuild_columns(&mut self) {
        self.columns = self
            .signature
            .iter()
            .zip(&self.roles)
            .map(|(sig, role)| ColumnDef {
                name: sig.name.clone(),
                kind: role.kind(),
                format: sig.format.clone(),
                description: sig.description.clone(),
                priority: sig.priority,
            })
            .chain(self.extra.iter().cloned())
            .collect();
    }

    /// Promotes string columns whose cells are all RFC 3339 timestamps to `Age`. Returns true
    /// when a column kind changed.
    fn sniff(&mut self, rows: &[RowWire]) -> bool {
        if self.sniffed || rows.is_empty() {
            return false;
        }
        self.sniffed = true;
        let mut changed = false;
        for (index, role) in self.roles.iter_mut().enumerate() {
            if *role != Role::Text {
                continue;
            }
            let mut timestamps = 0usize;
            let all_timestamps = rows.iter().all(|row| match row.cells.get(index) {
                Some(CellWire::Str(text)) if text.is_empty() => true,
                Some(CellWire::Str(text)) => {
                    timestamps += 1;
                    parse_rfc3339(text).is_some()
                }
                Some(CellWire::Null) | None => true,
                Some(_) => false,
            });
            if all_timestamps && timestamps > 0 {
                *role = Role::Age { from_created: false };
                changed = true;
            }
        }
        if changed {
            self.rebuild_columns();
        }
        changed
    }
}

fn initial_role(sig: &ColumnSig, event_times: bool) -> Role {
    if event_times && &*sig.name == "Last Seen" {
        return Role::LastSeen;
    }
    if event_times && &*sig.name == "First Seen" {
        return Role::FirstSeen;
    }
    let named_age = sig.name.eq_ignore_ascii_case("age");
    match &*sig.ty {
        "integer" => Role::Integer,
        "number" => Role::Number,
        "boolean" => Role::Boolean,
        _ if named_age || &*sig.ty == "date" || &*sig.format == "date-time" || &*sig.format == "date" => {
            Role::Age { from_created: named_age }
        }
        _ if &*sig.format == "name" => Role::Name,
        _ => Role::Text,
    }
}

// ---------------------------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------------------------

/// One decoded LIST response.
#[derive(Debug, Default)]
pub struct ListPage {
    pub rows: Vec<Row>,
    /// `metadata.resourceVersion` of the list: where a watch starts.
    pub resource_version: Option<String>,
    /// Token for the next page; `None` on the last page.
    pub continue_token: Option<String>,
    pub remaining_item_count: Option<u64>,
    /// Set when this response defined the column layout for the first time or changed it.
    pub columns: Option<Arc<[ColumnDef]>>,
}

#[derive(Debug, PartialEq)]
pub enum WatchEvent {
    Added(Vec<Row>),
    Modified(Vec<Row>),
    /// Uids of the deleted objects.
    Deleted(Vec<Arc<str>>),
    /// Progress marker: only the resource version moved.
    Bookmark,
    /// In-stream `Status` (`410 Gone` when the resource version expired).
    Error(ApiError),
}

/// One decoded line of a watch stream.
#[derive(Debug)]
pub struct DecodedEvent {
    pub event: WatchEvent,
    /// Resource version to resume from after this event, when the event carried one.
    pub resource_version: Option<String>,
    /// Set when the event changed the column layout (the watch must then re-list).
    pub columns: Option<Arc<[ColumnDef]>>,
}

/// Stateful Table → [`Row`] converter for one watch (or one-shot list): owns the interner and
/// remembers the column layout across pages, watch events and re-lists.
#[derive(Default)]
pub struct TableDecoder {
    interner: Interner,
    schema: Option<Schema>,
    event_times: bool,
    /// `TableQuery::label_columns`: label keys whose values become extra cells.
    label_columns: Vec<Arc<str>>,
    /// `TableQuery::owner_column`: the owner uids of each object become one extra cell.
    owner_column: bool,
}

impl TableDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// For event tables requested with `includeObject=Object`: turns `Last Seen` / `First Seen`
    /// into live `Age` columns fed from the event's own timestamps.
    pub fn with_event_times() -> Self {
        Self { event_times: true, ..Self::default() }
    }

    /// The decoder for a watch with `query`: applies its engine-side options (`label_columns`,
    /// `owner_column`); the selectors are the server's business.
    pub fn for_query(query: &TableQuery, event_times: bool) -> Self {
        Self {
            event_times,
            label_columns: query.label_columns.clone(),
            owner_column: query.owner_column,
            ..Self::default()
        }
    }

    /// What this decoder needs parsed out of `metadata` (see [`WANTED`]).
    fn wanting(&self) -> Wanting {
        let labels = if self.label_columns.is_empty() { 0 } else { WANT_LABELS };
        let owners = if self.owner_column { WANT_OWNERS } else { 0 };
        Wanting::new(labels | owners)
    }

    /// The columns the query adds after the server's: its label columns, then the owners.
    fn extra_column_defs(&self) -> Vec<ColumnDef> {
        let extra = |name: Arc<str>, format: &str| ColumnDef {
            name,
            kind: ColumnKind::Text,
            format: format.into(),
            description: "".into(),
            priority: 1,
        };
        let labels = self.label_columns.iter().map(|key| extra(key.clone(), "label"));
        labels.chain(self.owner_column.then(|| extra(OWNER_COLUMN.into(), OWNER_FORMAT))).collect()
    }

    /// The current column layout, once a response has defined it.
    pub fn columns(&self) -> Option<Arc<[ColumnDef]>> {
        self.schema.as_ref().map(|s| s.columns.clone())
    }

    pub fn interned_strings(&self) -> usize {
        self.interner.len()
    }

    /// Decodes one LIST response body (Table, or a plain list as fallback).
    pub fn decode_list(&mut self, body: &[u8]) -> Result<ListPage, ApiError> {
        let wire: ListWire = {
            let _wanting = self.wanting();
            serde_json::from_slice(body).map_err(decode_error)?
        };
        let mut page = ListPage {
            resource_version: non_empty(wire.metadata.resource_version),
            continue_token: non_empty(wire.metadata.continue_token),
            remaining_item_count: wire.metadata.remaining_item_count,
            ..ListPage::default()
        };
        if wire.rows.is_some() || wire.column_definitions.is_some() {
            let rows = wire.rows.unwrap_or_default();
            let changed = self.adopt_columns(wire.column_definitions.as_deref(), &rows)?;
            page.rows = rows.iter().map(|row| self.table_row(row)).collect();
            page.columns = changed.then(|| self.columns()).flatten();
        } else if let Some(items) = wire.items {
            let changed = self.adopt_plain();
            page.rows = items.iter().map(|object| self.plain_row(object)).collect();
            page.columns = changed.then(|| self.columns()).flatten();
        } else {
            return Err(ApiError::new(
                ApiErrorKind::Unsupported,
                None,
                "the server returned neither a Table nor a list",
            ));
        }
        Ok(page)
    }

    /// Decodes one line of a watch stream.
    pub fn decode_watch_line(&mut self, line: &[u8]) -> Result<DecodedEvent, ApiError> {
        let WatchLineWire { ty, object } = {
            let _wanting = self.wanting();
            serde_json::from_slice(line).map_err(decode_error)?
        };
        let table_rv = non_empty(object.metadata.resource_version.clone());
        let row_rv = |rows: &[RowWire]| {
            rows.last().and_then(|r| r.object.as_ref()).and_then(|o| non_empty(o.metadata.resource_version.clone()))
        };
        match &*ty.0 {
            "ERROR" => {
                let error = status_error(
                    object.code.0.unwrap_or(0),
                    object.message.0.as_deref().unwrap_or(""),
                    object.reason.0.as_deref().unwrap_or(""),
                );
                Ok(DecodedEvent { event: WatchEvent::Error(error), resource_version: None, columns: None })
            }
            "BOOKMARK" => {
                let resource_version = table_rv.or_else(|| row_rv(object.rows.as_deref().unwrap_or_default()));
                Ok(DecodedEvent { event: WatchEvent::Bookmark, resource_version, columns: None })
            }
            kind @ ("ADDED" | "MODIFIED" | "DELETED") => {
                let (rows, uids, changed, resource_version);
                if let Some(wire_rows) = &object.rows {
                    changed = self.adopt_columns(object.column_definitions.as_deref(), wire_rows)?;
                    resource_version = table_rv.or_else(|| row_rv(wire_rows));
                    if kind == "DELETED" {
                        // The same derivation as for the row that was added (name-cell fallback
                        // included), or the deletion would not find it.
                        let roles: &[Role] = self.schema.as_ref().map_or(&[], |s| &s.roles);
                        uids = wire_rows
                            .iter()
                            .map(|row| {
                                let meta = row.object.as_ref().map(|o| &o.metadata);
                                row_uid(meta, &row_name(roles, meta, &row.cells))
                            })
                            .collect();
                        rows = Vec::new();
                    } else {
                        rows = wire_rows.iter().map(|row| self.table_row(row)).collect();
                        uids = Vec::new();
                    }
                } else {
                    // The server ignored the Table Accept header for the watch: a plain object.
                    let plain = ObjectWire {
                        metadata: object.metadata,
                        last_timestamp: object.last_timestamp,
                        first_timestamp: object.first_timestamp,
                        deprecated_last_timestamp: object.deprecated_last_timestamp,
                        deprecated_first_timestamp: object.deprecated_first_timestamp,
                        event_time: object.event_time,
                        series: object.series,
                    };
                    if plain.metadata.name.is_none() && plain.metadata.uid.is_none() {
                        return Err(ApiError::new(ApiErrorKind::Decode, None, "watch event without an object"));
                    }
                    if self.schema.as_ref().is_some_and(|schema| !schema.is_plain()) {
                        // The list was a Table but the watch is not. A plain object has none of
                        // the Table's cells, so applying it would blank the row; the caller has
                        // to stop watching and re-list instead.
                        return Err(ApiError::new(
                            ApiErrorKind::Unsupported,
                            None,
                            "the server listed this type as a Table but sends plain objects on the watch",
                        ));
                    }
                    changed = self.adopt_plain();
                    resource_version = table_rv;
                    if kind == "DELETED" {
                        let meta = Some(&plain.metadata);
                        uids = vec![row_uid(meta, &row_name(&[], meta, &[]))];
                        rows = Vec::new();
                    } else {
                        rows = vec![self.plain_row(&plain)];
                        uids = Vec::new();
                    }
                }
                let event = match kind {
                    "ADDED" => WatchEvent::Added(rows),
                    "MODIFIED" => WatchEvent::Modified(rows),
                    _ => WatchEvent::Deleted(uids),
                };
                Ok(DecodedEvent { event, resource_version, columns: changed.then(|| self.columns()).flatten() })
            }
            other => Err(ApiError::new(ApiErrorKind::Decode, None, format!("unknown watch event type {other:?}"))),
        }
    }

    /// Applies the column definitions of a Table response. Returns true when the layout is new
    /// or differs from the previous one.
    fn adopt_columns(&mut self, definitions: Option<&[ColumnWire]>, rows: &[RowWire]) -> Result<bool, ApiError> {
        let mut changed = false;
        // Watch events after the first omit the definitions; an empty list means "unchanged".
        if let Some(definitions) = definitions.filter(|d| !d.is_empty()) {
            let same = self.schema.as_ref().is_some_and(|schema| {
                schema.signature.len() == definitions.len()
                    && schema.signature.iter().zip(definitions).all(|(sig, def)| {
                        *sig.name == *def.name.0
                            && *sig.ty == *def.ty.0
                            && *sig.format == *def.format.0
                            && sig.priority == def.priority
                    })
            });
            if !same {
                self.schema = Some(Schema::from_wire(definitions, self.event_times, self.extra_column_defs()));
                changed = true;
            }
        }
        match &mut self.schema {
            Some(schema) => Ok(schema.sniff(rows) || changed),
            None if rows.is_empty() => Ok(false),
            None => Err(ApiError::new(ApiErrorKind::Decode, None, "Table rows arrived before any column definitions")),
        }
    }

    /// Switches to the synthesized layout. Returns true when that is a change.
    fn adopt_plain(&mut self) -> bool {
        if self.schema.as_ref().is_some_and(Schema::is_plain) {
            return false;
        }
        self.schema = Some(Schema::plain(self.extra_column_defs()));
        true
    }

    fn plain_row(&mut self, object: &ObjectWire) -> Row {
        self.build_row(Some(object), &[])
    }

    fn table_row(&mut self, row: &RowWire) -> Row {
        self.build_row(row.object.as_ref(), &row.cells)
    }

    fn build_row(&mut self, object: Option<&ObjectWire>, cells: &[CellWire]) -> Row {
        let meta = object.map(|o| &o.metadata);
        let created = meta.and_then(|m| m.creation_timestamp.0.as_ref()).map(|t| t.0);
        let roles: &[Role] = self.schema.as_ref().map_or(&[], |s| &s.roles);
        let name = row_name(roles, meta, cells);
        let uid = row_uid(meta, &name);
        let interner = &mut self.interner;
        let namespace =
            meta.and_then(|m| m.namespace.as_ref()).filter(|ns| !ns.0.is_empty()).map(|ns| interner.intern(&ns.0));
        let mut out: Vec<Cell> =
            Vec::with_capacity(roles.len() + self.label_columns.len() + usize::from(self.owner_column));
        out.extend(roles.iter().enumerate().map(|(index, role)| match role {
            Role::LastSeen => object.and_then(ObjectWire::last_seen).map_or(Cell::Empty, Cell::Time),
            Role::FirstSeen => object.and_then(ObjectWire::first_seen).map_or(Cell::Empty, Cell::Time),
            Role::Name if cells.is_empty() => Cell::Text(name.clone()),
            Role::Age { from_created: true } if cells.is_empty() => created.map_or(Cell::Empty, Cell::Time),
            _ => convert_cell(*role, cells.get(index).unwrap_or(&CellWire::Null), &name, created, interner),
        }));
        out.extend(self.label_columns.iter().map(|key| {
            let value = meta.and_then(|m| m.labels.0.iter().find(|(k, _)| *k.0 == **key)).map(|(_, v)| &*v.0);
            value.filter(|v| !v.is_empty()).map_or(Cell::Empty, |v| Cell::Text(interner.intern(v)))
        }));
        if self.owner_column {
            // Siblings share their owner, so the cell interns to one string per owner.
            out.push(match meta.map_or(&[][..], |m| &m.owner_references.0[..]) {
                [] => Cell::Empty,
                [one] => Cell::Text(interner.intern(&one.0)),
                several => {
                    let uids: Vec<&str> = several.iter().map(|uid| &*uid.0).collect();
                    Cell::Text(interner.intern(&uids.join(" ")))
                }
            });
        }
        let cells = out.into();
        Row { uid, name, namespace, created, deleting: meta.is_some_and(|m| m.deletion_timestamp.is_some()), cells }
    }
}

fn convert_cell(role: Role, cell: &CellWire, name: &Arc<str>, created: Option<i64>, interner: &mut Interner) -> Cell {
    let mut text = |s: &str| if s.is_empty() { Cell::Empty } else { Cell::Text(interner.intern(s)) };
    match (role, cell) {
        (Role::Age { from_created }, CellWire::Str(s)) => match parse_rfc3339(s) {
            Some(time) => Cell::Time(time),
            None if from_created => created.map_or(Cell::Empty, Cell::Time),
            None => text(s),
        },
        (Role::Age { from_created: true }, CellWire::Null) => created.map_or(Cell::Empty, Cell::Time),
        (_, CellWire::Null) => Cell::Empty,
        (Role::Name, CellWire::Str(s)) if **s == **name => Cell::Text(name.clone()),
        // Name-like cells are unique per row: interning them would only grow the table.
        (Role::Name, CellWire::Str(s)) if !s.is_empty() => Cell::Text(Arc::from(&**s)),
        (Role::Integer, CellWire::Str(s)) => s.trim().parse().map_or_else(|_| text(s), Cell::Int),
        (Role::Number, CellWire::Str(s)) => s.trim().parse().map_or_else(|_| text(s), Cell::Num),
        (Role::Number, CellWire::Int(i)) => Cell::Num(*i as f64),
        (Role::Boolean, CellWire::Str(s)) => match &**s {
            "true" | "True" => Cell::Bool(true),
            "false" | "False" => Cell::Bool(false),
            other => text(other),
        },
        (_, CellWire::Str(s)) => text(s),
        (_, CellWire::Bool(b)) => Cell::Bool(*b),
        (_, CellWire::Int(i)) => Cell::Int(*i),
        (_, CellWire::Num(n)) => Cell::Num(*n),
    }
}

/// A row's name: `metadata.name`, or the `format: name` cell for servers that attach no row
/// object (`includeObject=None` behaviour).
fn row_name(roles: &[Role], meta: Option<&MetaWire>, cells: &[CellWire]) -> Arc<str> {
    match meta.and_then(|m| m.name.as_ref()) {
        Some(name) => Arc::from(&*name.0),
        None => roles
            .iter()
            .position(|r| *r == Role::Name)
            .and_then(|i| match cells.get(i) {
                Some(CellWire::Str(text)) => Some(Arc::from(&**text)),
                _ => None,
            })
            .unwrap_or_else(|| Arc::from("")),
    }
}

/// A row's identity: `metadata.uid`, or `namespace/name`. The one derivation for rows that are
/// upserted and for rows that are deleted, so a deletion always names the row that was added.
fn row_uid(meta: Option<&MetaWire>, name: &str) -> Arc<str> {
    match meta.and_then(|m| m.uid.as_ref()).filter(|uid| !uid.0.is_empty()) {
        Some(uid) => Arc::from(&*uid.0),
        None => {
            synthetic_uid(meta.and_then(|m| m.namespace.as_ref()).map(|ns| &*ns.0).filter(|ns| !ns.is_empty()), name)
        }
    }
}

/// Stable stand-in for objects without `metadata.uid` (some aggregated APIs): `namespace/name`.
fn synthetic_uid(namespace: Option<&str>, name: &str) -> Arc<str> {
    Arc::from(format!("{}/{name}", namespace.unwrap_or("")))
}

fn non_empty(value: Option<Str>) -> Option<String> {
    value.filter(|v| !v.0.is_empty()).map(|v| v.0.into_owned())
}

fn decode_error(error: serde_json::Error) -> ApiError {
    ApiError::new(ApiErrorKind::Decode, None, format!("unexpected response from the API server: {error}"))
}

pub use crate::format::parse_rfc3339;

#[cfg(test)]
mod tests {
    use super::*;

    const POD_TABLE: &str = r#"{
      "kind": "Table", "apiVersion": "meta.k8s.io/v1",
      "metadata": {"resourceVersion": "12345", "continue": "tok-1", "remainingItemCount": 7},
      "columnDefinitions": [
        {"name": "Name", "type": "string", "format": "name", "description": "Name must be unique", "priority": 0},
        {"name": "Ready", "type": "string", "format": "", "description": "ready", "priority": 0},
        {"name": "Status", "type": "string", "format": "", "description": "status", "priority": 0},
        {"name": "Restarts", "type": "integer", "format": "", "description": "restarts", "priority": 0},
        {"name": "Age", "type": "string", "format": "", "description": "age", "priority": 0},
        {"name": "Node", "type": "string", "format": "", "description": "node", "priority": 1},
        {"name": "Score", "type": "number", "format": "", "description": "", "priority": 1},
        {"name": "Ok", "type": "boolean", "format": "", "description": "", "priority": 1}
      ],
      "rows": [
        {"cells": ["web-1", "1/1", "Running", 3, "5d", "node-a", 1.5, true],
         "object": {"kind": "PartialObjectMetadata", "apiVersion": "meta.k8s.io/v1",
           "metadata": {"name": "web-1", "namespace": "team-a", "uid": "uid-1", "resourceVersion": "100",
             "creationTimestamp": "2024-05-01T12:30:00Z", "labels": {"app": "web"},
             "managedFields": [{"manager": "kubelet", "fieldsV1": {"f:status": {"deep": [1, 2, {"x": null}]}}}]}}},
        {"cells": ["web-2", "0/1", "Running", 0, "5d", "node-a", 2, false],
         "object": {"metadata": {"name": "web-2", "namespace": "team-a", "uid": "uid-2", "resourceVersion": "101",
             "creationTimestamp": "2024-05-01T12:30:01Z", "deletionTimestamp": "2024-05-02T00:00:00Z"}}},
        {"cells": ["db-1", "1/1", "Pending", "n/a", "<unknown>", null, null, null],
         "object": {"metadata": {"name": "db-1", "namespace": "team-b"}}}
      ]
    }"#;

    fn text(cell: &Cell) -> &Arc<str> {
        match cell {
            Cell::Text(s) => s,
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[test]
    fn table_rows_are_typed_and_interned() {
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(POD_TABLE.as_bytes()).expect("valid table");
        assert_eq!(page.resource_version.as_deref(), Some("12345"));
        assert_eq!(page.continue_token.as_deref(), Some("tok-1"));
        assert_eq!(page.remaining_item_count, Some(7));

        let columns = page.columns.expect("first page defines columns");
        let kinds: Vec<_> = columns.iter().map(|c| (&*c.name, c.kind, c.priority)).collect();
        assert_eq!(
            kinds,
            [
                ("Name", ColumnKind::Text, 0),
                ("Ready", ColumnKind::Text, 0),
                ("Status", ColumnKind::Text, 0),
                ("Restarts", ColumnKind::Integer, 0),
                ("Age", ColumnKind::Age, 0),
                ("Node", ColumnKind::Text, 1),
                ("Score", ColumnKind::Number, 1),
                ("Ok", ColumnKind::Boolean, 1),
            ]
        );
        assert_eq!(&*columns[0].format, "name");
        assert_eq!(&*columns[0].description, "Name must be unique");

        let [a, b, c] = &page.rows[..] else { panic!("three rows") };
        assert_eq!((&*a.uid, &*a.name, a.namespace.as_deref()), ("uid-1", "web-1", Some("team-a")));
        let created = parse_rfc3339("2024-05-01T12:30:00Z").expect("valid");
        assert_eq!(a.created, Some(created));
        assert!(!a.deleting);
        assert!(b.deleting);
        assert_eq!(
            a.cells[..],
            [
                Cell::Text("web-1".into()),
                Cell::Text("1/1".into()),
                Cell::Text("Running".into()),
                Cell::Int(3),
                // The server's "5d" is ignored: the built-in Age column uses creationTimestamp.
                Cell::Time(created),
                Cell::Text("node-a".into()),
                Cell::Num(1.5),
                Cell::Bool(true),
            ]
        );
        // Integer JSON in a `number` column becomes a float so the column sorts uniformly.
        assert_eq!(b.cells[6], Cell::Num(2.0));
        assert_eq!(b.cells[7], Cell::Bool(false));

        // The name cell reuses the row's name allocation; repeated values are shared.
        assert!(Arc::ptr_eq(text(&a.cells[0]), &a.name));
        assert!(Arc::ptr_eq(text(&a.cells[2]), text(&b.cells[2])));
        assert!(Arc::ptr_eq(text(&a.cells[5]), text(&b.cells[5])));
        assert!(Arc::ptr_eq(a.namespace.as_ref().expect("ns"), b.namespace.as_ref().expect("ns")));

        // Missing uid → synthetic, stable `namespace/name`; missing timestamps and null cells.
        assert_eq!(&*c.uid, "team-b/db-1");
        assert_eq!(c.created, None);
        assert_eq!(c.cells[3], Cell::Text("n/a".into()), "unparseable integer stays visible as text");
        assert_eq!(c.cells[4], Cell::Empty, "Age without creationTimestamp");
        assert_eq!(c.cells[5..], [Cell::Empty, Cell::Empty, Cell::Empty]);
    }

    #[test]
    fn later_pages_keep_the_layout_and_the_interner() {
        let mut decoder = TableDecoder::new();
        let first = decoder.decode_list(POD_TABLE.as_bytes()).expect("valid table");
        let second = decoder.decode_list(POD_TABLE.as_bytes()).expect("valid table");
        assert!(first.columns.is_some());
        assert!(second.columns.is_none(), "same definitions are not a change");
        assert!(Arc::ptr_eq(text(&first.rows[0].cells[2]), text(&second.rows[1].cells[2])));

        // A page without definitions (the server may omit them) reuses the layout.
        let bare = r#"{"metadata":{"resourceVersion":"9"},"rows":[{"cells":["x","1/1","Running",0,"1s","n",0,true],"object":{"metadata":{"name":"x","uid":"u"}}}]}"#;
        let page = decoder.decode_list(bare.as_bytes()).expect("valid table");
        assert!(page.columns.is_none());
        assert_eq!(page.continue_token, None);
        assert_eq!(page.rows[0].cells.len(), 8);
        assert_eq!(page.rows[0].namespace, None);
    }

    #[test]
    fn changed_definitions_are_reported() {
        let mut decoder = TableDecoder::new();
        decoder.decode_list(POD_TABLE.as_bytes()).expect("valid table");
        let other = r#"{"metadata":{},"columnDefinitions":[{"name":"Name","type":"string","format":"name"},{"name":"Phase","type":"string"}],"rows":[]}"#;
        let page = decoder.decode_list(other.as_bytes()).expect("valid table");
        let columns = page.columns.expect("layout changed");
        assert_eq!(columns.len(), 2);
        assert_eq!(decoder.columns().expect("layout").len(), 2);
    }

    #[test]
    fn date_columns_and_timestamp_strings_become_ages() {
        let table = r#"{"metadata":{"resourceVersion":"1"},
          "columnDefinitions":[
            {"name":"Name","type":"string","format":"name"},
            {"name":"Ready","type":"string"},
            {"name":"Expires","type":"string"},
            {"name":"Age","type":"date"},
            {"name":"Renewed","type":"date"},
            {"name":"Issued","type":"string","format":"date-time"}],
          "rows":[
            {"cells":["a","True","2030-01-01T00:00:00Z","2024-01-01T00:00:00Z","2024-06-01T00:00:00+02:00","2024-01-01T00:00:00.123456Z"],
             "object":{"metadata":{"name":"a","uid":"1","creationTimestamp":"2023-12-31T00:00:00Z"}}},
            {"cells":["b","False","",null,"<invalid>",null],
             "object":{"metadata":{"name":"b","uid":"2","creationTimestamp":"2023-12-30T00:00:00Z"}}}]}"#;
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(table.as_bytes()).expect("valid table");
        let columns = page.columns.expect("columns");
        let kinds: Vec<_> = columns.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [ColumnKind::Text, ColumnKind::Text, ColumnKind::Age, ColumnKind::Age, ColumnKind::Age, ColumnKind::Age],
            "Expires is promoted because every non-empty cell is RFC 3339; Ready is not"
        );
        let ts = |s| Cell::Time(parse_rfc3339(s).expect("valid"));
        let a = &page.rows[0];
        assert_eq!(a.cells[2], ts("2030-01-01T00:00:00Z"));
        assert_eq!(
            a.cells[3],
            ts("2024-01-01T00:00:00Z"),
            "a CRD Age cell that is a timestamp wins over creationTimestamp"
        );
        assert_eq!(a.cells[4], ts("2024-05-31T22:00:00Z"));
        assert_eq!(a.cells[5], ts("2024-01-01T00:00:00Z"));
        let b = &page.rows[1];
        assert_eq!(b.cells[2], Cell::Empty);
        assert_eq!(b.cells[3], ts("2023-12-30T00:00:00Z"), "null Age falls back to creationTimestamp");
        assert_eq!(b.cells[4], Cell::Text("<invalid>".into()));
        assert_eq!(b.cells[5], Cell::Empty);
    }

    #[test]
    fn sniffing_waits_for_the_first_rows() {
        let empty = r#"{"metadata":{"resourceVersion":"1"},"columnDefinitions":[{"name":"Name","type":"string","format":"name"},{"name":"Expires","type":"string"}],"rows":[]}"#;
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(empty.as_bytes()).expect("valid table");
        assert_eq!(page.columns.expect("columns")[1].kind, ColumnKind::Text);

        let line = r#"{"type":"ADDED","object":{"kind":"Table","metadata":{"resourceVersion":"5"},"rows":[{"cells":["a","2030-01-01T00:00:00Z"],"object":{"metadata":{"name":"a","uid":"1","resourceVersion":"5"}}}]}}"#;
        let event = decoder.decode_watch_line(line.as_bytes()).expect("valid line");
        let columns = event.columns.expect("the first row revealed a timestamp column");
        assert_eq!(columns[1].kind, ColumnKind::Age);
        let event = decoder.decode_watch_line(line.as_bytes()).expect("valid line");
        assert!(event.columns.is_none(), "stable afterwards");
    }

    #[test]
    fn composite_and_odd_cells() {
        let table = r#"{"metadata":{},"columnDefinitions":[{"name":"Name","type":"string","format":"name"},{"name":"Hosts","type":"string"},{"name":"Spec","type":"string"},{"name":"Big","type":"integer"},{"name":"Esc","type":"string"}],
          "rows":[{"cells":["other-name",["a.example","b.example"],{"k":[1,2]},18446744073709551615,"line\nbreak \"q\""],"object":{"metadata":{"name":"n","uid":"u"}}}]}"#;
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(table.as_bytes()).expect("valid table");
        let row = &page.rows[0];
        assert_eq!(row.cells[0], Cell::Text("other-name".into()));
        assert!(!Arc::ptr_eq(text(&row.cells[0]), &row.name));
        assert_eq!(row.cells[1], Cell::Text("a.example, b.example".into()));
        assert_eq!(row.cells[2], Cell::Text(r#"{"k":[1,2]}"#.into()));
        assert_eq!(row.cells[3], Cell::Num(18446744073709551615.0));
        assert_eq!(row.cells[4], Cell::Text("line\nbreak \"q\"".into()));
    }

    #[test]
    fn short_and_long_rows_never_panic() {
        let table = r#"{"metadata":{},"columnDefinitions":[{"name":"Name","type":"string","format":"name"},{"name":"A","type":"string"}],
          "rows":[{"cells":[]},{"cells":["only"]},{"cells":["x","y","z","extra"],"object":null}]}"#;
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(table.as_bytes()).expect("valid table");
        assert_eq!(page.rows.len(), 3);
        assert!(page.rows.iter().all(|r| r.cells.len() == 2));
        // Without a row object the name comes from the name column and the uid is synthetic.
        assert_eq!((&*page.rows[1].name, &*page.rows[1].uid), ("only", "/only"));
        assert_eq!(&*page.rows[0].uid, "/");
    }

    #[test]
    fn deletions_name_the_row_that_was_added_even_without_a_row_object() {
        // A server that attaches no object to its rows: identity comes from the name column.
        let table = r#"{"metadata":{"resourceVersion":"5"},"columnDefinitions":[{"name":"Status","type":"string"},{"name":"Name","type":"string","format":"name"}],
          "rows":[{"cells":["Ready","alpha"]},{"cells":["Ready","beta"]}]}"#;
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(table.as_bytes()).expect("valid table");
        let listed: Vec<Arc<str>> = page.rows.iter().map(|row| row.uid.clone()).collect();
        assert_eq!(listed, ["/alpha".into(), "/beta".into()]);

        let added =
            r#"{"type":"ADDED","object":{"kind":"Table","metadata":{},"rows":[{"cells":["Pending","gamma"]}]}}"#;
        let WatchEvent::Added(rows) = decoder.decode_watch_line(added.as_bytes()).expect("valid line").event else {
            panic!("added")
        };
        let deleted = r#"{"type":"DELETED","object":{"kind":"Table","metadata":{},"rows":[{"cells":["Ready","gamma"]},{"cells":["Ready","alpha"],"object":null}]}}"#;
        let event = decoder.decode_watch_line(deleted.as_bytes()).expect("valid line");
        assert_eq!(event.event, WatchEvent::Deleted(vec![rows[0].uid.clone(), listed[0].clone()]));

        // With a row object the uid wins, then namespace/name; both as for upserts.
        let deleted = r#"{"type":"DELETED","object":{"kind":"Table","metadata":{},"rows":[
          {"cells":["Ready","x"],"object":{"metadata":{"name":"x","namespace":"ns","uid":"u-x"}}},
          {"cells":["Ready","ignored"],"object":{"metadata":{"name":"y","namespace":"ns"}}},
          {"cells":["Ready","z"],"object":{"metadata":{"namespace":"ns"}}}]}}"#;
        let event = decoder.decode_watch_line(deleted.as_bytes()).expect("valid line");
        assert_eq!(event.event, WatchEvent::Deleted(vec!["u-x".into(), "ns/y".into(), "ns/z".into()]));
        let modified = deleted.replace("DELETED", "MODIFIED");
        let WatchEvent::Modified(rows) = decoder.decode_watch_line(modified.as_bytes()).expect("valid line").event
        else {
            panic!("modified")
        };
        assert_eq!(rows.iter().map(|row| &*row.uid).collect::<Vec<_>>(), ["u-x", "ns/y", "ns/z"]);
    }

    #[test]
    fn plain_objects_on_a_table_watch_are_refused_rather_than_blanking_rows() {
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(POD_TABLE.as_bytes()).expect("valid table");
        assert_eq!(page.rows[0].cells[2], Cell::Text("Running".into()));
        let columns = decoder.columns().expect("table layout");

        // The server honoured `as=Table` for the list but not for the watch.
        for kind in ["ADDED", "MODIFIED", "DELETED"] {
            let line = format!(
                r#"{{"type":"{kind}","object":{{"kind":"Pod","apiVersion":"v1","metadata":{{"name":"web-1","namespace":"team-a","uid":"uid-1","resourceVersion":"300","creationTimestamp":"2024-05-01T12:30:00Z"}},"status":{{"phase":"Failed"}}}}}}"#
            );
            let error = decoder.decode_watch_line(line.as_bytes()).expect_err("no blank row");
            assert_eq!(error.kind, ApiErrorKind::Unsupported, "{kind}");
            assert!(!error.retryable());
        }
        // The Table layout is untouched, so the re-list that follows is consistent with it.
        assert!(Arc::ptr_eq(&columns, &decoder.columns().expect("table layout")));
        let again = decoder.decode_list(POD_TABLE.as_bytes()).expect("valid table");
        assert!(again.columns.is_none());
        // Bookmarks and errors carry no row and stay fine.
        let bookmark = r#"{"type":"BOOKMARK","object":{"kind":"Pod","metadata":{"resourceVersion":"301"}}}"#;
        assert_eq!(decoder.decode_watch_line(bookmark.as_bytes()).expect("valid line").event, WatchEvent::Bookmark);
    }

    #[test]
    fn plain_list_fallback_synthesizes_name_and_age() {
        let list = r#"{"kind":"WidgetList","apiVersion":"example.io/v1","metadata":{"resourceVersion":"77"},
          "items":[
            {"metadata":{"name":"w1","namespace":"ns","uid":"u1","creationTimestamp":"2024-01-01T00:00:00Z"},"spec":{"rows":"not a table","series":[1,2]},"message":{"nested":true},"code":"E42"},
            {"metadata":{"name":"w2","namespace":"ns"},"eventTime":17}]}"#;
        let mut decoder = TableDecoder::new();
        let page = decoder.decode_list(list.as_bytes()).expect("valid list");
        let columns = page.columns.expect("synthesized columns");
        assert_eq!(
            columns.iter().map(|c| (&*c.name, c.kind)).collect::<Vec<_>>(),
            [("Name", ColumnKind::Text), ("Age", ColumnKind::Age)]
        );
        assert_eq!(page.resource_version.as_deref(), Some("77"));
        let created = parse_rfc3339("2024-01-01T00:00:00Z").expect("valid");
        assert_eq!(page.rows[0].cells[..], [Cell::Text("w1".into()), Cell::Time(created)]);
        assert!(Arc::ptr_eq(text(&page.rows[0].cells[0]), &page.rows[0].name));
        assert_eq!(&*page.rows[1].uid, "ns/w2");
        assert_eq!(page.rows[1].cells[1], Cell::Empty);

        let again = decoder.decode_list(list.as_bytes()).expect("valid list");
        assert!(again.columns.is_none());

        // And the matching watch stream of plain objects, with unrelated fields of odd types.
        let added = r#"{"type":"ADDED","object":{"kind":"Widget","metadata":{"name":"w3","namespace":"ns","uid":"u3","resourceVersion":"78","creationTimestamp":"2024-01-01T00:00:00Z"},"message":["x"],"code":{"a":1},"reason":7,"series":"s"}}"#;
        let event = decoder.decode_watch_line(added.as_bytes()).expect("valid line");
        assert_eq!(event.resource_version.as_deref(), Some("78"));
        assert!(event.columns.is_none());
        let WatchEvent::Added(rows) = event.event else { panic!("added") };
        assert_eq!((&*rows[0].uid, rows[0].cells.len()), ("u3", 2));

        let deleted =
            r#"{"type":"DELETED","object":{"metadata":{"name":"w2","namespace":"ns","resourceVersion":"79"}}}"#;
        let event = decoder.decode_watch_line(deleted.as_bytes()).expect("valid line");
        assert_eq!(event.event, WatchEvent::Deleted(vec!["ns/w2".into()]));
    }

    #[test]
    fn neither_table_nor_list_is_unsupported() {
        let mut decoder = TableDecoder::new();
        let err = decoder.decode_list(br#"{"kind":"Status","status":"Success"}"#).expect_err("not a list");
        assert_eq!(err.kind, ApiErrorKind::Unsupported);
        let err = decoder.decode_list(b"<html>").expect_err("not json");
        assert_eq!(err.kind, ApiErrorKind::Decode);
    }

    #[test]
    fn watch_lines() {
        let mut decoder = TableDecoder::new();
        decoder.decode_list(POD_TABLE.as_bytes()).expect("valid table");

        let modified = r#"{"type":"MODIFIED","object":{"kind":"Table","apiVersion":"meta.k8s.io/v1","metadata":{"resourceVersion":"200"},"columnDefinitions":[],"rows":[{"cells":["web-1","1/1","Terminating",4,"5d","node-a",1,true],"object":{"metadata":{"name":"web-1","namespace":"team-a","uid":"uid-1","resourceVersion":"200","creationTimestamp":"2024-05-01T12:30:00Z","deletionTimestamp":"2024-05-02T00:00:00Z"}}}]}}"#;
        let event = decoder.decode_watch_line(modified.as_bytes()).expect("valid line");
        assert_eq!(event.resource_version.as_deref(), Some("200"));
        assert!(event.columns.is_none());
        let WatchEvent::Modified(rows) = event.event else { panic!("modified") };
        assert_eq!(rows[0].cells[2], Cell::Text("Terminating".into()));
        assert!(rows[0].deleting);

        // Resource version only on the row object.
        let added = r#"{"type":"ADDED","object":{"kind":"Table","metadata":{},"rows":[{"cells":["web-9","0/1","Pending",0,"0s",null,0,false],"object":{"metadata":{"name":"web-9","namespace":"team-a","uid":"uid-9","resourceVersion":"201"}}}]}}"#;
        let event = decoder.decode_watch_line(added.as_bytes()).expect("valid line");
        assert_eq!(event.resource_version.as_deref(), Some("201"));
        assert!(matches!(event.event, WatchEvent::Added(ref rows) if &*rows[0].uid == "uid-9"));

        let deleted = r#"{"type":"DELETED","object":{"kind":"Table","metadata":{"resourceVersion":"202"},"rows":[{"cells":["web-9","0/1","Pending",0,"0s",null,0,false],"object":{"metadata":{"name":"web-9","namespace":"team-a","uid":"uid-9","resourceVersion":"202"}}}]}}"#;
        let event = decoder.decode_watch_line(deleted.as_bytes()).expect("valid line");
        assert_eq!(event.event, WatchEvent::Deleted(vec!["uid-9".into()]));
        assert_eq!(event.resource_version.as_deref(), Some("202"));

        // Bookmarks: bare metadata, or wrapped in a Table with a dummy row.
        let bookmark = r#"{"type":"BOOKMARK","object":{"kind":"Pod","apiVersion":"v1","metadata":{"resourceVersion":"300","creationTimestamp":null}}}"#;
        let event = decoder.decode_watch_line(bookmark.as_bytes()).expect("valid line");
        assert_eq!((event.event, event.resource_version.as_deref()), (WatchEvent::Bookmark, Some("300")));
        let bookmark = r#"{"type":"BOOKMARK","object":{"kind":"Table","metadata":{},"rows":[{"cells":["",null],"object":{"metadata":{"resourceVersion":"301"}}}]}}"#;
        let event = decoder.decode_watch_line(bookmark.as_bytes()).expect("valid line");
        assert_eq!((event.event, event.resource_version.as_deref()), (WatchEvent::Bookmark, Some("301")));

        let gone = r#"{"type":"ERROR","object":{"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure","message":"too old resource version: 1 (99)","reason":"Expired","code":410}}"#;
        let event = decoder.decode_watch_line(gone.as_bytes()).expect("valid line");
        let WatchEvent::Error(error) = event.event else { panic!("error") };
        assert_eq!((error.kind, error.status), (ApiErrorKind::Gone, Some(410)));
        assert!(error.message.contains("too old resource version"));

        let internal =
            r#"{"type":"ERROR","object":{"kind":"Status","message":"etcdserver: leader changed","code":500}}"#;
        let event = decoder.decode_watch_line(internal.as_bytes()).expect("valid line");
        assert!(matches!(event.event, WatchEvent::Error(ref e) if e.kind == ApiErrorKind::Other && e.retryable()));

        for bad in [
            &b"{\"type\":\"ADDED\",\"object\":{"[..],
            b"{\"type\":\"WAT\",\"object\":{}}",
            b"{\"type\":\"ADDED\",\"object\":{}}",
            b"[]",
        ] {
            let err = decoder.decode_watch_line(bad).expect_err("invalid line");
            assert_eq!(err.kind, ApiErrorKind::Decode);
        }
    }

    #[test]
    fn event_tables_use_the_events_own_timestamps() {
        let table = r#"{"metadata":{"resourceVersion":"1"},
          "columnDefinitions":[{"name":"Last Seen","type":"string"},{"name":"Type","type":"string"},{"name":"Reason","type":"string"},{"name":"Message","type":"string"},{"name":"First Seen","type":"string","priority":1},{"name":"Count","type":"integer","priority":1},{"name":"Name","type":"string","priority":1}],
          "rows":[
            {"cells":["5m","Normal","Pulled","Container image already present","6m",3,"web.17a"],
             "object":{"kind":"Event","metadata":{"name":"web.17a","namespace":"ns","uid":"e1","creationTimestamp":"2024-01-01T00:00:00Z"},
               "firstTimestamp":"2024-01-01T00:00:00Z","lastTimestamp":"2024-01-01T00:05:00Z","eventTime":null,"count":3,"message":"Container image already present","reason":"Pulled"}},
            {"cells":["1m","Warning","BackOff","Back-off restarting","1m",1,"web.17b"],
             "object":{"kind":"Event","metadata":{"name":"web.17b","namespace":"ns","uid":"e2","creationTimestamp":"2024-01-01T00:01:00Z"},
               "eventTime":"2024-01-01T00:01:00.000000Z","series":{"count":4,"lastObservedTime":"2024-01-01T00:09:00.000000Z"},"firstTimestamp":null,"lastTimestamp":null}},
            {"cells":["<unknown>","Normal","X","no times at all","<unknown>",1,"web.17c"],
             "object":{"metadata":{"name":"web.17c","namespace":"ns","uid":"e3"}}}]}"#;
        let mut decoder = TableDecoder::with_event_times();
        let page = decoder.decode_list(table.as_bytes()).expect("valid table");
        let columns = page.columns.expect("columns");
        assert_eq!(
            (columns[0].kind, columns[4].kind, columns[5].kind),
            (ColumnKind::Age, ColumnKind::Age, ColumnKind::Integer)
        );
        let ts = |s| Cell::Time(parse_rfc3339(s).expect("valid"));
        assert_eq!(page.rows[0].cells[0], ts("2024-01-01T00:05:00Z"));
        assert_eq!(page.rows[0].cells[4], ts("2024-01-01T00:00:00Z"));
        assert_eq!(page.rows[1].cells[0], ts("2024-01-01T00:09:00Z"));
        assert_eq!(page.rows[1].cells[4], ts("2024-01-01T00:01:00Z"));
        assert_eq!(page.rows[2].cells[0], Cell::Empty);

        // Without the flag the server's strings are kept as text.
        let mut plain = TableDecoder::new();
        let page = plain.decode_list(table.as_bytes()).expect("valid table");
        assert_eq!(page.rows[0].cells[0], Cell::Text("5m".into()));
    }

    #[test]
    fn interner_shares_and_sweeps() {
        let mut interner = Interner::new();
        let a = interner.intern("Running");
        let b = interner.intern("Running");
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(interner.len(), 1);
        assert!(!interner.is_empty());

        // Unique, immediately dropped values must not accumulate forever.
        for i in 0..(Interner::MIN_SWEEP * 4) {
            interner.intern(&format!("10.0.{}.{}", i / 256, i % 256));
        }
        assert!(interner.len() <= Interner::MIN_SWEEP + 1, "{}", interner.len());
        assert!(Arc::ptr_eq(&a, &interner.intern("Running")), "live entries survive sweeps");
    }

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-05-01T12:30:00Z"), Some(1_714_566_600));
        assert_eq!(parse_rfc3339("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        assert_eq!(parse_rfc3339("2000-01-01T00:00:00.999999999Z"), Some(946_684_800));
        assert_eq!(parse_rfc3339("2024-05-01T12:30:00+02:00"), Some(1_714_566_600 - 7200));
        assert_eq!(parse_rfc3339("2024-05-01T12:30:00-08:00"), Some(1_714_566_600 + 8 * 3600));
        assert_eq!(parse_rfc3339("2024-05-01t12:30:00z"), Some(1_714_566_600));
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59Z"), Some(-1));
        assert_eq!(parse_rfc3339("2038-01-19T03:14:08Z"), Some(2_147_483_648));
        for bad in [
            "",
            "5d",
            "2024-05-01",
            "2024-05-01T12:30:00",
            "2024-13-01T00:00:00Z",
            "2023-02-29T00:00:00Z",
            "2024-05-01T24:00:00Z",
            "2024-05-01T12:60:00Z",
            "2024-05-01T12:30:00.Z",
            "2024-05-01T12:30:00+0200",
            "2024-05-01T12:30:00Zjunk",
            "2024-05-0aT12:30:00Z",
            "２０２４-05-01T12:30:00Z",
            "2024-05-01T12:30:00+24:00",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }

    // ----- engine-side query options: owner filter and label columns -----

    fn owned_row(name: &str, uid: &str, owner: Option<&str>, labels: &str) -> String {
        let owners = owner.map_or(String::new(), |owner| {
            format!(
                r#","ownerReferences":[{{"apiVersion":"apps/v1","kind":"StatefulSet","name":"db","uid":"{owner}"}}]"#
            )
        });
        format!(
            r#"{{"cells":["{name}","Running"],"object":{{"kind":"PartialObjectMetadata","metadata":{{"name":"{name}","namespace":"ns","uid":"{uid}","resourceVersion":"7","labels":{labels}{owners}}}}}}}"#
        )
    }

    fn two_column_table(rows: &[String]) -> String {
        format!(
            r#"{{"kind":"Table","metadata":{{"resourceVersion":"5"}},"columnDefinitions":[{{"name":"Name","type":"string","format":"name"}},{{"name":"Status","type":"string"}}],"rows":[{}]}}"#,
            rows.join(",")
        )
    }

    fn watch_line(ty: &str, row: &str) -> String {
        format!(r#"{{"type":"{ty}","object":{{"kind":"Table","metadata":{{"resourceVersion":"9"}},"rows":[{row}]}}}}"#)
    }

    fn names(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| &*row.name).collect()
    }

    #[test]
    fn the_owner_column_holds_the_owner_uids_of_every_row() {
        let query = TableQuery { owner_column: true, label_columns: vec!["pool".into()], ..TableQuery::default() };
        let mut decoder = TableDecoder::for_query(&query, false);
        let two_owners = r#"{"cells":["shared","Running"],"object":{"kind":"PartialObjectMetadata","metadata":{"name":"shared","uid":"u9","ownerReferences":[{"uid":"owner-1"},{"uid":"owner-2"}]}}}"#;
        let list = two_column_table(&[
            owned_row("db-0", "u0", Some("owner-1"), r#"{"pool":"db"}"#),
            owned_row("web-1", "u1", Some("someone-else"), "{}"),
            owned_row("orphan", "u2", None, "{}"),
            owned_row("db-1", "u3", Some("owner-1"), "{}"),
            two_owners.to_owned(),
        ]);
        let page = decoder.decode_list(list.as_bytes()).expect("valid table");
        // Nothing is filtered: every consumer of the namespace shares these rows.
        assert_eq!(names(&page.rows), ["db-0", "web-1", "orphan", "db-1", "shared"]);
        let columns = page.columns.expect("first page defines the layout");
        let layout: Vec<_> = columns.iter().map(|c| (&*c.name, &*c.format, c.priority)).collect();
        assert_eq!(
            layout,
            [("Name", "name", 0), ("Status", "", 0), ("pool", "label", 1), (OWNER_COLUMN, OWNER_FORMAT, 1)],
            "after the label columns"
        );
        let owners: Vec<&Cell> = page.rows.iter().map(|row| &row.cells[3]).collect();
        assert_eq!(
            owners,
            [
                &Cell::Text("owner-1".into()),
                &Cell::Text("someone-else".into()),
                &Cell::Empty,
                &Cell::Text("owner-1".into()),
                &Cell::Text("owner-1 owner-2".into())
            ]
        );
        assert!(Arc::ptr_eq(text(owners[0]), text(owners[3])), "siblings share one interned owner");

        // Watch events carry the cell: an adopted object gains it, an orphaned one loses it.
        let mut event = |ty: &str, row: String| {
            decoder.decode_watch_line(watch_line(ty, &row).as_bytes()).expect("valid line").event
        };
        let WatchEvent::Modified(rows) = event("MODIFIED", owned_row("orphan", "u2", Some("owner-1"), "{}")) else {
            panic!("modified")
        };
        assert_eq!(rows[0].cells[3], Cell::Text("owner-1".into()));
        let WatchEvent::Modified(rows) = event("MODIFIED", owned_row("db-0", "u0", None, "{}")) else {
            panic!("modified")
        };
        assert_eq!(rows[0].cells[3], Cell::Empty);
        assert_eq!(
            event("DELETED", owned_row("web-1", "u1", Some("someone-else"), "{}")),
            WatchEvent::Deleted(vec!["u1".into()]),
            "deletions of any object are passed on"
        );

        // The plain-object fallback gets the column too.
        let mut plain = TableDecoder::for_query(&TableQuery { owner_column: true, ..TableQuery::default() }, false);
        let items = r#"{"metadata":{"resourceVersion":"1"},"items":[{"metadata":{"name":"p","uid":"u","ownerReferences":[{"uid":"o"}]}}]}"#;
        let page = plain.decode_list(items.as_bytes()).expect("valid list");
        assert_eq!(page.rows[0].cells[2], Cell::Text("o".into()));
    }

    #[test]
    fn label_columns_are_appended_after_the_servers_columns() {
        let query = TableQuery { label_columns: vec!["pool".into(), "zone".into()], ..TableQuery::default() };
        let mut decoder = TableDecoder::for_query(&query, false);
        let list = two_column_table(&[
            owned_row("a", "u0", None, r#"{"pool":"masters","zone":"z1","other":"x"}"#),
            owned_row("b", "u1", None, r#"{"pool":"masters"}"#),
            owned_row("c", "u2", None, "{}"),
        ]);
        let page = decoder.decode_list(list.as_bytes()).expect("valid table");
        let columns = page.columns.expect("first page defines the layout");
        let layout: Vec<_> = columns.iter().map(|c| (&*c.name, &*c.format, c.priority)).collect();
        assert_eq!(layout, [("Name", "name", 0), ("Status", "", 0), ("pool", "label", 1), ("zone", "label", 1)]);
        let [a, b, c] = &page.rows[..] else { panic!("three rows") };
        assert_eq!(a.cells[2..], [Cell::Text("masters".into()), Cell::Text("z1".into())]);
        assert_eq!(b.cells[2..], [Cell::Text("masters".into()), Cell::Empty]);
        assert_eq!(c.cells[2..], [Cell::Empty, Cell::Empty]);
        assert!(Arc::ptr_eq(text(&a.cells[2]), text(&b.cells[2])), "label values are interned");

        // The same definitions again are not a layout change, and watch rows carry the cells.
        assert!(decoder.decode_list(list.as_bytes()).expect("valid table").columns.is_none());
        let line = watch_line("MODIFIED", &owned_row("c", "u2", None, r#"{"zone":"z2"}"#));
        let decoded = decoder.decode_watch_line(line.as_bytes()).expect("valid line");
        assert!(decoded.columns.is_none());
        let WatchEvent::Modified(rows) = decoded.event else { panic!("modified") };
        assert_eq!(
            rows[0].cells[..],
            [Cell::Text("c".into()), Cell::Text("Running".into()), Cell::Empty, Cell::Text("z2".into())]
        );

        // The plain-object fallback gets them too.
        let mut plain = TableDecoder::for_query(&query, false);
        let items = r#"{"metadata":{"resourceVersion":"1"},"items":[{"metadata":{"name":"p","uid":"u","labels":{"pool":"nodes"}}}]}"#;
        let page = plain.decode_list(items.as_bytes()).expect("valid list");
        assert_eq!(
            page.columns.expect("layout").iter().map(|c| &*c.name).collect::<Vec<_>>(),
            ["Name", "Age", "pool", "zone"]
        );
        assert_eq!(page.rows[0].cells[2..], [Cell::Text("nodes".into()), Cell::Empty]);
    }

    #[test]
    fn without_query_options_labels_and_owners_are_not_read() {
        let list = two_column_table(&[owned_row("a", "u0", Some("owner-1"), r#"{"pool":"masters"}"#)]);
        let mut plain = TableDecoder::new();
        let mut for_default = TableDecoder::for_query(&TableQuery::default(), false);
        let (a, b) =
            (plain.decode_list(list.as_bytes()).expect("ok"), for_default.decode_list(list.as_bytes()).expect("ok"));
        assert_eq!(a.rows, b.rows);
        assert_eq!(a.columns, b.columns);
        assert_eq!(a.rows[0].cells.len(), 2);
        // Labels that are not a string map would fail a decoder that reads them; here they are skipped.
        let odd = two_column_table(&[owned_row("a", "u0", None, r#"[1,2,{"x":null}]"#)]);
        assert_eq!(names(&plain.decode_list(odd.as_bytes()).expect("skipped").rows), ["a"]);
        // The switch does not leak out of a decode.
        let query = TableQuery { label_columns: vec!["pool".into()], owner_column: true, ..TableQuery::default() };
        TableDecoder::for_query(&query, false).decode_list(list.as_bytes()).expect("ok");
        assert_eq!(WANTED.get(), 0);
        assert_eq!(plain.decode_list(odd.as_bytes()).expect("still skipped").rows.len(), 1);
    }
}
