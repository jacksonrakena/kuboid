//! Related resources: the queries a page asks for, and the view built from their rows.
//!
//! A [`RelatedQuery`] is planned (purely) from the object by [`super::PageSpec::queries`]. The
//! app turns it into narrowed Table watches ([`RelatedQuery::watches`]) and hands the rows back
//! as a [`RelatedSet`]; [`view`] turns those into what the page shows: a status per row, a
//! rollup, optional grouping by a label, problems first, at most `limit` items.
//!
//! | Relation | Planned as |
//! |---|---|
//! | label / field selector | one watch with server-side selectors |
//! | children (`owner_uid`) | one namespaced watch that captures owner uids, shared by every page looking for children there; the rows are picked here ([`RelatedData::narrowed`]) |
//! | by name | one `metadata.name=` watch per name |
//! | narrowed list (`filter`) | the list's watch; rows are picked here by a Table cell |

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value as Json;

use super::PageContext;
pub use super::def::SortDef as Sort;
use super::health::{self, Health, StatusRule, row_health};
use super::model::{
    Badge, Column, RelatedGroup, RelatedItem, RelatedState, RelatedView, Rollup, TableLink, Tone, Width, limits,
    tone_rank,
};
use super::template::add_counts;
use crate::format::cell_text;
use crate::model::natural_cmp;
use crate::types::{Cell, ColumnDef, OWNER_FORMAT, ObjectRef, ResourceType, Row, Scope, TableQuery};

/// The `problem` of a by-name query whose names evaluate to nothing.
pub const NOTHING_REFERENCED: &str = "Nothing is referenced";

/// A kind as a definition names it: group, kind and maybe a version.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeRef {
    pub group: Arc<str>,
    pub kind: Arc<str>,
    pub version: Option<Arc<str>>,
}

impl TypeRef {
    pub fn new(group: &str, kind: &str) -> Self {
        Self { group: group.into(), kind: kind.into(), version: None }
    }

    /// From an `apiVersion` (`apps/v1`, `v1`) and a kind.
    pub fn from_api_version(api_version: &str, kind: &str) -> Self {
        let (group, version) = api_version.rsplit_once('/').unwrap_or(("", api_version));
        Self {
            group: group.into(),
            kind: kind.into(),
            version: Some(version.into()).filter(|v: &Arc<str>| !v.is_empty()),
        }
    }
}

/// Exact version when served, else any version of the group (the first discovery lists, which
/// is the preferred one). Kinds compare ignoring case. Same rule as the app's `resolve_kind`.
pub fn resolve_type<'a>(types: &'a [ResourceType], r: &TypeRef) -> Option<&'a ResourceType> {
    let mut candidates = types.iter().filter(|t| *t.key.group == *r.group && t.kind.eq_ignore_ascii_case(&r.kind));
    let first = candidates.next()?;
    match &r.version {
        Some(version) if *first.key.version != **version => {
            Some(candidates.find(|t| *t.key.version == **version).unwrap_or(first))
        }
        _ => Some(first),
    }
}

/// `Pod` → `Pods`, `Ingress` → `Ingresses`, `NetworkPolicy` → `NetworkPolicies`.
pub fn plural_title(kind: &str) -> String {
    let lower = kind.to_ascii_lowercase();
    if lower.ends_with('s') || lower.ends_with('x') || lower.ends_with("ch") {
        format!("{kind}es")
    } else if lower.ends_with('y') && !lower.ends_with("ay") && !lower.ends_with("ey") && !lower.ends_with("oy") {
        format!("{}ies", &kind[..kind.len() - 1])
    } else {
        format!("{kind}s")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum QueryScope {
    Namespace(Arc<str>),
    Cluster,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Select {
    /// Label selector, evaluated by the API server.
    pub labels: Option<String>,
    /// Field selector, evaluated by the API server.
    pub fields: Option<String>,
    /// Keep only objects with an ownerReference to this uid. The watch lists the collection
    /// with owner uids captured and is shared; [`RelatedData::narrowed`] picks the rows.
    pub owner_uid: Option<Arc<str>>,
    /// By name: one watch each. At most `MAX_NAMES`; the rest are counted in `dropped_names`.
    pub names: Vec<NameRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NameRef {
    pub name: Arc<str>,
    /// Expected uid (owner references): a different object of that name is flagged.
    pub uid: Option<Arc<str>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelatedQuery {
    /// Unique on the page. Expansions share a prefix: `owners/0`, `children/pods`.
    pub id: Arc<str>,
    pub title: Arc<str>,
    pub target: TypeRef,
    pub scope: QueryScope,
    pub select: Select,
    pub label_columns: Vec<Arc<str>>,
    pub group_by: Option<Arc<str>>,
    /// Table headers shown per item; empty: the kind's defaults.
    pub columns: Vec<Arc<str>>,
    pub status: Option<StatusRule>,
    pub want: Option<i64>,
    pub limit: usize,
    /// Roll up into the page header.
    pub header: bool,
    pub dropped_names: usize,
    /// Keep only the rows whose Table cell matches ([`RelatedData::narrowed`]).
    pub filter: Option<RowFilter>,
    /// By name: a name that finds nothing is left out instead of listed as "Not found".
    pub optional: bool,
    /// Order within the same health.
    pub sort: Sort,
    /// Why the query cannot be made; when set nothing is sent and the view is `Unavailable`.
    pub problem: Option<Arc<str>>,
}

/// Which rows of a listed collection belong to the object, by a Table cell.
#[derive(Clone, Debug, PartialEq)]
pub enum RowFilter {
    /// The cell under `column` is exactly `value` (trimmed).
    Equals { column: Arc<str>, value: Arc<str> },
    /// The cell under `column` is a selector as `kubectl get -o wide` prints it
    /// (`app=web,tier=db`) and every requirement is among `labels`. An empty selector selects
    /// nothing.
    Selects { column: Arc<str>, labels: Vec<(Arc<str>, Arc<str>)> },
}

impl RowFilter {
    fn keeps(&self, columns: &[ColumnDef], row: &Row) -> bool {
        let (RowFilter::Equals { column, .. } | RowFilter::Selects { column, .. }) = self;
        let Some(cell) = health::cell(columns, row, column) else { return false };
        let text = cell_text(cell, 0);
        let text = text.trim();
        match self {
            RowFilter::Equals { value, .. } => text == &**value,
            RowFilter::Selects { labels, .. } => {
                !text.is_empty()
                    && text != "<none>"
                    && text.split(',').all(|requirement| match requirement.trim().split_once('=') {
                        Some((key, value)) => labels.iter().any(|(k, v)| **k == *key.trim() && **v == *value.trim()),
                        None => false,
                    })
            }
        }
    }
}

impl RelatedQuery {
    /// A query with the defaults; fill in `select` (and whatever else) with struct update.
    pub fn new(id: impl Into<Arc<str>>, title: impl Into<Arc<str>>, target: TypeRef, scope: QueryScope) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            target,
            scope,
            select: Select::default(),
            label_columns: Vec::new(),
            group_by: None,
            columns: Vec::new(),
            status: None,
            want: None,
            limit: limits::DEFAULT_RELATED_LIMIT,
            header: false,
            dropped_names: 0,
            filter: None,
            optional: false,
            sort: Sort::Name,
            problem: None,
        }
    }

    /// The id without an expansion suffix: `owners/1` → `owners`.
    pub fn base_id(&self) -> &str {
        self.id.split('/').next().unwrap_or(&self.id)
    }

    pub fn is_by_name(&self) -> bool {
        !self.select.names.is_empty()
    }

    /// The engine requests this query needs, given the resolved type. Pure. Empty when the
    /// query has a `problem`.
    pub fn watches(&self, ty: &ResourceType) -> Vec<(Scope, TableQuery)> {
        if self.problem.is_some() {
            return Vec::new();
        }
        let scope = match &self.scope {
            QueryScope::Namespace(ns) if ty.namespaced => Scope::Namespace(ns.clone()),
            _ => Scope::All,
        };
        let select = &self.select;
        if select.names.is_empty() {
            let query = TableQuery {
                label_selector: select.labels.clone(),
                field_selector: select.fields.clone(),
                owner_column: select.owner_uid.is_some(),
                label_columns: self.label_columns.clone(),
            };
            return vec![(scope, query)];
        }
        let by_name = |name: &NameRef| {
            let mut fields = format!("metadata.name={}", escape_field_value(&name.name));
            if let Some(more) = select.fields.as_deref().filter(|f| !f.is_empty()) {
                fields.push(',');
                fields.push_str(more);
            }
            let query = TableQuery {
                label_selector: select.labels.clone(),
                field_selector: Some(fields),
                owner_column: select.owner_uid.is_some(),
                label_columns: self.label_columns.clone(),
            };
            (scope.clone(), query)
        };
        select.names.iter().map(by_name).collect()
    }

    /// Where "open full table" goes; None for by-name queries, queries that were not made
    /// and narrowed lists (the table would show the whole list, not what is listed here).
    /// `owner` is the name of the object the page is about.
    pub fn table_link(&self, ty: &ResourceType, owner_kind: &str, owner: &str) -> Option<TableLink> {
        if self.is_by_name() || self.filter.is_some() || (self.problem.is_some() && self.select.labels.is_none()) {
            return None;
        }
        let namespace = match &self.scope {
            QueryScope::Namespace(ns) if ty.namespaced => Some(ns.clone()),
            _ => None,
        };
        let select = &self.select;
        // Children and label-selected objects are usually named after their owner.
        let named_after_owner = select.owner_uid.is_some() || select.labels.is_some();
        Some(TableLink {
            ty: ty.key.clone(),
            namespace,
            query: TableQuery {
                label_selector: select.labels.clone(),
                field_selector: select.fields.clone(),
                ..TableQuery::default()
            },
            search: named_after_owner.then(|| owner.into()),
            label: format!("{} of {}/{owner}", self.title, owner_kind.to_lowercase()).into(),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Selectors
// ---------------------------------------------------------------------------------------------

/// A Kubernetes label value: at most 63 of `[A-Za-z0-9_.-]`, starting and ending alphanumeric
/// (or empty).
pub fn is_label_value(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() <= 63
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && bytes.first().is_none_or(u8::is_ascii_alphanumeric)
        && bytes.last().is_none_or(u8::is_ascii_alphanumeric)
}

/// A label key: an optional DNS prefix and `/`, then a name of the same alphabet as a value.
pub fn is_label_key(key: &str) -> bool {
    let (prefix, name) = match key.rsplit_once('/') {
        Some((prefix, name)) => (Some(prefix), name),
        None => (None, key),
    };
    !name.is_empty()
        && is_label_value(name)
        && prefix.is_none_or(|p| {
            !p.is_empty() && p.len() <= 253 && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        })
}

/// Backslash-escapes `\`, `,` and `=` in a field selector value.
pub fn escape_field_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '\\' | ',' | '=') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `key=value`, checked: an invalid key or value is an error, never a wider selector.
pub(super) fn requirement(key: &str, value: &str) -> Result<String, String> {
    if !is_label_key(key) {
        return Err(format!("{key:?} is not a valid label key"));
    }
    if !is_label_value(value) {
        return Err(format!("{value:?} is not a valid value for the label {key}"));
    }
    Ok(format!("{key}={value}"))
}

/// The label-selector requirements of `value`: a LabelSelector (an object whose only keys are
/// `matchLabels` / `matchExpressions`) or a plain map of `key: value`. Never widened: an
/// invalid key, value or operator is an error.
pub fn selector_requirements(value: &Json) -> Result<Vec<String>, String> {
    let Some(map) = value.as_object() else {
        return Err("the selector is not an object".into());
    };
    let is_label_selector = !map.is_empty() && map.keys().all(|key| key == "matchLabels" || key == "matchExpressions");
    let mut out = Vec::new();
    let mut plain = |labels: &serde_json::Map<String, Json>| -> Result<(), String> {
        for (key, value) in labels {
            let Some(value) = value.as_str() else {
                return Err(format!("the value of the label {key} is not a string"));
            };
            out.push(requirement(key, value)?);
        }
        Ok(())
    };
    if !is_label_selector {
        plain(map)?;
        return Ok(out);
    }
    if let Some(labels) = map.get("matchLabels").and_then(Json::as_object) {
        plain(labels)?;
    }
    for expression in map.get("matchExpressions").and_then(Json::as_array).map_or(&[][..], Vec::as_slice) {
        let key = expression.get("key").and_then(Json::as_str).unwrap_or_default();
        if !is_label_key(key) {
            return Err(format!("{key:?} is not a valid label key"));
        }
        let values: Vec<&str> = expression
            .get("values")
            .and_then(Json::as_array)
            .map(|values| values.iter().filter_map(Json::as_str).collect())
            .unwrap_or_default();
        if let Some(bad) = values.iter().find(|value| !is_label_value(value)) {
            return Err(format!("{bad:?} is not a valid value for the label {key}"));
        }
        let operator = expression.get("operator").and_then(Json::as_str).unwrap_or_default();
        out.push(match operator {
            "In" if !values.is_empty() => format!("{key} in ({})", values.join(",")),
            "NotIn" if !values.is_empty() => format!("{key} notin ({})", values.join(",")),
            "Exists" => key.to_owned(),
            "DoesNotExist" => format!("!{key}"),
            other => return Err(format!("unsupported selector operator {other:?} for the label {key}")),
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Rows handed back by the app
// ---------------------------------------------------------------------------------------------

/// Related rows as the app hands them to [`super::PageSpec::build`]: borrowed from the stores.
#[derive(Default)]
pub struct RelatedData<'a> {
    pub sets: Vec<RelatedSet<'a>>,
}

impl<'a> RelatedData<'a> {
    /// The set of the query with exactly this id.
    pub fn get(&self, id: &str) -> Option<&RelatedSet<'a>> {
        self.sets.iter().find(|set| &*set.query.id == id)
    }

    /// The sets of a query and its expansions: `owners` finds `owners/0`, `owners/1`.
    pub fn family<'s>(&'s self, id: &'s str) -> impl Iterator<Item = &'s RelatedSet<'a>> {
        self.sets.iter().filter(move |set| set.query.base_id() == id)
    }

    /// The same sets with only the rows each query is about: the children of its
    /// `select.owner_uid` (the watch lists the whole collection with owner uids captured) and
    /// the rows its `filter` keeps. [`super::PageSpec::build`] does this first, so nothing
    /// downstream (sections, joins, hooks) sees a row that does not belong to the object.
    pub fn narrowed(&self) -> RelatedData<'a> {
        let sets = self.sets.iter().map(|set| {
            let query = set.query;
            let rows = match (&query.select.owner_uid, &query.filter) {
                (None, None) => set.rows.clone(),
                (owner, filter) => {
                    // Without the owner column (a store that has not announced its columns)
                    // nothing can be claimed.
                    let owners_at = set.columns.iter().position(|column| &*column.format == OWNER_FORMAT);
                    let owned = |row: &Row| match owner {
                        None => true,
                        Some(uid) => owners_at
                            .and_then(|at| row.cells.get(at))
                            .and_then(Cell::as_text)
                            .is_some_and(|owners| owners.split(' ').any(|owner| *owner == **uid)),
                    };
                    let kept = |row: &Row| filter.as_ref().is_none_or(|filter| filter.keeps(set.columns, row));
                    set.rows.iter().copied().filter(|row| owned(row) && kept(row)).collect()
                }
            };
            RelatedSet { query, ty: set.ty, state: set.state.clone(), columns: set.columns, rows }
        });
        RelatedData { sets: sets.collect() }
    }
}

pub struct RelatedSet<'a> {
    pub query: &'a RelatedQuery,
    /// None: this cluster does not serve the kind.
    pub ty: Option<&'a ResourceType>,
    pub state: SetState,
    pub columns: &'a [ColumnDef],
    pub rows: Vec<&'a Row>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SetState {
    Loading,
    Ready,
    Forbidden(Arc<str>),
    Failed(Arc<str>),
}

impl RelatedSet<'_> {
    /// The cell of `row` under the Table header `header` (ignoring case).
    pub fn cell<'r>(&self, row: &'r Row, header: &str) -> Option<&'r Cell> {
        health::cell(self.columns, row, header)
    }

    /// The value of label `key` on `row`; the key must be in the query's `label_columns`.
    pub fn label<'r>(&self, row: &'r Row, key: &str) -> Option<&'r str> {
        let at = self.columns.iter().position(|c| *c.name == *key && &*c.format == "label")?;
        row.cells.get(at)?.as_text()
    }

    pub fn health(&self, row: &Row) -> Health {
        match self.ty {
            Some(ty) => row_health(&ty.key, self.columns, row, self.query.status.as_ref()),
            None => Health { text: "".into(), tone: Tone::Neutral, ready: None },
        }
    }

    /// The link target of `row`.
    pub fn target(&self, row: &Row) -> Option<ObjectRef> {
        self.ty.map(|ty| ObjectRef {
            ty: ty.key.clone(),
            namespace: row.namespace.clone().filter(|_| ty.namespaced),
            name: row.name.clone(),
        })
    }

    /// Whether rows can be trusted to be complete.
    pub fn is_ready(&self) -> bool {
        self.state == SetState::Ready && self.query.problem.is_none() && self.ty.is_some()
    }

    /// The rollup of all rows (not just the listed ones).
    pub fn rollup(&self) -> Rollup {
        Rollup::of(
            self.rows.iter().map(|row| {
                let health = self.health(row);
                (health.tone, health.ready)
            }),
            self.query.want,
        )
    }

    fn state(&self) -> RelatedState {
        if let Some(problem) = &self.query.problem {
            return RelatedState::Unavailable(problem.clone());
        }
        if self.ty.is_none() {
            return RelatedState::Unavailable(format!("This cluster does not serve {}", self.query.target.kind).into());
        }
        match &self.state {
            SetState::Loading => RelatedState::Loading,
            SetState::Ready => RelatedState::Ready,
            SetState::Forbidden(message) => RelatedState::Forbidden(message.clone()),
            SetState::Failed(message) => RelatedState::Failed(message.clone()),
        }
    }
}

/// One row (or one name that found nothing) of a view, before it is decided whether it is
/// listed: only what ordering, grouping and the rollups need.
struct Entry<'a> {
    set: usize,
    /// None: a named reference that does not exist.
    row: Option<&'a Row>,
    name: &'a Arc<str>,
    /// Status text of the row (empty for a missing reference).
    health: Arc<str>,
    tone: Tone,
    ready: Option<bool>,
    /// An object of the name exists but its uid is not the one referenced.
    replaced: bool,
    group: Option<&'a str>,
}

/// Rows -> view: health per row, rollup, grouping by a label column, worst-first ordering,
/// limit.
pub fn view(set: &RelatedSet, cx: &PageContext) -> RelatedView {
    merged_view(&[set], cx)
}

/// The rollup beside a related section's title: shown once the list answered, when there is
/// something to count (or something was wanted).
pub fn section_summary(view: &RelatedView) -> Option<Badge> {
    (view.state == RelatedState::Ready && (view.rollup.total > 0 || view.rollup.want.is_some_and(|want| want > 0)))
        .then(|| Badge::new(view.rollup.text(), view.rollup.tone))
}

/// One view over several sets of the same family (`owners/0`, `owners/1`; the generic
/// children). With more than one kind each item is labelled with its kind.
///
/// Every row is judged (health, group) for the rollups, but only the `limit` items that are
/// listed get their cells formatted.
pub fn merged_view(sets: &[&RelatedSet], cx: &PageContext) -> RelatedView {
    let Some(first) = sets.first() else {
        return RelatedView {
            query: "".into(),
            kind: "".into(),
            state: RelatedState::Unavailable("Nothing to look up".into()),
            rollup: Rollup::default(),
            columns: Vec::new(),
            groups: Vec::new(),
            hidden: 0,
            open: None,
        };
    };
    let query = first.query;
    let mixed = sets.iter().any(|set| set.query.target.kind != query.target.kind);

    // Cell columns: the definition's, else the kind's defaults. Mixed kinds show none.
    let headers: Vec<Arc<str>> = if mixed {
        Vec::new()
    } else if !query.columns.is_empty() {
        query.columns.clone()
    } else {
        match first.ty.map(|ty| health::default_columns(&ty.key)) {
            Some(defaults) if !defaults.is_empty() => defaults.iter().map(|header| Arc::from(*header)).collect(),
            _ => health::fallback_columns(first.columns),
        }
    };
    // A list across namespaces says where each object lives.
    let with_namespace = !mixed
        && sets.iter().all(|set| set.query.scope == QueryScope::Cluster && set.ty.is_some_and(|ty| ty.namespaced));
    let group_titles: Vec<Option<String>> =
        sets.iter().map(|set| set.ty.filter(|_| mixed).map(|ty| plural_title(&ty.kind))).collect();

    let mut entries: Vec<Entry> = Vec::new();
    for (at, set) in sets.iter().enumerate() {
        if set.ty.is_none() {
            continue;
        }
        let names = &set.query.select.names;
        for row in &set.rows {
            let health = set.health(row);
            // An owner reference names a uid: another object of that name is not the owner.
            let replaced = !names.is_empty()
                && names
                    .iter()
                    .find(|n| n.name == row.name)
                    .and_then(|n| n.uid.as_ref())
                    .is_some_and(|uid| **uid != *row.uid);
            entries.push(Entry {
                set: at,
                row: Some(row),
                name: &row.name,
                tone: if replaced { Tone::Warn } else { health.tone },
                ready: if replaced { Some(false) } else { health.ready },
                health: health.text,
                replaced,
                group: match &group_titles[at] {
                    Some(title) => Some(title.as_str()),
                    None => set.query.group_by.as_deref().and_then(|key| set.label(row, key)),
                },
            });
        }
        // Named references that found nothing (only once the lookups have answered).
        if set.state == SetState::Ready && set.query.problem.is_none() && !set.query.optional {
            for name in names.iter().filter(|n| !set.rows.iter().any(|row| row.name == n.name)) {
                entries.push(Entry {
                    set: at,
                    row: None,
                    name: &name.name,
                    health: "".into(),
                    tone: Tone::Warn,
                    ready: Some(false),
                    replaced: false,
                    group: group_titles[at].as_deref(),
                });
            }
        }
    }

    let want = sets.iter().filter_map(|set| set.query.want).reduce(add_counts);
    let rollup = Rollup::of(entries.iter().map(|e| (e.tone, e.ready)), want);
    let total = entries.len();
    let limit = query.limit.max(1);

    // Problems first and then by name, or by age alone (a history); the limit applies to
    // the whole view. Only the listed part is put in order.
    let order = |a: &Entry, b: &Entry| {
        let created = |e: &Entry| e.row.and_then(|row| row.created);
        // Names break ties the way the order runs: the Jobs of a CronJob made in the same
        // second are numbered by their schedule.
        match query.sort {
            Sort::Name => tone_rank(a.tone).cmp(&tone_rank(b.tone)).then_with(|| natural_cmp(a.name, b.name)),
            Sort::Newest => created(b).cmp(&created(a)).then_with(|| natural_cmp(b.name, a.name)),
            Sort::Oldest => created(a).cmp(&created(b)).then_with(|| natural_cmp(a.name, b.name)),
        }
    };
    if total > limit {
        entries.select_nth_unstable_by(limit, order);
    }
    let listed = total.min(limit);
    entries[..listed].sort_by(order);
    let hidden = total - listed;

    let item = |entry: &Entry| -> RelatedItem {
        let set = sets[entry.set];
        // Entries are only made for sets whose type is known.
        let ty = set.ty.unwrap_or_else(|| unreachable!("an entry of a set without a type"));
        let namespace = match (entry.row, &set.query.scope) {
            (Some(row), _) => row.namespace.clone().filter(|_| ty.namespaced),
            (None, QueryScope::Namespace(ns)) if ty.namespaced => Some(ns.clone()),
            (None, _) => None,
        };
        let mut cells: Vec<Arc<str>> = Vec::with_capacity(headers.len() + usize::from(with_namespace));
        if with_namespace {
            cells.push(namespace.clone().unwrap_or_else(|| "".into()));
        }
        cells.extend(headers.iter().map(|header| {
            entry
                .row
                .and_then(|row| set.cell(row, header))
                .map_or_else(|| "".into(), |cell| cell_text(cell, cx.now).into())
        }));
        let status = match (entry.row, entry.replaced) {
            (None, _) => Badge::new("Not found", Tone::Warn),
            (Some(_), true) => Badge::new("Different object", Tone::Warn)
                .tooltip("An object of this name exists, but it is not the one referenced (its uid differs)"),
            (Some(_), false) => Badge::new(entry.health.clone(), entry.tone),
        };
        RelatedItem {
            target: ObjectRef { ty: ty.key.clone(), namespace, name: entry.name.clone() },
            uid: entry.row.map_or_else(|| "".into(), |row| row.uid.clone()),
            kind: mixed.then(|| ty.kind.clone()),
            status,
            created: entry.row.and_then(|row| row.created),
            cells,
            missing: entry.row.is_none() || entry.replaced,
        }
    };

    let grouped = query.group_by.is_some() || mixed;
    let mut groups: Vec<RelatedGroup> = Vec::new();
    if grouped {
        // Group rollups cover every row; only the listed items are built.
        type Members = (Vec<(Tone, Option<bool>)>, Vec<RelatedItem>);
        let mut by_group: BTreeMap<(bool, &str), Members> = BTreeMap::new();
        for (at, entry) in entries.iter().enumerate() {
            let slot = by_group.entry((entry.group.is_none(), entry.group.unwrap_or("(none)"))).or_default();
            slot.0.push((entry.tone, entry.ready));
            if at < listed {
                slot.1.push(item(entry));
            }
        }
        let mut ordered: Vec<_> = by_group.into_iter().collect();
        ordered.sort_by(|((a_none, a), _), ((b_none, b), _)| a_none.cmp(b_none).then_with(|| natural_cmp(a, b)));
        for ((_, title), (verdicts, items)) in ordered {
            groups.push(RelatedGroup { title: Some(title.into()), rollup: Rollup::of(verdicts, None), items });
        }
    } else if total > 0 {
        let items: Vec<RelatedItem> = entries[..listed].iter().map(item).collect();
        groups.push(RelatedGroup { title: None, rollup: rollup.clone(), items });
    }

    // One state for the family: a failure of any part shows; forbidden parts of a mixed view
    // collapse into one muted line.
    let states: Vec<RelatedState> = sets.iter().map(|set| set.state()).collect();
    let state = if sets.len() == 1 {
        states[0].clone()
    } else if let Some(failed) = states.iter().find(|s| matches!(s, RelatedState::Failed(_))) {
        failed.clone()
    } else if states.contains(&RelatedState::Ready) {
        if states.contains(&RelatedState::Loading) && total == 0 { RelatedState::Loading } else { RelatedState::Ready }
    } else if states.contains(&RelatedState::Loading) {
        RelatedState::Loading
    } else {
        states.iter().find(|s| matches!(s, RelatedState::Forbidden(_))).unwrap_or(&states[0]).clone()
    };
    if sets.len() > 1 && state == RelatedState::Ready {
        let forbidden: Vec<String> = sets
            .iter()
            .zip(&states)
            .filter(|(_, state)| matches!(state, RelatedState::Forbidden(_)))
            .map(|(set, _)| plural_title(&set.query.target.kind))
            .collect();
        if !forbidden.is_empty() {
            groups.push(RelatedGroup {
                title: Some(format!("Not allowed to list {}", forbidden.join(", ")).into()),
                rollup: Rollup::default(),
                items: Vec::new(),
            });
        }
    }

    let titles = with_namespace.then(|| Arc::from("Namespace")).into_iter().chain(headers.iter().cloned());
    let columns = titles.enumerate().map(|(at, title)| {
        let widest =
            groups.iter().flat_map(|g| &g.items).filter_map(|item| item.cells.get(at)).map(|c| c.chars().count());
        let width = widest.max().unwrap_or(0).max(title.chars().count()).clamp(6, 44) as u16;
        Column { title, width: Width::Chars(width) }
    });
    let open = match (sets.len(), first.ty) {
        (1, Some(ty)) => query.table_link(ty, &cx.ty.kind, cx.object_name),
        _ => None,
    };
    RelatedView {
        query: Arc::from(query.base_id()),
        kind: if mixed { "".into() } else { query.target.kind.clone() },
        state,
        rollup,
        columns: columns.collect(),
        groups,
        hidden,
        open,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::pages::testing::{self, ctx, rows};
    use crate::types::TypeKey;

    fn pods_query() -> RelatedQuery {
        RelatedQuery::new("pods", "Pods", TypeRef::new("", "Pod"), QueryScope::Namespace("team-search".into()))
    }

    fn find<'a>(types: &'a [ResourceType], group: &str, kind: &str) -> &'a ResourceType {
        resolve_type(types, &TypeRef::new(group, kind)).unwrap_or_else(|| panic!("{kind} is a test type"))
    }

    #[test]
    fn a_row_filter_keeps_what_its_column_says() {
        let (columns, table) = rows(
            &["Name", "Selector", "Reference"],
            &[
                &["one", "a=b", "Deployment/api"],
                &["both", " a=b, c=d ", "StatefulSet/api"],
                &["other", "a=b,c=x", "Deployment/web"],
                &["none", "<none>", ""],
                &["blank", "", "Deployment/api "],
                &["bare", "a", "deployment/api"],
            ],
        );
        let kept = |filter: RowFilter| -> Vec<&str> {
            table.iter().filter(|row| filter.keeps(&columns, row)).map(|row| &*row.name).collect()
        };
        let labels = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (Arc::from(*k), Arc::from(*v))).collect();
        let selects = |pairs: &[(&str, &str)]| RowFilter::Selects { column: "Selector".into(), labels: labels(pairs) };
        // Every requirement of the selector must be among the labels; a Service without a
        // selector, and a requirement kubectl would not print for one, select nothing.
        assert_eq!(kept(selects(&[("a", "b"), ("c", "d")])), ["one", "both"]);
        assert_eq!(kept(selects(&[("a", "b")])), ["one"]);
        assert_eq!(kept(selects(&[("a", "")])), [""; 0]);
        assert_eq!(kept(selects(&[])), [""; 0]);
        // Equality is of the whole cell, trimmed, and exact about case.
        let equals = |value: &str| RowFilter::Equals { column: "Reference".into(), value: value.into() };
        assert_eq!(kept(equals("Deployment/api")), ["one", "blank"]);
        assert_eq!(kept(equals("Deployment")), [""; 0]);
        // A table without the column claims nothing.
        let missing = RowFilter::Equals { column: "Targets".into(), value: "".into() };
        assert_eq!(kept(missing), [""; 0]);
    }

    #[test]
    fn watches_for_every_kind_of_relation() {
        let types = testing::types();
        let (pods, nodes) = (find(&types, "", "Pod"), find(&types, "", "Node"));
        let ns = || Scope::Namespace("team-search".into());

        // Label and field selectors: one server-side query in the object's namespace.
        let mut query = pods_query();
        query.select.labels = Some("app=api".into());
        query.select.fields = Some("spec.nodeName=node-1".into());
        query.label_columns = vec!["pool".into()];
        assert_eq!(
            query.watches(pods),
            [(
                ns(),
                TableQuery {
                    label_selector: Some("app=api".into()),
                    field_selector: Some("spec.nodeName=node-1".into()),
                    owner_column: false,
                    label_columns: vec!["pool".into()],
                }
            )]
        );

        // Children: the namespace's list with owner uids captured. The uid is not part of the
        // request, so every object looking for its children there shares the watch.
        let mut query = pods_query();
        query.select.owner_uid = Some("uid-1".into());
        assert_eq!(query.watches(pods), [(ns(), TableQuery { owner_column: true, ..TableQuery::default() })]);
        let mut sibling = pods_query();
        sibling.select.owner_uid = Some("uid-2".into());
        assert_eq!(sibling.watches(pods), query.watches(pods), "one store for both");

        // Selector plus owner check (a Deployment's ReplicaSets).
        query.select.labels = Some("app=api".into());
        let expected =
            TableQuery { label_selector: Some("app=api".into()), owner_column: true, ..TableQuery::default() };
        assert_eq!(query.watches(pods), [(ns(), expected)]);

        // By name: one watch per name.
        let mut query = pods_query();
        query.select.names =
            vec![NameRef { name: "a".into(), uid: None }, NameRef { name: "b=c".into(), uid: Some("u".into()) }];
        query.label_columns = vec!["pool".into()];
        let by_name = |name: &str| TableQuery {
            field_selector: Some(format!("metadata.name={name}")),
            label_columns: vec!["pool".into()],
            ..TableQuery::default()
        };
        assert_eq!(query.watches(pods), [(ns(), by_name("a")), (ns(), by_name("b\\=c"))]);
        query.select.fields = Some("status.phase=Running".into());
        assert_eq!(
            query.watches(pods)[0].1.field_selector.as_deref(),
            Some("metadata.name=a,status.phase=Running"),
            "other field requirements follow the name"
        );

        // Everything in a namespace.
        assert_eq!(pods_query().watches(pods), [(ns(), TableQuery::default())]);

        // Cluster scope, and cluster-scoped kinds whatever the scope says.
        let mut query = pods_query();
        query.scope = QueryScope::Cluster;
        query.select.fields = Some("spec.nodeName=node-1".into());
        assert_eq!(query.watches(pods)[0].0, Scope::All);
        let mut query = RelatedQuery::new("node", "Node", TypeRef::new("", "Node"), QueryScope::Namespace("x".into()));
        query.select.names = vec![NameRef { name: "node-1".into(), uid: None }];
        assert_eq!(query.watches(nodes)[0].0, Scope::All);

        // A query with a problem is never sent.
        let mut query = pods_query();
        query.problem = Some("no".into());
        assert!(query.watches(pods).is_empty());
    }

    #[test]
    fn table_links() {
        let types = testing::types();
        let pods = find(&types, "", "Pod");
        let mut query = pods_query();
        query.select.labels = Some("opster.io/opensearch-cluster=search-main".into());
        query.label_columns = vec!["pool".into()];
        let link =
            query.table_link(pods, "OpenSearchCluster", "search-main").expect("selector queries link to a table");
        assert_eq!(link.ty, pods.key);
        assert_eq!(link.namespace.as_deref(), Some("team-search"));
        assert_eq!(link.query.label_selector.as_deref(), Some("opster.io/opensearch-cluster=search-main"));
        assert!(link.query.label_columns.is_empty(), "the table pane does not need the label cells");
        assert_eq!(link.search.as_deref(), Some("search-main"));
        assert_eq!(&*link.label, "Pods of opensearchcluster/search-main");

        let mut by_name = pods_query();
        by_name.select.names = vec![NameRef { name: "a".into(), uid: None }];
        assert_eq!(by_name.table_link(pods, "Pod", "x"), None);
        let mut on_node = pods_query();
        on_node.scope = QueryScope::Cluster;
        on_node.select.fields = Some("spec.nodeName=node-1".into());
        let link = on_node.table_link(pods, "Node", "node-1").expect("link");
        assert_eq!((link.namespace, link.search), (None, None), "pods are not named after their node");
    }

    #[test]
    fn label_selectors() {
        let requirements = |value: Json| selector_requirements(&value).map(|r| r.join(","));
        assert_eq!(
            requirements(json!({"matchLabels": {"app": "api", "app.kubernetes.io/name": "api"}})).as_deref(),
            Ok("app=api,app.kubernetes.io/name=api")
        );
        let expressions = json!({"matchLabels": {"app": "api"}, "matchExpressions": [
            {"key": "tier", "operator": "In", "values": ["a", "b"]},
            {"key": "env", "operator": "NotIn", "values": ["dev"]},
            {"key": "canary", "operator": "Exists"},
            {"key": "legacy", "operator": "DoesNotExist"}
        ]});
        assert_eq!(requirements(expressions).as_deref(), Ok("app=api,tier in (a,b),env notin (dev),canary,!legacy"));
        // A plain map (Service spec.selector), even one with a key called matchLabels plus others.
        assert_eq!(requirements(json!({"app": "api", "tier": "web"})).as_deref(), Ok("app=api,tier=web"));
        // An empty selector has no requirement: the caller must not send it.
        assert_eq!(requirements(json!({})).as_deref(), Ok(""));
        assert_eq!(requirements(json!({"matchLabels": {}})).as_deref(), Ok(""));
        // Never widened.
        assert!(requirements(json!({"app": "has space"})).is_err());
        assert!(requirements(json!({"app": 3})).is_err());
        assert!(requirements(json!({"bad key": "x"})).is_err());
        assert!(requirements(json!({"matchExpressions": [{"key": "a", "operator": "Gt", "values": ["1"]}]})).is_err());
        assert!(requirements(json!({"matchExpressions": [{"key": "a", "operator": "In", "values": []}]})).is_err());
        assert!(requirements(json!("app=api")).is_err());
        assert!(
            is_label_value("")
                && is_label_value("a-b_c.d")
                && !is_label_value("-a")
                && !is_label_value(&"x".repeat(64))
        );
        assert!(is_label_key("opster.io/opensearch-cluster") && !is_label_key("/x") && !is_label_key("a/b/c d"));
        assert_eq!(escape_field_value("a,b=c\\d"), "a\\,b\\=c\\\\d");
    }

    #[test]
    fn types_resolve_like_the_app() {
        let mut types = testing::types();
        types.push(testing::ty("apps", "v1beta1", "replicasets", "ReplicaSet", true));
        let exact = TypeRef::from_api_version("apps/v1beta1", "ReplicaSet");
        assert_eq!(&*resolve_type(&types, &exact).expect("served").key.version, "v1beta1");
        let other = TypeRef::from_api_version("apps/v2", "ReplicaSet");
        assert_eq!(&*resolve_type(&types, &other).expect("any version").key.version, "v1");
        assert_eq!(
            &*resolve_type(&types, &TypeRef::new("apps", "replicaset")).expect("case").key.plural,
            "replicasets"
        );
        assert!(resolve_type(&types, &TypeRef::new("", "ReplicaSet")).is_none(), "the group must match");
        let core = TypeRef::from_api_version("v1", "Pod");
        assert_eq!((&*core.group, core.version.as_deref()), ("", Some("v1")));
        assert_eq!(plural_title("Pod"), "Pods");
        assert_eq!(plural_title("Ingress"), "Ingresses");
        assert_eq!(plural_title("NetworkPolicy"), "NetworkPolicies");
        assert_eq!(plural_title("Gateway"), "Gateways");
    }

    const POD_HEADERS: &[&str] = &["Name", "Ready", "Status", "Restarts", "Node", "label:pool"];

    fn pod_rows() -> (Vec<ColumnDef>, Vec<Row>) {
        rows(
            POD_HEADERS,
            &[
                &["c-masters-0", "1/1", "Running", "0", "node-a", "masters"],
                &["c-nodes-10", "1/1", "Running", "0", "node-b", "nodes"],
                &["c-nodes-2", "1/1", "Running", "1", "node-a", "nodes"],
                &["c-nodes-1", "0/1", "CrashLoopBackOff", "12", "node-c", "nodes"],
                &["c-masters-1", "0/1", "Pending", "0", "", "masters"],
                &["stray", "1/1", "Running", "0", "node-a", ""],
            ],
        )
    }

    #[test]
    fn views_group_order_and_limit() {
        let types = testing::types();
        let cx = ctx(&types, "OpenSearchCluster");
        let (columns, rows) = pod_rows();
        let mut query = pods_query();
        query.select.labels = Some("cluster=c".into());
        query.label_columns = vec!["pool".into()];
        query.group_by = Some("pool".into());
        query.want = Some(6);
        let set = RelatedSet {
            query: &query,
            ty: Some(find(&types, "", "Pod")),
            state: SetState::Ready,
            columns: &columns,
            rows: rows.iter().collect(),
        };
        let v = view(&set, &cx);
        assert_eq!((&*v.query, &*v.kind, &v.state), ("pods", "Pod", &RelatedState::Ready));
        assert_eq!((v.rollup.total, v.rollup.ready, v.rollup.tone), (6, Some(4), Tone::Bad));
        assert_eq!(v.rollup.text(), "4/6 ready");
        assert_eq!(v.columns.iter().map(|c| &*c.title).collect::<Vec<_>>(), ["Ready", "Status", "Restarts", "Node"]);
        // Groups by name, the unlabelled rows last; problems first within a group, then natural order.
        let groups: Vec<(Option<&str>, Vec<&str>, String)> = v
            .groups
            .iter()
            .map(|g| (g.title.as_deref(), g.items.iter().map(|i| &*i.target.name).collect(), g.rollup.text()))
            .collect();
        assert_eq!(
            groups,
            [
                (Some("masters"), vec!["c-masters-1", "c-masters-0"], "1/2 ready".to_owned()),
                (Some("nodes"), vec!["c-nodes-1", "c-nodes-2", "c-nodes-10"], "2/3 ready".to_owned()),
                (Some("(none)"), vec!["stray"], "1/1 ready".to_owned()),
            ]
        );
        let crashing = &v.groups[1].items[0];
        assert_eq!((&*crashing.status.text, crashing.status.tone), ("CrashLoopBackOff", Tone::Bad));
        assert_eq!(
            crashing.cells.iter().map(|c| &**c).collect::<Vec<_>>(),
            ["0/1", "CrashLoopBackOff", "12", "node-c"]
        );
        assert_eq!(crashing.target.namespace.as_deref(), Some("team-search"));
        assert!(v.open.is_some() && v.hidden == 0);

        // The limit keeps the worst; rollups still count everything.
        let mut limited = query.clone();
        limited.limit = 2;
        limited.group_by = None;
        limited.want = None;
        let set = RelatedSet { query: &limited, ..set };
        let v = view(&set, &cx);
        assert_eq!(v.hidden, 4);
        assert_eq!(v.items().map(|i| &*i.target.name).collect::<Vec<_>>(), ["c-nodes-1", "c-masters-1"]);
        assert_eq!((v.groups.len(), v.groups[0].title.as_deref()), (1, None));
        assert_eq!(v.rollup.text(), "4/6 ready");
        assert_eq!(v.rollup.tone, Tone::Bad);
    }

    #[test]
    fn a_history_is_ordered_by_age_and_the_limit_keeps_its_head() {
        let types = testing::types();
        let cx = ctx(&types, "CronJob");
        let (columns, mut rows) = rows(
            &["Name", "Status"],
            &[&["run-b", "Complete"], &["run-d", "Failed"], &["run-a", "Complete"], &["run-c", "Running"]],
        );
        // Created in the order a, b, c, d.
        for row in &mut rows {
            let age = match &*row.name {
                "run-a" => 400,
                "run-b" => 300,
                "run-c" => 200,
                _ => 100,
            };
            row.created = Some(testing::NOW - age);
        }
        let mut query =
            RelatedQuery::new("jobs", "Jobs", TypeRef::new("batch", "Job"), QueryScope::Namespace("ns".into()));
        query.select.labels = Some("cron=run".into());
        let names = |query: &RelatedQuery| -> Vec<String> {
            let set = RelatedSet {
                query,
                ty: Some(find(&types, "batch", "Job")),
                state: SetState::Ready,
                columns: &columns,
                rows: rows.iter().collect(),
            };
            view(&set, &cx).items().map(|item| item.target.name.to_string()).collect()
        };
        // By name: the failed run first, then the one still running.
        assert_eq!(names(&query), ["run-d", "run-c", "run-a", "run-b"]);
        // A history ignores the health; the limit keeps the newest (or oldest) runs.
        query.sort = Sort::Newest;
        assert_eq!(names(&query), ["run-d", "run-c", "run-b", "run-a"]);
        query.limit = 2;
        assert_eq!(names(&query), ["run-d", "run-c"]);
        query.sort = Sort::Oldest;
        assert_eq!(names(&query), ["run-a", "run-b"]);
    }

    #[test]
    fn a_limited_view_of_many_rows_lists_the_worst_and_counts_them_all() {
        // 20 000 pods, 3 of them broken, listed 50 at a time: the three are found wherever
        // they are, the roll-up counts every row, and only the listed rows become items.
        let types = testing::types();
        let cx = ctx(&types, "Node");
        let cells: Vec<[String; 3]> = (0..20_000)
            .map(|i| {
                let broken = matches!(i, 7 | 9_999 | 19_998);
                let (ready, status) = if broken { ("0/1", "CrashLoopBackOff") } else { ("1/1", "Running") };
                [format!("pod-{i}"), ready.to_owned(), status.to_owned()]
            })
            .collect();
        let borrowed: Vec<Vec<&str>> = cells.iter().map(|row| row.iter().map(String::as_str).collect()).collect();
        let slices: Vec<&[&str]> = borrowed.iter().map(Vec::as_slice).collect();
        let (columns, rows) = rows(&["Name", "Ready", "Status"], &slices);
        let mut query = pods_query();
        query.select.labels = Some("app=big".into());
        let set = RelatedSet {
            query: &query,
            ty: Some(find(&types, "", "Pod")),
            state: SetState::Ready,
            columns: &columns,
            rows: rows.iter().collect(),
        };
        let v = view(&set, &cx);
        assert_eq!((v.rollup.total, v.rollup.ready, v.hidden), (20_000, Some(19_997), 19_950));
        let listed: Vec<&str> = v.items().map(|item| &*item.target.name).collect();
        assert_eq!(listed.len(), limits::DEFAULT_RELATED_LIMIT);
        assert_eq!(listed[..5], ["pod-7", "pod-9999", "pod-19998", "pod-0", "pod-1"]);
    }

    #[test]
    fn optional_names_that_do_not_exist_are_left_out() {
        let types = testing::types();
        let cx = ctx(&types, "PersistentVolumeClaim");
        let (columns, rows) = rows(&["Name", "Ready", "Status"], &[&["writer-0", "1/1", "Running"]]);
        let mut query = pods_query();
        query.select.names =
            vec![NameRef { name: "writer-0".into(), uid: None }, NameRef { name: "reader-0".into(), uid: None }];
        let set = |query| RelatedSet {
            query,
            ty: Some(find(&types, "", "Pod")),
            state: SetState::Ready,
            columns: &columns,
            rows: rows.iter().collect(),
        };
        let strict = view(&set(&query), &cx);
        assert_eq!(strict.items().filter(|item| item.missing).count(), 1);
        assert_eq!(strict.rollup.total, 2);
        let mut optional = query.clone();
        optional.optional = true;
        let lenient = view(&set(&optional), &cx);
        assert_eq!(lenient.items().map(|item| &*item.target.name).collect::<Vec<_>>(), ["writer-0"]);
        assert_eq!((lenient.rollup.total, lenient.rollup.tone), (1, Tone::Good));
    }

    #[test]
    fn views_of_names_states_and_families() {
        let types = testing::types();
        let cx = ctx(&types, "Pod");
        let nodes = find(&types, "", "Node");
        let (columns, rows) =
            rows(&["Name", "Status", "Roles", "Version"], &[&["node-1", "Ready", "worker", "v1.35.0"]]);
        let mut query = RelatedQuery::new("node", "Node", TypeRef::new("", "Node"), QueryScope::Cluster);
        query.select.names =
            vec![NameRef { name: "node-1".into(), uid: None }, NameRef { name: "node-gone".into(), uid: None }];
        let set = |state: SetState| RelatedSet {
            query: &query,
            ty: Some(nodes),
            state,
            columns: &columns,
            rows: rows.iter().collect(),
        };

        let v = view(&set(SetState::Ready), &cx);
        let items: Vec<_> = v.items().map(|i| (&*i.target.name, &*i.status.text, i.missing)).collect();
        assert_eq!(items, [("node-gone", "Not found", true), ("node-1", "Ready", false)]);
        assert_eq!((v.rollup.total, v.rollup.ready, v.rollup.tone), (2, Some(1), Tone::Warn));
        assert!(v.open.is_none(), "by-name queries have no table");
        // While loading, an unanswered name is not reported missing.
        let v = view(&set(SetState::Loading), &cx);
        assert_eq!((v.state.name(), v.items().count()), ("loading", 1));
        assert_eq!(view(&set(SetState::Forbidden("no".into())), &cx).state, RelatedState::Forbidden("no".into()));
        assert_eq!(view(&set(SetState::Failed("boom".into())), &cx).state, RelatedState::Failed("boom".into()));

        // An owner reference expects a uid.
        let mut owner = query.clone();
        owner.select.names = vec![NameRef { name: "node-1".into(), uid: Some("another-uid".into()) }];
        let owner_set = RelatedSet { query: &owner, ..set(SetState::Ready) };
        let v = view(&owner_set, &cx);
        let item = v.items().next().expect("one item");
        assert_eq!((&*item.status.text, item.missing), ("Different object", true));

        // Not served, or never sent.
        let unserved = RelatedSet { ty: None, rows: Vec::new(), ..set(SetState::Loading) };
        assert_eq!(view(&unserved, &cx).state, RelatedState::Unavailable("This cluster does not serve Node".into()));
        let mut broken = query.clone();
        broken.problem = Some("Selects everything in default".into());
        let broken_set = RelatedSet { query: &broken, rows: Vec::new(), ..set(SetState::Loading) };
        assert_eq!(view(&broken_set, &cx).state, RelatedState::Unavailable("Selects everything in default".into()));

        // A family of different kinds: items carry their kind and are grouped by it.
        let pods = find(&types, "", "Pod");
        let (pod_columns, pod_rows) = pod_rows();
        let mut children_pods = pods_query();
        children_pods.id = "children/pods".into();
        let mut children_nodes = query.clone();
        children_nodes.id = "children/nodes".into();
        children_nodes.select.names.clear();
        let a = RelatedSet {
            query: &children_pods,
            ty: Some(pods),
            state: SetState::Ready,
            columns: &pod_columns,
            rows: pod_rows.iter().take(2).collect(),
        };
        let b = RelatedSet {
            query: &children_nodes,
            ty: Some(nodes),
            state: SetState::Forbidden("no".into()),
            columns: &columns,
            rows: Vec::new(),
        };
        let v = merged_view(&[&a, &b], &cx);
        assert_eq!((&*v.query, &*v.kind, v.state.name()), ("children", "", "ready"));
        assert!(v.columns.is_empty());
        let titles: Vec<_> = v.groups.iter().map(|g| (g.title.as_deref().unwrap_or(""), g.items.len())).collect();
        assert_eq!(titles, [("Pods", 2), ("Not allowed to list Nodes", 0)]);
        assert_eq!(v.groups[0].items[0].kind.as_deref(), Some("Pod"));
        let data = RelatedData { sets: vec![a, b] };
        assert_eq!(data.family("children").count(), 2);
        assert!(data.get("children/pods").is_some() && data.get("children").is_none());
        assert_eq!(merged_view(&[], &cx).state.name(), "unavailable");
        let _ = TypeKey::new("", "v1", "pods");
    }
}
