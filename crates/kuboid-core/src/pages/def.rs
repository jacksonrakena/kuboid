//! The declarative page-definition format, as it is written in YAML.
//!
//! Every struct rejects unknown fields, so a misspelled key is an error with a line and a
//! column instead of a silently ignored setting. Paths and templates are plain strings here;
//! [`super::compile`] parses them and checks every "exactly one of" rule so that the error can
//! name the field. See the module docs of [`super::path`] and [`super::template`] for the
//! mini-language.

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;
use serde::de::{self, Deserializer, SeqAccess, Visitor};

use super::model::Tone;

/// One page: which kinds it is for, what the header shows, which related resources to look up
/// and the sections, top to bottom.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageDef {
    #[serde(rename = "match")]
    pub matcher: MatchDef,
    #[serde(default)]
    pub header: HeaderDef,
    /// Related-resource queries by id; sections and joins refer to the id.
    #[serde(default)]
    pub related: BTreeMap<String, RelatedDef>,
    #[serde(default)]
    pub sections: Vec<SectionDef>,
    /// Default true: prepend the Metadata section, resolve owners with status, append
    /// Conditions when `.status.conditions` exists and no section declares them, and derive
    /// header badges (phase, Ready condition) when `header.badges` is empty.
    #[serde(default)]
    pub defaults: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchDef {
    /// "" (default) is the core group.
    #[serde(default)]
    pub group: String,
    /// One kind or a list of kinds.
    #[serde(default)]
    pub kind: OneOrMany,
    /// Only this version of the group; a definition naming the version wins over one that
    /// does not.
    #[serde(default)]
    pub version: Option<String>,
}

/// `when` / `unless`: one condition, a list of conditions that must all hold, or
/// `{any: [...]}` of which one must hold.
///
/// A condition is a path (`.spec.paused`: truthy), a comparison (`.status.phase == Pending`,
/// `.status.observedGeneration != .metadata.generation`, `.spec.replicas > 0`) or a presence
/// test (`.spec.dataStream exists`). See [`super::compile::Cond`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged, expecting = "a condition, a list of conditions, or `{any: [...]}`")]
pub enum CondDef {
    One(String),
    All(Vec<String>),
    Any { any: Vec<String> },
}

/// A string or a sequence of strings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OneOrMany(pub Vec<String>);

impl<'de> Deserialize<'de> for OneOrMany {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OneOrManyVisitor;
        impl<'de> Visitor<'de> for OneOrManyVisitor {
            type Value = OneOrMany;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a kind or a list of kinds")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OneOrMany(vec![v.to_owned()]))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<String>()? {
                    items.push(item);
                }
                Ok(OneOrMany(items))
            }
        }
        deserializer.deserialize_any(OneOrManyVisitor)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderDef {
    /// Status badges beside the name. Empty: the default phase / Ready badges.
    #[serde(default)]
    pub badges: Vec<BadgeDef>,
    /// Facts on the header's third line ("Version 2.19.6"). Related rollups are added after.
    #[serde(default)]
    pub stats: Vec<FieldDef>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BadgeDef {
    /// Template. A badge whose text is missing is not shown.
    pub text: String,
    /// Fixed tone.
    #[serde(default)]
    pub tone: Option<Tone>,
    /// Tone by value (see `tones` of a field).
    #[serde(default)]
    pub tones: Option<BTreeMap<String, Tone>>,
    /// Template the tones (and `map`) are keyed on; default: `text`.
    #[serde(default)]
    pub on: Option<String>,
    /// Value -> text shown: `{"True": Ready, "False": Not ready, "*": Unknown}`. Keys compare
    /// ignoring case; a value without a key (and no `"*"`) is shown as it is.
    #[serde(default)]
    pub map: Option<BTreeMap<String, String>>,
    /// Condition: shown when it holds.
    #[serde(default)]
    pub when: Option<CondDef>,
    /// Condition: hidden when it holds.
    #[serde(default)]
    pub unless: Option<CondDef>,
    /// Template.
    #[serde(default)]
    pub tooltip: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldDef {
    pub label: String,
    /// Template.
    pub value: String,
    /// How to show the value; default `text`.
    #[serde(default, rename = "as")]
    pub format: Option<Format>,
    /// Value -> tone; makes the field a badge. Keys: a value (case ignored), `">N"`, `">=N"`,
    /// `"<N"`, `"<=N"` for numbers, `"*"` for anything else. With `as: age` the number is the
    /// time left in seconds and may carry a unit (`"<30d": warn`, `"<0s": bad`); the field
    /// stays a ticking time with a status dot.
    #[serde(default)]
    pub tones: Option<BTreeMap<String, Tone>>,
    /// Value -> text shown (see `map` of a badge). Tones are keyed on the original value.
    #[serde(default)]
    pub map: Option<BTreeMap<String, String>>,
    /// Makes the value a link to the object of that name.
    #[serde(default)]
    pub link: Option<LinkDef>,
    #[serde(default)]
    pub when: Option<CondDef>,
    #[serde(default)]
    pub unless: Option<CondDef>,
    /// Show "-" instead of hiding the field when the value is missing.
    #[serde(default)]
    pub keep: bool,
}

/// `as:` of a field or table column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Text,
    Mono,
    Badge,
    /// An RFC 3339 timestamp or unix seconds, shown as a ticking age (or "in 3d").
    Age,
    /// A number of seconds: `1800` → `30m`.
    Duration,
    Bool,
    Bytes,
    Count,
    List,
    /// The keys of a map, as a list.
    Keys,
    Pairs,
    Json,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkDef {
    /// Template: the kind linked to (`Service`).
    pub kind: String,
    /// Template; "" = core.
    #[serde(default)]
    pub group: String,
    /// Template; instead of `group` (`"{.spec.scaleTargetRef.apiVersion}"`). When it is
    /// missing on the object, the kind is looked up in any group.
    #[serde(default)]
    pub api_version: Option<String>,
    /// Template. Default (also when the template is missing): the object's namespace.
    /// Ignored for cluster-scoped kinds.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Template: muted text before the name, usually the kind (`"{.spec.targetRef.kind}"`).
    #[serde(default)]
    pub prefix: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SectionDef {
    /// Default: the related id, else a slug of the title.
    #[serde(default)]
    pub id: Option<String>,
    /// Default for related sections: the query's title.
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub when: Option<CondDef>,
    #[serde(default)]
    pub unless: Option<CondDef>,
    /// Start collapsed.
    #[serde(default)]
    pub collapsed: bool,
    /// Related sections: hide when the query is ready with zero rows (or was not made).
    /// Metrics sections over a related query: hide while that query lists no pods.
    #[serde(default)]
    pub hide_empty: bool,

    // Exactly one of the following.
    #[serde(default)]
    pub fields: Option<Vec<FieldDef>>,
    #[serde(default)]
    pub badges: Option<Vec<BadgeDef>>,
    /// Path to a conditions array.
    #[serde(default)]
    pub conditions: Option<String>,
    #[serde(default)]
    pub table: Option<TableDef>,
    #[serde(default)]
    pub progress: Option<Vec<ProgressDef>>,
    /// Id in `related:`.
    #[serde(default)]
    pub related: Option<String>,
    #[serde(default)]
    pub message: Option<MessageDef>,
    #[serde(default)]
    pub builtin: Option<BuiltinSection>,
    /// Filled by a Rust `extend` hook (built-ins only).
    #[serde(default)]
    pub slot: Option<String>,
    /// CPU and memory usage: `self` (Pod and Node pages) or `{of: <related id>}`.
    #[serde(default)]
    pub metrics: Option<MetricsDef>,
}

/// `metrics:` of a section.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged, expecting = "`self`, or `{of: <related id>}`")]
pub enum MetricsDef {
    /// `self`: the object itself (a Pod with its containers, or a Node).
    Own(String),
    Of(MetricsOfDef),
}

/// `metrics: {of: pods}`: the usage of the pods a related query lists.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsOfDef {
    /// Id in `related:`; the query's kind must be Pod.
    pub of: String,
    /// One of the query's `labels`: one line per value instead of one per pod. Default: the
    /// query's own `group_by`.
    #[serde(default)]
    pub group_by: Option<String>,
    /// Pods listed when not grouped; default 20, at most 50. The total always covers all.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Sections every page can use without describing them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinSection {
    /// Age, namespace, uid, labels, annotations, owners, finalizers.
    Metadata,
    /// The owners (parents) with their live status.
    Owners,
    /// The kind's printer columns (what `kubectl get` prints) as fields.
    PrinterColumns,
    /// Top-level scalar fields of `spec`.
    SpecScalars,
    /// Top-level scalar fields of `status`.
    StatusScalars,
    /// Common kinds owned by this object (by ownerReference).
    Children,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableDef {
    /// Path to an array (or to several values with `[*]`); each element is a row.
    pub rows: String,
    pub columns: Vec<ColumnDef>,
    /// Text for zero rows. Without it an empty table hides its section.
    #[serde(default)]
    pub empty: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnDef {
    pub title: String,
    // Exactly one of `value` and `join`.
    /// Template, evaluated per row (`$` reaches the object).
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub join: Option<JoinDef>,
    #[serde(default, rename = "as")]
    pub format: Option<Format>,
    #[serde(default)]
    pub tones: Option<BTreeMap<String, Tone>>,
    #[serde(default)]
    pub map: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub link: Option<LinkDef>,
    /// Take the remaining width (at most one column).
    #[serde(default)]
    pub flex: bool,
}

/// A table cell computed from related rows: "the pods of this pool".
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinDef {
    /// Id in `related:`.
    pub related: String,
    // Exactly one of `label` and `name`.
    /// Label key to match on; must be in the query's `labels`.
    #[serde(default)]
    pub label: Option<String>,
    /// Match on the related object's name instead.
    #[serde(default)]
    pub name: Option<bool>,
    /// Template, row scope: the value the label (or name) must equal.
    pub equals: String,
    #[serde(default)]
    pub show: JoinShow,
    /// Template, row scope: denominator for `ready`.
    #[serde(default)]
    pub want: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JoinShow {
    /// "2/3" with a bar.
    #[default]
    Ready,
    Count,
    /// The worst status among the matches.
    Status,
    /// The matches as links with a status dot.
    Links,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressDef {
    pub label: String,
    /// Template yielding a number.
    pub have: String,
    /// Template yielding a number.
    pub want: String,
    #[serde(default)]
    pub when: Option<CondDef>,
    #[serde(default)]
    pub unless: Option<CondDef>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageDef {
    #[serde(default)]
    pub tone: Tone,
    /// Tone by value, keyed on `on` (see `tones` of a badge); wins over `tone`.
    #[serde(default)]
    pub tones: Option<BTreeMap<String, Tone>>,
    /// Template the tones are keyed on; required with `tones`.
    #[serde(default)]
    pub on: Option<String>,
    /// Template.
    pub title: String,
    /// Template.
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelatedDef {
    /// Default: the plural kind.
    #[serde(default)]
    pub title: Option<String>,
    /// Template; required unless `owners`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Template; "" = core.
    #[serde(default)]
    pub group: String,
    /// Template; instead of `group` (`"{.spec.scaleTargetRef.apiVersion}"`).
    #[serde(default)]
    pub api_version: Option<String>,
    /// Template; default: the object's namespace.
    #[serde(default)]
    pub namespace: Option<String>,
    /// Search all namespaces.
    #[serde(default)]
    pub cluster: bool,
    /// Condition: only look this up when it holds (otherwise the query does not exist and
    /// its section is not shown).
    #[serde(default)]
    pub when: Option<CondDef>,
    /// Condition: do not look this up when it holds.
    #[serde(default)]
    pub unless: Option<CondDef>,

    // At least one of selector / owned / names / owners / all; `owned` may accompany `selector`.
    #[serde(default)]
    pub selector: Option<SelectorDef>,
    /// Children: objects whose ownerReferences contain this object's uid.
    #[serde(default)]
    pub owned: bool,
    /// Template yielding a name or a list of names.
    #[serde(default)]
    pub names: Option<String>,
    /// Parents: one lookup per `metadata.ownerReferences` entry.
    #[serde(default)]
    pub owners: bool,
    /// Everything in the namespace (never with `cluster`).
    #[serde(default)]
    pub all: bool,

    /// Keep only the rows whose Table cell matches (a narrowed `all` or `selector` list).
    #[serde(default, rename = "match")]
    pub matching: Option<RowMatchDef>,
    /// `names` only: a name that does not exist is left out instead of shown as "Not found".
    #[serde(default)]
    pub optional: bool,

    // Presentation.
    /// Label values to capture (for `group_by` and joins).
    #[serde(default)]
    pub labels: Vec<String>,
    /// One of `labels`: group the list by that label's value.
    #[serde(default)]
    pub group_by: Option<String>,
    /// Table headers to show; default per kind.
    #[serde(default)]
    pub columns: Vec<String>,
    /// Override how a row's health is read.
    #[serde(default)]
    pub status: Option<StatusDef>,
    /// Template: how many are expected; a number, or a list of numbers (summed).
    #[serde(default)]
    pub want: Option<String>,
    /// Order of the list: `name` (default: problems first, then by name), or `newest` /
    /// `oldest` first by creation time whatever the health (a history, such as the Jobs of a
    /// CronJob). With a `limit` the list keeps the first of that order.
    #[serde(default)]
    pub sort: Option<SortDef>,
    /// Most items listed; default 50, at most 200.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Roll up into the header; default true for `selector` / `owned`.
    #[serde(default)]
    pub header: Option<bool>,
}

/// `match:` of a related entry: which rows of the list belong to the object.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RowMatchDef {
    /// Table header of the cell to test, e.g. `Reference` or `Selector`.
    pub column: String,
    // Exactly one of `equals` and `selects`.
    /// Template: the cell must equal this text.
    #[serde(default)]
    pub equals: Option<String>,
    /// Path to a label map: the cell is a selector (`app=web,tier=db`, as `kubectl get -o
    /// wide` prints it) and every requirement must be among those labels. "The Services whose
    /// selector matches my pod template."
    #[serde(default)]
    pub selects: Option<String>,
}

/// `sort:` of a related entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDef {
    #[default]
    Name,
    Newest,
    Oldest,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectorDef {
    /// Path to a LabelSelector (`{matchLabels, matchExpressions}`) or to a plain string map.
    #[serde(default)]
    pub from: Option<String>,
    /// Extra equality requirements: label key -> template.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Field selector requirements: field -> template (e.g. `spec.nodeName`).
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
}

/// Reads a related row's health from one of its Table columns.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusDef {
    /// Table header, e.g. `Phase`.
    pub column: String,
    #[serde(default)]
    pub tones: BTreeMap<String, Tone>,
}
