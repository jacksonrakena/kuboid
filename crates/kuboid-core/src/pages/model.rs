//! The page model: what one generic renderer draws for every kind.
//!
//! A [`Page`] is plain data built by [`super::PageSpec::build`] from an object and its related
//! rows. Nothing here knows about gpui, and nothing here borrows from the object or the stores:
//! a page can be kept, compared (`PartialEq`) and dumped as text ([`super::testing::dump`]).

use std::sync::Arc;

pub use crate::dashboard::Tone;
use crate::metrics::{Budget, Members, MetricsDemand, NodeBudget, SeriesId};
use crate::types::{ObjectRef, TableQuery, TypeKey};

/// Limits that keep a page bounded whatever the object or the cluster looks like.
pub mod limits {
    /// Lookups (watches) per page; queries beyond that are `Unavailable`. Each name of a
    /// by-name query, each owner, the Summary lookup and each kind of the Children section
    /// counts as one.
    pub const MAX_RELATED_QUERIES: usize = 24;
    /// By-name lookups per query (one watch each).
    pub const MAX_NAMES: usize = 8;
    /// Items listed per related section unless the definition says otherwise.
    pub const DEFAULT_RELATED_LIMIT: usize = 50;
    /// The most a definition may ask for: the page is not virtualised.
    pub const MAX_RELATED_LIMIT: usize = 200;
    pub const MAX_TABLE_ROWS: usize = 200;
    pub const MAX_LIST_ITEMS: usize = 20;
    /// Top-level scalar `spec` / `status` fields shown by the generic sections.
    pub const MAX_SCALARS: usize = 24;
    /// Characters of a `json`-formatted value or a scalar before it is clipped.
    pub const MAX_TEXT: usize = 400;
    /// Pods listed by a metrics section unless the definition says otherwise.
    pub const DEFAULT_METRICS_LIMIT: usize = 20;
    /// The most a definition may ask for.
    pub const MAX_METRICS_LIMIT: usize = 50;
}

#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    /// "builtin:workloads/deployment.yaml", "user:mycrd.yaml" or "generic".
    pub source: Arc<str>,
    pub header: Header,
    pub sections: Vec<Section>,
    /// Newest timestamp rendered as an age anywhere on the page (drives the repaint ticker).
    pub youngest: Option<i64>,
    /// Evaluation problems that did not prevent the page (debug HUD).
    pub diagnostics: Vec<Arc<str>>,
}

impl Page {
    pub fn section(&self, id: &str) -> Option<&Section> {
        self.sections.iter().find(|section| &*section.id == id)
    }

    /// For `extend` hooks: the section with `id`, to change in place.
    pub fn section_mut(&mut self, id: &str) -> Option<&mut Section> {
        self.sections.iter_mut().find(|section| &*section.id == id)
    }

    /// For `extend` hooks: puts `section` right after the section `id` (at the end when there
    /// is no such section).
    pub fn insert_after(&mut self, id: &str, section: Section) {
        let at = self.sections.iter().position(|s| &*s.id == id).map_or(self.sections.len(), |at| at + 1);
        self.sections.insert(at, section);
    }

    /// For `extend` hooks: gives the `slot: <id>` placeholder of the definition its content.
    /// Returns false when the definition has no such slot (or it was hidden by `when`).
    /// Slots that are never filled are dropped from the page.
    pub fn fill_slot(&mut self, id: &str, body: SectionBody) -> bool {
        match self.section_mut(id).filter(|section| section.body == SectionBody::Slot) {
            Some(section) => {
                section.body = body;
                true
            }
            None => false,
        }
    }

    /// For `extend` hooks: appends a header badge.
    pub fn push_badge(&mut self, badge: Badge) {
        self.header.badges.push(badge);
    }

    /// The related view of section `id`, if that section is a related one.
    pub fn related(&self, id: &str) -> Option<&RelatedView> {
        match &self.section(id)?.body {
            SectionBody::Related(view) => Some(view),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Header {
    pub badges: Vec<Badge>,
    /// Facts and related rollups: "Version 2.19.6", "Pods 5/6 ready".
    pub stats: Vec<Stat>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Badge {
    pub text: Arc<str>,
    pub tone: Tone,
    pub tooltip: Option<Arc<str>>,
}

impl Badge {
    pub fn new(text: impl Into<Arc<str>>, tone: Tone) -> Self {
        Self { text: text.into(), tone, tooltip: None }
    }

    pub fn tooltip(mut self, tooltip: impl Into<Arc<str>>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stat {
    pub label: Arc<str>,
    pub value: Arc<str>,
    /// Neutral draws no dot.
    pub tone: Tone,
    /// Section to jump to when clicked (related rollups).
    pub section: Option<Arc<str>>,
    /// Object to open when clicked (a stat with a `link`).
    pub link: Option<ObjectRef>,
}

impl Stat {
    pub fn new(label: impl Into<Arc<str>>, value: impl Into<Arc<str>>, tone: Tone) -> Self {
        Self { label: label.into(), value: value.into(), tone, section: None, link: None }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    /// Unique on the page; stable across rebuilds (collapse state, cursor, self-test).
    pub id: Arc<str>,
    pub title: Arc<str>,
    /// Shown beside the title, e.g. a related rollup.
    pub summary: Option<Badge>,
    pub collapsed: bool,
    pub body: SectionBody,
}

impl Section {
    pub fn new(id: impl Into<Arc<str>>, title: impl Into<Arc<str>>, body: SectionBody) -> Self {
        Self { id: id.into(), title: title.into(), summary: None, collapsed: false, body }
    }
}

// A page holds a handful of sections: boxing the related view would only add an indirection.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum SectionBody {
    Fields(Vec<Field>),
    Badges(Vec<Badge>),
    Conditions(Vec<Condition>),
    Table(DataTable),
    Progress(Vec<Progress>),
    Related(RelatedView),
    Message(Message),
    /// CPU and memory usage: which numbers to show, not the numbers (see [`MetricsBlock`]).
    Metrics(MetricsBlock),
    /// A `slot:` of the definition waiting for its `extend` hook ([`Page::fill_slot`]). Never
    /// part of a finished page.
    Slot,
}

impl SectionBody {
    /// Short name of the variant (self-test, dumps).
    pub fn kind(&self) -> &'static str {
        match self {
            SectionBody::Fields(_) => "fields",
            SectionBody::Badges(_) => "badges",
            SectionBody::Conditions(_) => "conditions",
            SectionBody::Table(_) => "table",
            SectionBody::Progress(_) => "progress",
            SectionBody::Related(_) => "related",
            SectionBody::Message(_) => "message",
            SectionBody::Metrics(_) => "metrics",
            SectionBody::Slot => "slot",
        }
    }

    /// Fields, badges, rows, bars or listed related items.
    pub fn len(&self) -> usize {
        match self {
            SectionBody::Fields(fields) => fields.len(),
            SectionBody::Badges(badges) => badges.len(),
            SectionBody::Conditions(conditions) => conditions.len(),
            SectionBody::Table(table) => table.rows.len(),
            SectionBody::Progress(bars) => bars.len(),
            SectionBody::Related(view) => view.groups.iter().map(|group| group.items.len()).sum(),
            SectionBody::Message(_) => 1,
            SectionBody::Metrics(block) => block.lines.len(),
            SectionBody::Slot => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub label: Arc<str>,
    pub value: Value,
}

impl Field {
    pub fn new(label: impl Into<Arc<str>>, value: Value) -> Self {
        Self { label: label.into(), value }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// Rendered as a muted "-".
    Missing,
    Text(Arc<str>),
    Mono(Arc<str>),
    Badge(Badge),
    /// Unix seconds: a ticking age when past, "in 9y" when future, timestamp in the tooltip.
    Time(i64),
    /// A time with a verdict on how far away it is (`as: age` with `tones`): drawn like
    /// [`Value::Time`] with a status dot.
    TimeTone {
        at: i64,
        tone: Tone,
    },
    Link(Link),
    /// "3/3" with a small bar.
    Ratio {
        have: i64,
        want: i64,
        tone: Tone,
    },
    /// Wrapped inline items (roles, ports, finalizers, joined links).
    List(Vec<Value>),
    /// key=value chips; expandable; click copies (labels, annotations, selectors).
    Pairs(Vec<(Arc<str>, Arc<str>)>),
}

impl Value {
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        Value::Text(text.into())
    }

    pub fn mono(text: impl Into<Arc<str>>) -> Self {
        Value::Mono(text.into())
    }

    pub fn badge(text: impl Into<Arc<str>>, tone: Tone) -> Self {
        Value::Badge(Badge::new(text, tone))
    }

    /// `Text`, or `Missing` for `None` and for an empty string.
    pub fn optional(text: Option<&str>) -> Self {
        text.filter(|text| !text.is_empty()).map_or(Value::Missing, Value::text)
    }

    /// Whether the value (or an item of a list) is a link the user can follow.
    pub fn has_link(&self) -> bool {
        match self {
            Value::Link(link) => link.target.is_some(),
            Value::List(items) => items.iter().any(Value::has_link),
            _ => false,
        }
    }

    /// The first followable link in the value.
    pub fn first_link(&self) -> Option<&Link> {
        match self {
            Value::Link(link) if link.target.is_some() => Some(link),
            Value::List(items) => items.iter().find_map(Value::first_link),
            _ => None,
        }
    }

    /// Approximate width in characters when drawn on one line (table column sizing).
    pub fn width(&self) -> usize {
        match self {
            Value::Missing => 1,
            Value::Text(text) | Value::Mono(text) => text.chars().count(),
            Value::Badge(badge) => badge.text.chars().count() + 2,
            Value::Time(_) => 8,
            Value::TimeTone { .. } => 10,
            Value::Link(link) => {
                link.text.chars().count()
                    + link.prefix.as_ref().map_or(0, |prefix| prefix.chars().count() + 1)
                    + if link.tone.is_some() { 2 } else { 0 }
            }
            Value::Ratio { have, want, .. } => format!("{have}/{want}").len() + 8,
            Value::List(items) => items.iter().map(|item| item.width() + 2).sum::<usize>().saturating_sub(2),
            Value::Pairs(pairs) => pairs.iter().map(|(k, v)| k.chars().count() + v.chars().count() + 4).sum(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub text: Arc<str>,
    /// None when discovery does not offer the kind: rendered as plain text.
    pub target: Option<ObjectRef>,
    /// Muted kind label before the name ("ReplicaSet").
    pub prefix: Option<Arc<str>>,
    /// Live status dot, when the link was resolved by a related query.
    pub tone: Option<Tone>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    pub ty: Arc<str>,
    pub status: Badge,
    pub reason: Arc<str>,
    pub message: Arc<str>,
    pub transitioned: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DataTable {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    /// Rows beyond `MAX_TABLE_ROWS` that were dropped.
    pub truncated: usize,
    pub empty: Arc<str>,
}

impl DataTable {
    /// A table whose column widths follow its content: the longest cell of each column,
    /// clamped; the column at `flex` (if any) takes the remaining space. Rows beyond
    /// `MAX_TABLE_ROWS` are dropped and counted.
    pub fn sized(titles: &[&str], flex: Option<usize>, mut rows: Vec<Vec<Value>>, empty: &str) -> Self {
        let truncated = rows.len().saturating_sub(limits::MAX_TABLE_ROWS);
        rows.truncate(limits::MAX_TABLE_ROWS);
        let columns = titles
            .iter()
            .enumerate()
            .map(|(at, title)| Column {
                title: (*title).into(),
                width: if flex == Some(at) {
                    Width::Flex
                } else {
                    let widest = rows.iter().filter_map(|row| row.get(at)).map(Value::width).max().unwrap_or(0);
                    Width::Chars(widest.max(title.chars().count()).clamp(6, 44) as u16)
                },
            })
            .collect();
        DataTable { columns, rows, truncated, empty: empty.into() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub title: Arc<str>,
    pub width: Width,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Width {
    /// Width in characters: longest cell, clamped to 6..=44. The renderer multiplies by 7.5 px.
    Chars(u16),
    /// Takes the remaining space (at most one per table).
    Flex,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub label: Arc<str>,
    pub have: i64,
    pub want: i64,
    pub tone: Tone,
}

impl Progress {
    /// Good when everything wanted is there, neutral when nothing is wanted, else warn.
    pub fn new(label: impl Into<Arc<str>>, have: i64, want: i64) -> Self {
        let tone = match (have, want) {
            (_, want) if want <= 0 => Tone::Neutral,
            (have, want) if have >= want => Tone::Good,
            _ => Tone::Warn,
        };
        Self { label: label.into(), have, want, tone }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub tone: Tone,
    pub title: Arc<str>,
    pub detail: Option<Arc<str>>,
}

/// A metrics section: the identity of what to show. The page stays pure and comparable; the
/// app subscribes to `demands` while the section is shown and resolves each line to numbers
/// when it draws ([`crate::metrics::resolve`]), so a poll never rebuilds the page.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricsBlock {
    /// What to poll while the section is shown. Empty when there is a `problem`.
    pub demands: Vec<MetricsDemand>,
    pub total: MetricsLine,
    /// Containers (a pod), groups or pods (a workload); none for a node.
    pub lines: Vec<MetricsLine>,
    /// Pods over the limit that are in the total but not listed.
    pub hidden: usize,
    /// Why nothing can be shown: "The related list is not pods", ...
    pub problem: Option<Arc<str>>,
}

impl MetricsBlock {
    /// The total and the lines, in drawing order.
    pub fn all_lines(&self) -> impl Iterator<Item = &MetricsLine> {
        std::iter::once(&self.total).chain(&self.lines)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MetricsLine {
    /// Stable name of the line's history: kept across rebuilds and membership changes.
    pub series: SeriesId,
    pub label: Arc<str>,
    pub kind: LineKind,
    /// The pod of a pod line.
    pub link: Option<ObjectRef>,
    /// What the line adds up.
    pub members: Members,
    pub budget: BudgetSource,
    /// Whether the line draws its history (total and containers) or the current value only.
    pub sparkline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Total,
    /// `init`: declared under `initContainers`; `sidecar`: an init container that keeps
    /// running (`restartPolicy: Always`).
    Container {
        init: bool,
        sidecar: bool,
    },
    /// The pods sharing a label value (a node pool).
    Group,
    Pod,
    Node,
}

/// Where a line's requests and limits come from.
#[derive(Clone, Debug, PartialEq)]
pub enum BudgetSource {
    /// Read from the object the page shows (a pod and its containers).
    Known(Budget),
    /// Allocatable and capacity of the node the page shows.
    Node(NodeBudget),
    /// The sum of the member pods' budgets in the store's pod-spec cache.
    PodSpecs,
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelatedView {
    /// `RelatedQuery::id` (expansions "owners/0", "owners/1" are merged under "owners").
    pub query: Arc<str>,
    pub kind: Arc<str>,
    pub state: RelatedState,
    pub rollup: Rollup,
    /// Cell columns shown between the name and the age.
    pub columns: Vec<Column>,
    /// One untitled group when the query is not grouped.
    pub groups: Vec<RelatedGroup>,
    /// Matching objects not listed (over the limit).
    pub hidden: usize,
    pub open: Option<TableLink>,
}

impl RelatedView {
    pub fn items(&self) -> impl Iterator<Item = &RelatedItem> {
        self.groups.iter().flat_map(|group| &group.items)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RelatedState {
    Loading,
    Ready,
    /// RBAC refused the list: a muted line, excluded from rollups.
    Forbidden(Arc<str>),
    /// Any other permanent failure: message plus Retry.
    Failed(Arc<str>),
    /// Never sent: kind not served, selector value missing, selector matches everything.
    Unavailable(Arc<str>),
}

impl RelatedState {
    pub fn name(&self) -> &'static str {
        match self {
            RelatedState::Loading => "loading",
            RelatedState::Ready => "ready",
            RelatedState::Forbidden(_) => "forbidden",
            RelatedState::Failed(_) => "failed",
            RelatedState::Unavailable(_) => "unavailable",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelatedGroup {
    pub title: Option<Arc<str>>,
    pub rollup: Rollup,
    pub items: Vec<RelatedItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelatedItem {
    pub target: ObjectRef,
    /// `metadata.uid` of the row (cursor restoration); empty for a missing reference.
    pub uid: Arc<str>,
    /// Kind label, set only when a view mixes kinds (owners, generic children).
    pub kind: Option<Arc<str>>,
    pub status: Badge,
    pub created: Option<i64>,
    /// One per `RelatedView::columns`.
    pub cells: Vec<Arc<str>>,
    /// A named reference that does not exist (or whose uid differs from the expected one).
    pub missing: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rollup {
    pub total: usize,
    /// None when the kind has no notion of readiness.
    pub ready: Option<usize>,
    /// Desired count, when the definition supplies one.
    pub want: Option<i64>,
    pub tone: Tone,
}

impl Rollup {
    /// From per-row `(tone, ready)` verdicts. Zero rows is neutral, or warn when something is
    /// wanted; any bad row is bad; everything ready (of `max(want, total)`) is good; a kind
    /// without readiness stays neutral; otherwise warn. `ready` counts the rows that are not
    /// known to be unready.
    pub fn of(rows: impl IntoIterator<Item = (Tone, Option<bool>)>, want: Option<i64>) -> Self {
        let (mut total, mut ready, mut judged, mut bad) = (0usize, 0usize, false, false);
        for (tone, is_ready) in rows {
            total += 1;
            bad |= tone == Tone::Bad;
            judged |= is_ready.is_some();
            // Among rows that can be unready, one that cannot (a Service next to pods) is fine.
            ready += usize::from(is_ready != Some(false));
        }
        let wanted = want.filter(|want| *want > 0);
        let denominator = (wanted.unwrap_or(0).max(0) as usize).max(total);
        let tone = if total == 0 {
            if wanted.is_some() { Tone::Warn } else { Tone::Neutral }
        } else if bad {
            Tone::Bad
        } else if !judged {
            if wanted.is_some_and(|want| (total as i64) < want) { Tone::Warn } else { Tone::Neutral }
        } else if ready == denominator {
            Tone::Good
        } else {
            Tone::Warn
        };
        Rollup { total, ready: (judged || (total == 0 && wanted.is_some())).then_some(ready), want, tone }
    }

    /// The count things are measured against: the desired count, or what exists if that is more.
    pub fn denominator(&self) -> usize {
        (self.want.unwrap_or(0).max(0) as usize).max(self.total)
    }

    /// "5/6 ready", "6/6 ready", or "3" when readiness is unknown.
    pub fn text(&self) -> String {
        match self.ready {
            Some(ready) => format!("{ready}/{} ready", self.denominator()),
            None => self.total.to_string(),
        }
    }
}

/// Where "open full table" goes.
#[derive(Clone, Debug, PartialEq)]
pub struct TableLink {
    pub ty: TypeKey,
    pub namespace: Option<Arc<str>>,
    pub query: TableQuery,
    /// Text search that approximates the filter, for a table pane without `TableFilter`.
    pub search: Option<Arc<str>>,
    /// "Pods of opensearchcluster/search-main".
    pub label: Arc<str>,
}

/// Order for "problems first": bad, warn, info, neutral, good.
pub fn tone_rank(tone: Tone) -> u8 {
    match tone {
        Tone::Bad => 0,
        Tone::Warn => 1,
        Tone::Info => 2,
        Tone::Neutral => 3,
        Tone::Good => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollups_follow_the_rule() {
        let rollup = |rows: &[(Tone, Option<bool>)], want| Rollup::of(rows.iter().copied(), want);
        let good = (Tone::Good, Some(true));
        let warn = (Tone::Warn, Some(false));
        let bad = (Tone::Bad, Some(false));
        let plain = (Tone::Neutral, None);

        let r = rollup(&[], None);
        assert_eq!((r.total, r.ready, r.tone, r.text().as_str()), (0, None, Tone::Neutral, "0"));
        let r = rollup(&[], Some(3));
        assert_eq!((r.ready, r.tone, r.text().as_str()), (Some(0), Tone::Warn, "0/3 ready"));
        let r = rollup(&[good, good, good], Some(3));
        assert_eq!((r.tone, r.text().as_str()), (Tone::Good, "3/3 ready"));
        let r = rollup(&[good, good, warn], None);
        assert_eq!((r.tone, r.text().as_str()), (Tone::Warn, "2/3 ready"));
        let r = rollup(&[good, good], Some(3));
        assert_eq!((r.tone, r.text().as_str()), (Tone::Warn, "2/3 ready"), "fewer than wanted is not good");
        let r = rollup(&[good, good, good, good], Some(3));
        assert_eq!((r.tone, r.text().as_str()), (Tone::Good, "4/4 ready"), "a surge counts what exists");
        let r = rollup(&[good, bad], Some(2));
        assert_eq!((r.tone, r.text().as_str()), (Tone::Bad, "1/2 ready"));
        let r = rollup(&[plain, plain, plain], None);
        assert_eq!((r.ready, r.tone, r.text().as_str()), (None, Tone::Neutral, "3"));
        assert_eq!(rollup(&[good, good], Some(0)).tone, Tone::Good, "wanting nothing is not a target");
    }

    #[test]
    fn tables_size_their_columns() {
        let rows = vec![
            vec![Value::mono("api"), Value::text("x".repeat(80)), Value::Missing],
            vec![Value::mono("a-much-longer-name"), Value::text("short"), Value::badge("Running", Tone::Good)],
        ];
        let table = DataTable::sized(&["Name", "Image", "State"], Some(1), rows, "None");
        let widths: Vec<_> = table.columns.iter().map(|c| c.width).collect();
        assert_eq!(widths, [Width::Chars(18), Width::Flex, Width::Chars(9)]);
        let table = DataTable::sized(&["A", "B"], None, vec![vec![Value::text("x".repeat(80)), Value::Missing]], "");
        assert_eq!(table.columns.iter().map(|c| c.width).collect::<Vec<_>>(), [Width::Chars(44), Width::Chars(6)]);
        let many = (0..250).map(|n| vec![Value::text(n.to_string())]).collect();
        let table = DataTable::sized(&["N"], None, many, "");
        assert_eq!((table.rows.len(), table.truncated), (limits::MAX_TABLE_ROWS, 50));
    }

    #[test]
    fn slots_are_filled_once() {
        let mut page = Page {
            source: "test".into(),
            header: Header::default(),
            sections: vec![
                Section::new("a", "A", SectionBody::Fields(Vec::new())),
                Section::new("s", "S", SectionBody::Slot),
            ],
            youngest: None,
            diagnostics: Vec::new(),
        };
        assert!(!page.fill_slot("a", SectionBody::Badges(Vec::new())), "not a slot");
        assert!(page.fill_slot("s", SectionBody::Badges(vec![Badge::new("x", Tone::Good)])));
        assert!(!page.fill_slot("s", SectionBody::Badges(Vec::new())), "already filled");
        page.insert_after("a", Section::new("b", "B", SectionBody::Fields(Vec::new())));
        page.insert_after("nope", Section::new("z", "Z", SectionBody::Fields(Vec::new())));
        assert_eq!(page.sections.iter().map(|s| &*s.id).collect::<Vec<_>>(), ["a", "b", "s", "z"]);
        page.push_badge(Badge::new("Paused", Tone::Warn).tooltip("why"));
        assert_eq!(page.header.badges[0].tooltip.as_deref(), Some("why"));
    }
}
