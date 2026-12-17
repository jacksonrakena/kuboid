//! Evaluation of a compiled definition: [`PageSpec::queries`] and [`PageSpec::build`].
//!
//! Both are pure and never fail. What an object lacks is not shown; what a query cannot be
//! planned from becomes a query with a `problem` (shown as "not available", never widened).

use std::sync::Arc;

use serde_json::Value as Json;

use std::cell::RefCell;

use super::compile::{
    CBadge, CBody, CCell, CColumn, CField, CJoin, CLink, CMetrics, CRelated, CRowTest, CSection, CSelector, CTable,
    CompiledPage, JoinOn,
};
use super::def::{BuiltinSection, JoinShow};
use super::model::{
    Badge, BudgetSource, DataTable, Field, LineKind, Link, Message, MetricsBlock, MetricsLine, Page, Progress,
    RelatedState, RelatedView, Rollup, Section, SectionBody, Stat, Tone, Value, limits, tone_rank,
};
use super::registry::PageSpec;
use super::related::{
    NOTHING_REFERENCED, NameRef, QueryScope, RelatedData, RelatedQuery, RelatedSet, RowFilter, SetState, TypeRef,
    escape_field_value, merged_view, plural_title, requirement, resolve_type, section_summary, selector_requirements,
};
use super::template::{TextMap, Tones, count, format_value, print};
use super::{PageContext, builtin, generic};
use crate::format::format_age;
use crate::metrics::{
    MAX_NAMESPACE_DEMANDS, Members, MetricsDemand, PodKey, SeriesId, node_budget as node_budget_of,
    pod_budget as pod_budget_of,
};
use crate::model::natural_cmp;
use crate::object::KubeObject;
use crate::types::{ObjectRef, ResourceType, Row, TypeKey};

/// The `problem` of a query the page has no budget left for.
const OVER_BUDGET: &str = "Too many related lookups on this page";

impl PageSpec {
    /// Pure: which related resources this object wants. Called on every object update.
    pub fn queries(&self, obj: &KubeObject, cx: &PageContext) -> Vec<RelatedQuery> {
        let redacted = builtin::redacted(obj, cx);
        let obj = redacted.as_ref().unwrap_or(obj);
        let mut queries = plan(&self.compiled, obj, cx);
        if let Some(hook) = self.queries {
            hook(obj, cx, &mut queries);
        }
        // Ids are unique: a hook that repeats one loses.
        let mut seen: Vec<Arc<str>> = Vec::with_capacity(queries.len());
        queries.retain(|query| {
            let fresh = !seen.contains(&query.id);
            seen.push(query.id.clone());
            fresh
        });
        // A page never holds more than `MAX_RELATED_QUERIES` watches.
        let mut budget = limits::MAX_RELATED_QUERIES;
        for query in queries.iter_mut().filter(|query| query.problem.is_none()) {
            let cost = query.select.names.len().max(1);
            if cost > budget {
                query.problem = Some(OVER_BUDGET.into());
            } else {
                budget -= cost;
            }
        }
        queries
    }

    /// Pure: the page. Called on object updates and related changes, at most once per frame.
    ///
    /// A Secret is evaluated as [`builtin::redacted`] makes it: no definition, hook or default
    /// section can put a value of its `data` on the page. Related rows are narrowed to what
    /// each query is about ([`RelatedData::narrowed`]) before anything reads them.
    pub fn build(&self, obj: &KubeObject, related: &RelatedData, cx: &PageContext) -> Page {
        let redacted = builtin::redacted(obj, cx);
        let obj = redacted.as_ref().unwrap_or(obj);
        let related = &related.narrowed();
        let builder = Builder {
            page: &self.compiled,
            obj,
            root: obj.value(),
            related,
            cx,
            diagnostics: Vec::new(),
            views: RefCell::new(Vec::new()),
        };
        let mut page = builder.build(self.name.clone());
        if let Some(hook) = self.extend {
            hook(obj, related, cx, &mut page);
        }
        // A slot nothing filled is not part of the page.
        page.sections.retain(|section| section.body != SectionBody::Slot);
        page.youngest = youngest(&page, cx.now);
        page
    }
}

// ---------------------------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------------------------

fn plan(page: &CompiledPage, obj: &KubeObject, cx: &PageContext) -> Vec<RelatedQuery> {
    let mut out = Vec::new();
    let mut owners_planned = false;
    let root = obj.value();
    for def in page.related.iter().filter(|def| def.cond.passes(root, root)) {
        if def.owners {
            owners_planned = true;
            owner_queries(&def.id, def.title.as_deref().unwrap_or("Owners"), obj, &mut out);
        } else {
            out.push(related_query(def, obj, cx));
        }
    }
    if page.defaults && !owners_planned {
        owner_queries("owners", "Owners", obj, &mut out);
    }
    if page.has_builtin(BuiltinSection::PrinterColumns)
        && let Some(name) = obj.name()
    {
        let target = TypeRef {
            group: cx.ty.key.group.clone(),
            kind: cx.ty.kind.clone(),
            version: Some(cx.ty.key.version.clone()),
        };
        let mut query = RelatedQuery::new("self", cx.ty.kind.clone(), target, object_scope(obj));
        query.select.names = vec![NameRef { name: name.into(), uid: obj.uid().map(Arc::from) }];
        out.push(query);
    }
    if page.has_builtin(BuiltinSection::Children) {
        generic::children_queries(obj, cx, &mut out);
    }
    out
}

fn object_scope(obj: &KubeObject) -> QueryScope {
    obj.namespace().map_or(QueryScope::Cluster, |ns| QueryScope::Namespace(ns.into()))
}

/// One by-name lookup per `metadata.ownerReferences` entry, with the uid expected.
fn owner_queries(id: &str, title: &str, obj: &KubeObject, out: &mut Vec<RelatedQuery>) {
    let owners = obj.owner_references();
    for (at, owner) in owners.iter().filter(|owner| !owner.name.is_empty()).take(limits::MAX_NAMES).enumerate() {
        let target = TypeRef::from_api_version(owner.api_version, owner.kind);
        let mut query = RelatedQuery::new(format!("{id}/{at}"), title, target, object_scope(obj));
        query.select.names = vec![NameRef {
            name: owner.name.into(),
            uid: Some(owner.uid).filter(|uid| !uid.is_empty()).map(Arc::from),
        }];
        out.push(query);
    }
}

fn related_query(def: &CRelated, obj: &KubeObject, cx: &PageContext) -> RelatedQuery {
    let root = obj.value();
    let text = |template: &super::template::Template| template.text(root, root);
    let kind = def.kind.as_ref().and_then(text);
    let target = match (&def.api_version, &kind) {
        (Some(api_version), Some(kind)) => match text(api_version) {
            Some(api_version) => TypeRef::from_api_version(&api_version, kind),
            // `apiVersion` is optional in references such as `scaleTargetRef`.
            None => kind_in_any_group(cx.types, kind),
        },
        (_, kind) => TypeRef::new(&text(&def.group).unwrap_or_default(), kind.as_deref().unwrap_or_default()),
    };
    let title: Arc<str> = match (&def.title, &kind) {
        (Some(title), _) => title.clone(),
        (None, Some(kind)) => plural_title(kind).into(),
        (None, None) => def.id.clone(),
    };
    let ty = resolve_type(cx.types, &target);
    let mut problem: Option<String> = kind.is_none().then(|| "The kind to look up is not known yet".to_owned());

    // The target type decides the scope: a cluster-scoped kind is always looked up cluster-wide.
    let scope = if def.cluster || ty.is_some_and(|ty| !ty.namespaced) {
        QueryScope::Cluster
    } else {
        let namespace = match &def.namespace {
            Some(template) => text(template),
            None => obj.namespace().map(str::to_owned),
        };
        match namespace {
            Some(namespace) => QueryScope::Namespace(namespace.into()),
            None => {
                problem.get_or_insert_with(|| "There is no namespace to look in".to_owned());
                QueryScope::Cluster
            }
        }
    };

    let mut query = RelatedQuery::new(def.id.clone(), title, target, scope);
    query.label_columns = def.labels.clone();
    query.group_by = def.group_by.clone();
    query.columns = def.columns.clone();
    query.status = def.status.clone();
    query.limit = def.limit.unwrap_or(limits::DEFAULT_RELATED_LIMIT);
    query.header = def.header;
    query.want = def.want.as_ref().and_then(|want| want.eval(root, root)).and_then(|want| count(&want));
    query.optional = def.optional;
    query.sort = def.sort;
    if let Some(matching) = &def.matching {
        // A value that is not known matches nothing: the list is narrowed to no rows, never
        // shown whole.
        query.filter = Some(match &matching.test {
            CRowTest::Equals(template) => RowFilter::Equals {
                column: matching.column.clone(),
                value: template.text(root, root).unwrap_or_default().into(),
            },
            CRowTest::Selects(path) => RowFilter::Selects {
                column: matching.column.clone(),
                labels: path
                    .eval(root, root)
                    .one()
                    .and_then(Json::as_object)
                    .map(|labels| {
                        let text = |(key, value): (&String, &Json)| {
                            value.as_str().map(|value| (Arc::from(key.as_str()), Arc::from(value)))
                        };
                        labels.iter().filter_map(text).collect()
                    })
                    .unwrap_or_default(),
            },
        });
    }

    if let Some(selector) = &def.selector {
        match selector_parts(selector, root) {
            Ok((labels, fields)) if labels.is_none() && fields.is_none() => {
                let place = match &query.scope {
                    QueryScope::Namespace(ns) => ns.to_string(),
                    QueryScope::Cluster => "the cluster".to_owned(),
                };
                problem.get_or_insert(format!("Selects everything in {place}"));
            }
            Ok((labels, fields)) => {
                query.select.labels = labels;
                query.select.fields = fields;
            }
            Err(reason) => {
                problem.get_or_insert(reason);
            }
        }
    }
    if def.owned {
        match obj.uid() {
            Some(uid) => query.select.owner_uid = Some(uid.into()),
            None => {
                problem.get_or_insert_with(|| "The object has no uid yet".to_owned());
            }
        }
    }
    if let Some(names) = &def.names {
        let mut found: Vec<Arc<str>> = Vec::new();
        let value = names.eval(root, root);
        let items: Vec<&Json> = match &value {
            Some(Json::Array(items)) => items.iter().collect(),
            Some(other) => vec![other],
            None => Vec::new(),
        };
        for name in items.into_iter().map(print).filter(|name| !name.is_empty()) {
            if !found.iter().any(|known| **known == *name) {
                found.push(name.into());
            }
        }
        if found.is_empty() {
            problem.get_or_insert_with(|| NOTHING_REFERENCED.to_owned());
        }
        query.dropped_names = found.len().saturating_sub(limits::MAX_NAMES);
        found.truncate(limits::MAX_NAMES);
        query.select.names = found.into_iter().map(|name| NameRef { name, uid: None }).collect();
    }
    query.problem = problem.map(Arc::from);
    query
}

/// A kind named without a group or version: the core or `apps` kind of that name when there
/// is one, else the first group discovery lists it in.
fn kind_in_any_group(types: &[ResourceType], kind: &str) -> TypeRef {
    let served = |group: &&str| types.iter().any(|ty| *ty.key.group == **group && ty.kind.eq_ignore_ascii_case(kind));
    let group = ["", "apps"]
        .into_iter()
        .find(served)
        .or_else(|| types.iter().find(|ty| ty.kind.eq_ignore_ascii_case(kind)).map(|ty| &*ty.key.group));
    TypeRef::new(group.unwrap_or_default(), kind)
}

/// The label and field selectors of a `selector:`; `Err` with the reason when a value is
/// missing or invalid (the query is then not sent rather than widened).
fn selector_parts(selector: &CSelector, root: &Json) -> Result<(Option<String>, Option<String>), String> {
    let mut labels: Vec<String> = Vec::new();
    if let Some(from) = &selector.from {
        match from.eval(root, root).one() {
            Some(value) if !value.is_null() => labels.extend(selector_requirements(value)?),
            _ => return Err("The object has no selector".to_owned()),
        }
    }
    for (key, template) in &selector.labels {
        let Some(value) = template.text(root, root) else {
            return Err(format!("The value of the label {key} is not known yet"));
        };
        labels.push(requirement(key, &value)?);
    }
    let mut fields: Vec<String> = Vec::new();
    for (key, template) in &selector.fields {
        let Some(value) = template.text(root, root) else {
            return Err(format!("The value of the field {key} is not known yet"));
        };
        fields.push(format!("{key}={}", escape_field_value(&value)));
    }
    let join = |parts: Vec<String>| (!parts.is_empty()).then(|| parts.join(","));
    Ok((join(labels), join(fields)))
}

// ---------------------------------------------------------------------------------------------
// Building
// ---------------------------------------------------------------------------------------------

struct Builder<'a> {
    page: &'a CompiledPage,
    obj: &'a KubeObject,
    root: &'a Json,
    related: &'a RelatedData<'a>,
    cx: &'a PageContext<'a>,
    diagnostics: Vec<Arc<str>>,
    /// Related views already built, by query id: a section and the header stat of the same
    /// query judge its rows once.
    views: RefCell<Vec<(Arc<str>, RelatedView)>>,
}

/// The newest timestamp shown as an age (not one in the future, which does not tick fast).
fn youngest(page: &Page, now: i64) -> Option<i64> {
    fn value(v: &Value, out: &mut Vec<i64>) {
        match v {
            Value::Time(unix) | Value::TimeTone { at: unix, .. } => out.push(*unix),
            Value::List(items) => items.iter().for_each(|item| value(item, out)),
            _ => {}
        }
    }
    let mut times = Vec::new();
    for section in &page.sections {
        match &section.body {
            SectionBody::Fields(fields) => fields.iter().for_each(|field| value(&field.value, &mut times)),
            SectionBody::Conditions(conditions) => times.extend(conditions.iter().filter_map(|c| c.transitioned)),
            SectionBody::Table(table) => table.rows.iter().flatten().for_each(|cell| value(cell, &mut times)),
            SectionBody::Related(view) => times.extend(view.items().filter_map(|item| item.created)),
            _ => {}
        }
    }
    times.into_iter().filter(|unix| *unix <= now).max()
}

impl<'a> Builder<'a> {
    fn build(mut self, source: Arc<str>) -> Page {
        let page = self.page;
        let mut sections = Vec::with_capacity(page.sections.len() + 2);
        if page.defaults && !page.has_builtin(BuiltinSection::Metadata) {
            sections.extend(self.metadata());
        }
        for section in &page.sections {
            sections.extend(self.section(section));
        }
        let declared = page.sections.iter().any(|section| matches!(section.body, CBody::Conditions(_)));
        if page.defaults && !declared {
            let conditions = builtin::conditions(
                self.root.pointer("/status/conditions").and_then(Json::as_array).map_or(&[], Vec::as_slice),
            );
            if !conditions.is_empty() {
                sections.push(Section::new("conditions", "Conditions", SectionBody::Conditions(conditions)));
            }
        }

        let badges = if page.badges.is_empty() && page.defaults {
            builtin::default_badges(self.root)
        } else {
            page.badges.iter().filter_map(|badge| self.badge(badge, self.root)).collect()
        };
        let mut stats: Vec<Stat> = page.stats.iter().filter_map(|stat| self.stat(stat)).collect();
        stats.extend(page.related.iter().filter(|def| def.header).filter_map(|def| self.rollup_stat(def)));
        // A lookup the page had no budget for is silent where its section hides when empty.
        let refused: Vec<&str> = self
            .related
            .sets
            .iter()
            .filter(|set| set.query.problem.as_deref() == Some(OVER_BUDGET))
            .map(|set| &*set.query.id)
            .collect();
        if !refused.is_empty() {
            self.diagnostics.push(
                format!(
                    "more than {} related lookups: not looked up: {}",
                    limits::MAX_RELATED_QUERIES,
                    refused.join(", ")
                )
                .into(),
            );
        }

        Page {
            source,
            header: super::model::Header { badges, stats },
            sections,
            youngest: None,
            diagnostics: self.diagnostics,
        }
    }

    fn metadata(&self) -> Option<Section> {
        let section = builtin::metadata(self.obj, self.related, self.cx);
        (!section.body.is_empty()).then_some(section)
    }

    // -- header ------------------------------------------------------------------------------

    fn badge(&self, badge: &CBadge, scope: &Json) -> Option<Badge> {
        if !badge.cond.passes(scope, self.root) {
            return None;
        }
        let text = badge.text.text(scope, self.root)?;
        // The value the tones and the text map are keyed on.
        let on = || match &badge.on {
            Some(on) => on.eval(scope, self.root).unwrap_or(Json::Null),
            None => badge.text.eval(scope, self.root).unwrap_or(Json::Null),
        };
        let tone = match (&badge.tones, badge.tone) {
            (Some(tones), _) => tones.tone(&on()),
            (None, Some(tone)) => tone,
            (None, None) => super::template::default_tone(&text),
        };
        let text = badge.map.as_ref().and_then(|map| map.text(&on())).map_or(text, |mapped| mapped.to_string());
        Some(Badge {
            text: text.into(),
            tone,
            tooltip: badge.tooltip.as_ref().and_then(|t| t.text(scope, self.root)).map(Arc::from),
        })
    }

    /// A header stat: like a field, flattened to text. `keep` shows "-" for a missing value;
    /// a `link` makes the stat open the (first) object it names.
    fn stat(&self, stat: &CField) -> Option<Stat> {
        if !stat.cond.passes(self.root, self.root) {
            return None;
        }
        let value = self.field_value(stat, self.root).unwrap_or(Value::Missing);
        let (text, tone) = match &value {
            Value::Missing if stat.keep => ("-".to_owned(), Tone::Neutral),
            Value::Missing => return None,
            Value::Time(unix) => (format_age(self.cx.now, *unix).as_str().to_owned(), Tone::Neutral),
            Value::TimeTone { at, tone } => (plain_time(*at, self.cx.now), *tone),
            Value::Badge(badge) => (badge.text.to_string(), badge.tone),
            Value::Ratio { have, want, tone } => (format!("{have}/{want}"), *tone),
            Value::Link(link) => (link.text.to_string(), link.tone.unwrap_or(Tone::Neutral)),
            other => (plain(other), Tone::Neutral),
        };
        let link = value.first_link().and_then(|link| link.target.clone());
        Some(Stat { link, ..Stat::new(stat.label.clone(), text, tone) })
    }

    /// "Pods 5/6 ready" for a related query that answered and has something to say. The
    /// numbers are those of the query's section: named references that do not exist count.
    fn rollup_stat(&self, def: &CRelated) -> Option<Stat> {
        let ready = {
            let mut sets = self.related.family(&def.id).peekable();
            sets.peek().is_some() && sets.all(|set| set.is_ready())
        };
        if !ready {
            return None;
        }
        let (view, title) = self.related_view(&def.id)?;
        let rollup = &view.rollup;
        if rollup.total == 0 && rollup.want.is_none_or(|want| want <= 0) {
            return None;
        }
        let section = self.page.sections.iter().find(|s| matches!(&s.body, CBody::Related(id) if *id == def.id));
        Some(Stat {
            section: section.map(|section| section.id.clone()),
            ..Stat::new(title, rollup.text(), rollup.tone)
        })
    }

    // -- sections ----------------------------------------------------------------------------

    fn section(&mut self, section: &CSection) -> Option<Section> {
        if !section.cond.passes(self.root, self.root) {
            return None;
        }
        let mut title = section.title.clone();
        let mut summary = None;
        let body = match &section.body {
            CBody::Fields(fields) => {
                let fields: Vec<Field> = fields.iter().filter_map(|field| self.field(field, self.root)).collect();
                (!fields.is_empty()).then_some(SectionBody::Fields(fields))?
            }
            CBody::Badges(badges) => {
                let badges: Vec<Badge> = badges.iter().filter_map(|badge| self.badge(badge, self.root)).collect();
                (!badges.is_empty()).then_some(SectionBody::Badges(badges))?
            }
            CBody::Conditions(path) => {
                let found = path.eval(self.root, self.root);
                let conditions = builtin::conditions(found.one().and_then(Json::as_array).map_or(&[], Vec::as_slice));
                (!conditions.is_empty()).then_some(SectionBody::Conditions(conditions))?
            }
            CBody::Table(table) => SectionBody::Table(self.table(&section.id, table)?),
            CBody::Progress(bars) => {
                let mut out = Vec::new();
                for bar in bars.iter().filter(|bar| bar.cond.passes(self.root, self.root)) {
                    let number = |template: &super::template::Template| {
                        template.eval(self.root, self.root).and_then(|v| count(&v))
                    };
                    match (number(&bar.have), number(&bar.want)) {
                        (Some(have), Some(want)) => out.push(Progress::new(bar.label.clone(), have, want)),
                        (None, None) => {}
                        _ => self
                            .diagnostics
                            .push(format!("{}: the bar {:?} has no number to show", section.id, bar.label).into()),
                    }
                }
                (!out.is_empty()).then_some(SectionBody::Progress(out))?
            }
            CBody::Related(id) => {
                let (view, query_title) = self.related_view(id)?;
                // A narrowed list and a lookup of names that may not exist are guesses at a
                // relation: they are not announced before they have an answer.
                let guessing = view.state == RelatedState::Loading
                    && self.related.family(id).all(|set| set.query.filter.is_some() || set.query.optional);
                if section.hide_empty && (is_empty_view(&view) || guessing) {
                    return None;
                }
                title = title.or(Some(query_title));
                summary = section_summary(&view);
                SectionBody::Related(view)
            }
            CBody::Message(message) => SectionBody::Message(Message {
                tone: match &message.tones {
                    Some((tones, on)) => tones.tone(&on.eval(self.root, self.root).unwrap_or(Json::Null)),
                    None => message.tone,
                },
                title: message.title.text(self.root, self.root)?.into(),
                detail: message.detail.as_ref().and_then(|detail| detail.text(self.root, self.root)).map(Arc::from),
            }),
            CBody::Builtin(BuiltinSection::Metadata) => self.metadata()?.body,
            CBody::Builtin(BuiltinSection::Owners) => {
                let (view, _) = self.related_view(&self.page.owners_id)?;
                summary = section_summary(&view);
                SectionBody::Related(view)
            }
            CBody::Builtin(BuiltinSection::PrinterColumns) => {
                let fields = builtin::printer_columns(self.related.get("self")?);
                (!fields.is_empty()).then_some(SectionBody::Fields(fields))?
            }
            CBody::Builtin(BuiltinSection::SpecScalars) => {
                let fields = builtin::scalars(self.root.get("spec"));
                (!fields.is_empty()).then_some(SectionBody::Fields(fields))?
            }
            CBody::Builtin(BuiltinSection::StatusScalars) => {
                let fields = builtin::scalars(self.root.get("status"));
                (!fields.is_empty()).then_some(SectionBody::Fields(fields))?
            }
            CBody::Builtin(BuiltinSection::Children) => {
                let (view, _) = self.related_view("children")?;
                // Children are a guess: nothing found (or nothing answered yet) shows nothing.
                if is_empty_view(&view) || view.rollup.total == 0 {
                    return None;
                }
                SectionBody::Related(view)
            }
            CBody::Metrics(metrics) => SectionBody::Metrics(self.metrics(metrics, section.hide_empty)?),
            CBody::Slot => SectionBody::Slot,
        };
        Some(Section {
            id: section.id.clone(),
            title: title.unwrap_or_else(|| section.id.clone()),
            summary,
            collapsed: section.collapsed,
            body,
        })
    }

    /// The view of the related query `id` (merged over `id/0`, `id/1`, ... when it expands)
    /// and the title its section gets by default. `None` when nothing was planned for it.
    fn related_view(&self, id: &str) -> Option<(RelatedView, Arc<str>)> {
        let sets: Vec<&RelatedSet> = self.related.family(id).collect();
        let title = sets.first()?.query.title.clone();
        if let Some((_, view)) = self.views.borrow().iter().find(|(known, _)| **known == *id) {
            return Some((view.clone(), title));
        }
        let view = merged_view(&sets, self.cx);
        self.views.borrow_mut().push((id.into(), view.clone()));
        Some((view, title))
    }

    // -- metrics -----------------------------------------------------------------------------

    /// `<object path>#<suffix>`: the stable name of a line's history.
    fn series(&self, suffix: &str) -> SeriesId {
        let object = ObjectRef {
            ty: self.cx.ty.key.clone(),
            namespace: self.obj.namespace().map(Arc::from).filter(|_| self.cx.ty.namespaced),
            name: self.obj.name().unwrap_or_default().into(),
        };
        SeriesId::new(format!("{}#{suffix}", object.url_path()))
    }

    /// What a metrics section shows: identities only, no numbers. `None` hides the section.
    fn metrics(&self, metrics: &CMetrics, hide_empty: bool) -> Option<MetricsBlock> {
        match metrics {
            CMetrics::Own => self.own_metrics(),
            CMetrics::Of { related, group_by, limit } => {
                self.related_metrics(related, group_by.as_deref(), *limit, hide_empty)
            }
        }
    }

    /// A node, or a pod with one line per container that keeps running.
    fn own_metrics(&self) -> Option<MetricsBlock> {
        let name: Arc<str> = self.obj.name()?.into();
        if self.cx.ty.key.group.is_empty() && self.cx.ty.kind.eq_ignore_ascii_case("Node") {
            return Some(MetricsBlock {
                demands: vec![MetricsDemand::Node(name.clone())],
                total: MetricsLine {
                    series: self.series("total"),
                    label: name.clone(),
                    kind: LineKind::Node,
                    link: None,
                    members: Members::Node(name),
                    budget: node_budget_of(self.root).map_or(BudgetSource::None, BudgetSource::Node),
                    sparkline: true,
                },
                lines: Vec::new(),
                hidden: 0,
                problem: None,
            });
        }
        let key = PodKey::new(self.obj.namespace()?, name.clone());
        let budget = pod_budget_of(self.root.get("spec").unwrap_or(&Json::Null));
        let sidecars: Vec<&str> = self
            .root
            .pointer("/spec/initContainers")
            .and_then(Json::as_array)
            .into_iter()
            .flatten()
            .filter(|container| container.get("restartPolicy").and_then(Json::as_str) == Some("Always"))
            .filter_map(|container| container.get("name")?.as_str())
            .collect();
        // Sidecars come first in the budget, in spec order; the rest are the containers.
        let lines = budget
            .containers
            .iter()
            .enumerate()
            .map(|(at, (container, own))| {
                let sidecar = at < sidecars.len();
                MetricsLine {
                    series: self.series(&format!("c/{container}")),
                    label: container.clone(),
                    kind: LineKind::Container { init: sidecar, sidecar },
                    link: None,
                    members: Members::Container(key.clone(), container.clone()),
                    budget: BudgetSource::Known(*own),
                    sparkline: true,
                }
            })
            .collect();
        Some(MetricsBlock {
            demands: vec![MetricsDemand::Pod(key.clone())],
            total: MetricsLine {
                series: self.series("total"),
                label: name,
                kind: LineKind::Total,
                link: None,
                members: Members::Pod(key),
                budget: BudgetSource::Known(budget.total),
                sparkline: true,
            },
            lines,
            hidden: 0,
            problem: None,
        })
    }

    /// The pods of the related query `id`: their sum, and one line per group or per pod.
    fn related_metrics(
        &self,
        id: &str,
        group_by: Option<&str>,
        limit: usize,
        hide_empty: bool,
    ) -> Option<MetricsBlock> {
        let sets: Vec<&RelatedSet> = self.related.family(id).collect();
        // Not planned (its `when` does not hold): no section.
        let query = sets.first()?.query;
        let is_pods = query.target.group.is_empty() && query.target.kind.eq_ignore_ascii_case("Pod");
        let refused = sets.iter().find_map(|set| match &set.state {
            SetState::Forbidden(message) | SetState::Failed(message) => Some(message.clone()),
            _ => None,
        });
        let problem: Option<Arc<str>> = if !is_pods {
            Some("The related list is not pods".into())
        } else if let Some(problem) = &query.problem {
            Some(problem.clone())
        } else {
            refused.map(|message| format!("The pods could not be listed: {message}").into())
        };

        let mut pods: Vec<(PodKey, &RelatedSet, &Row)> = Vec::new();
        if is_pods {
            for set in &sets {
                for row in &set.rows {
                    if let Some(namespace) = &row.namespace {
                        pods.push((PodKey { namespace: namespace.clone(), name: row.name.clone() }, set, row));
                    }
                }
            }
        }
        pods.sort_by(|a, b| a.0.namespace.cmp(&b.0.namespace).then_with(|| natural_cmp(&a.0.name, &b.0.name)));
        pods.dedup_by(|a, b| a.0 == b.0);
        if hide_empty && pods.is_empty() {
            return None;
        }

        let select = &query.select;
        let narrowed =
            select.owner_uid.is_some() || select.fields.is_some() || !select.names.is_empty() || query.filter.is_some();
        let demands = match (&select.labels, &query.scope) {
            // Nothing to show, nothing to ask for: the page is rebuilt when pods appear.
            _ if problem.is_some() || pods.is_empty() => Vec::new(),
            // The server narrows by label exactly as the related list does.
            (Some(selector), scope) if !narrowed => vec![MetricsDemand::SelectedPods {
                namespace: match scope {
                    QueryScope::Namespace(namespace) => Some(namespace.clone()),
                    QueryScope::Cluster => None,
                },
                label_selector: selector.as_str().into(),
            }],
            (_, QueryScope::Namespace(namespace)) => vec![MetricsDemand::NamespacePods(namespace.clone())],
            (_, QueryScope::Cluster) => {
                let mut namespaces: Vec<Arc<str>> = pods.iter().map(|(key, ..)| key.namespace.clone()).collect();
                namespaces.dedup();
                if namespaces.len() <= MAX_NAMESPACE_DEMANDS {
                    namespaces.into_iter().map(MetricsDemand::NamespacePods).collect()
                } else {
                    vec![MetricsDemand::AllPods]
                }
            }
        };

        let all: Arc<[PodKey]> = pods.iter().map(|(key, ..)| key.clone()).collect();
        let total = MetricsLine {
            series: self.series(&format!("{id}/total")),
            label: query.title.clone(),
            kind: LineKind::Total,
            link: None,
            members: Members::Pods(all),
            budget: BudgetSource::PodSpecs,
            sparkline: true,
        };
        let (lines, hidden) = match group_by {
            Some(label) => {
                let mut groups: Vec<(&str, Vec<PodKey>)> = Vec::new();
                for (key, set, row) in &pods {
                    let value = set.label(row, label).unwrap_or_default();
                    match groups.iter_mut().find(|(known, _)| *known == value) {
                        Some((_, members)) => members.push(key.clone()),
                        None => groups.push((value, vec![key.clone()])),
                    }
                }
                // Pods without the label come last.
                groups.sort_by(|a, b| a.0.is_empty().cmp(&b.0.is_empty()).then_with(|| natural_cmp(a.0, b.0)));
                let lines = groups.into_iter().map(|(value, members)| MetricsLine {
                    series: self.series(&format!("{id}/g/{value}")),
                    label: if value.is_empty() { "(none)".into() } else { value.into() },
                    kind: LineKind::Group,
                    link: None,
                    members: Members::Pods(members.into()),
                    budget: BudgetSource::PodSpecs,
                    sparkline: false,
                });
                (lines.collect(), 0)
            }
            None => {
                let pod_type = TypeKey::new("", "v1", "pods");
                let lines = pods.iter().take(limit).map(|(key, set, row)| {
                    let target = set.target(row).unwrap_or_else(|| ObjectRef {
                        ty: pod_type.clone(),
                        namespace: Some(key.namespace.clone()),
                        name: key.name.clone(),
                    });
                    MetricsLine {
                        // The pod's own total: its page and this line share one history.
                        series: SeriesId::new(format!("{}#total", target.url_path())),
                        label: key.name.clone(),
                        kind: LineKind::Pod,
                        link: Some(target),
                        members: Members::Pod(key.clone()),
                        budget: BudgetSource::PodSpecs,
                        sparkline: false,
                    }
                });
                (lines.collect(), pods.len().saturating_sub(limit))
            }
        };
        Some(MetricsBlock { demands, total, lines, hidden, problem })
    }

    // -- values ------------------------------------------------------------------------------

    fn field(&self, field: &CField, scope: &Json) -> Option<Field> {
        if !field.cond.passes(scope, self.root) {
            return None;
        }
        let value = match self.field_value(field, scope) {
            Some(Value::Missing) | None if field.keep => Value::Missing,
            Some(Value::Missing) | None => return None,
            Some(value) => value,
        };
        Some(Field { label: field.label.clone(), value })
    }

    fn field_value(&self, field: &CField, scope: &Json) -> Option<Value> {
        if !field.cond.passes(scope, self.root) {
            return None;
        }
        let value = field.value.eval(scope, self.root)?;
        let shape = Shape { format: field.format, tones: field.tones.as_ref(), map: field.map.as_ref() };
        Some(self.value(&value, shape, field.link.as_ref(), scope))
    }

    fn value(&self, value: &Json, shape: Shape, link: Option<&CLink>, scope: &Json) -> Value {
        match link {
            Some(link) => self.links(link, value, scope),
            None => format_value(value, shape.format, shape.tones, shape.map, self.cx.now),
        }
    }

    /// The value as a link (or a list of links) to the object of that name.
    fn links(&self, link: &CLink, value: &Json, scope: &Json) -> Value {
        let kind = link.kind.text(scope, self.root).unwrap_or_default();
        let target = match &link.api_version {
            Some(api_version) => match api_version.text(scope, self.root) {
                Some(api_version) => TypeRef::from_api_version(&api_version, &kind),
                None => kind_in_any_group(self.cx.types, &kind),
            },
            None => TypeRef::new(&link.group.text(scope, self.root).unwrap_or_default(), &kind),
        };
        // A namespace the object does not name is the object's own.
        let namespace = link
            .namespace
            .as_ref()
            .and_then(|template| template.text(scope, self.root))
            .or_else(|| self.obj.namespace().map(str::to_owned));
        let prefix: Option<Arc<str>> =
            link.prefix.as_ref().and_then(|template| template.text(scope, self.root)).map(Arc::from);
        let one = |name: &Json| -> Option<Value> {
            let name = print(name);
            if name.is_empty() {
                return None;
            }
            let mut link = builtin::link_to(self.cx.types, &target, namespace.as_deref(), &name);
            link.prefix = prefix.clone();
            link.tone = link.target.as_ref().and_then(|target| builtin::live_tone(self.related, target));
            Some(Value::Link(link))
        };
        match value {
            Json::Array(items) => {
                let mut links: Vec<Value> = items.iter().take(limits::MAX_LIST_ITEMS).filter_map(one).collect();
                if items.len() > limits::MAX_LIST_ITEMS {
                    links.push(Value::text(format!("+{}", items.len() - limits::MAX_LIST_ITEMS)));
                }
                if links.is_empty() { Value::Missing } else { Value::List(links) }
            }
            other => one(other).unwrap_or(Value::Missing),
        }
    }

    // -- tables ------------------------------------------------------------------------------

    fn table(&mut self, section: &str, table: &CTable) -> Option<DataTable> {
        let found = table.rows.eval(self.root, self.root);
        let elements: Vec<&Json> = match found {
            super::path::Found::Nothing => Vec::new(),
            super::path::Found::One(Json::Array(items)) => items.iter().collect(),
            super::path::Found::One(Json::Null) => Vec::new(),
            super::path::Found::One(other) => {
                self.diagnostics.push(format!("{section}: `rows` is not a list ({})", kind_of(other)).into());
                Vec::new()
            }
            super::path::Found::Many(values) => values,
        };
        if elements.is_empty() && table.empty.is_none() {
            return None;
        }
        let rows: Vec<Vec<Value>> = elements
            .iter()
            .take(limits::MAX_TABLE_ROWS + 1)
            .map(|element| table.columns.iter().map(|column| self.cell(column, element)).collect())
            .collect();
        let extra = elements.len().saturating_sub(rows.len());
        let titles: Vec<&str> = table.columns.iter().map(|column| &*column.title).collect();
        let flex = table.columns.iter().position(|column| column.flex);
        let mut out = DataTable::sized(&titles, flex, rows, table.empty.as_deref().unwrap_or_default());
        out.truncated += extra;
        Some(out)
    }

    fn cell(&self, column: &CColumn, scope: &Json) -> Value {
        match &column.cell {
            CCell::Value(template) => match template.eval(scope, self.root) {
                Some(value) => {
                    let shape = Shape { format: column.format, tones: column.tones.as_ref(), map: column.map.as_ref() };
                    self.value(&value, shape, column.link.as_ref(), scope)
                }
                None => Value::Missing,
            },
            CCell::Join(join) => self.join(join, scope),
        }
    }

    /// A cell computed from the related rows that belong to this table row.
    fn join(&self, join: &CJoin, scope: &Json) -> Value {
        let Some(set) = self.related.get(&join.related) else { return Value::Missing };
        let Some(equals) = join.equals.text(scope, self.root) else { return Value::Missing };
        // Before the list answered (or when it cannot), there is nothing honest to show.
        if !set.is_ready() && set.rows.is_empty() {
            return Value::Missing;
        }
        let matches: Vec<&Row> = set
            .rows
            .iter()
            .copied()
            .filter(|row| match &join.on {
                JoinOn::Label(key) => set.label(row, key) == Some(equals.as_str()),
                JoinOn::Name => *row.name == *equals,
            })
            .collect();
        let healths: Vec<_> = matches.iter().map(|row| set.health(row)).collect();
        match join.show {
            JoinShow::Ready => {
                let want =
                    join.want.as_ref().and_then(|want| want.eval(scope, self.root)).and_then(|want| count(&want));
                let rollup = Rollup::of(healths.iter().map(|h| (h.tone, h.ready)), want);
                if rollup.total == 0 && want.is_none() {
                    return Value::Missing;
                }
                Value::Ratio {
                    have: rollup.ready.unwrap_or(rollup.total) as i64,
                    want: rollup.denominator() as i64,
                    tone: rollup.tone,
                }
            }
            JoinShow::Count => Value::text(matches.len().to_string()),
            JoinShow::Status => match healths.iter().min_by_key(|health| tone_rank(health.tone)) {
                Some(worst) if !worst.text.is_empty() => Value::badge(worst.text.clone(), worst.tone),
                _ => Value::Missing,
            },
            JoinShow::Links => {
                let mut links: Vec<Value> = matches
                    .iter()
                    .zip(&healths)
                    .take(limits::MAX_LIST_ITEMS)
                    .map(|(row, health)| {
                        Value::Link(Link {
                            text: row.name.clone(),
                            target: set.target(row),
                            prefix: None,
                            tone: Some(health.tone),
                        })
                    })
                    .collect();
                if matches.len() > limits::MAX_LIST_ITEMS {
                    links.push(Value::text(format!("+{}", matches.len() - limits::MAX_LIST_ITEMS)));
                }
                if links.is_empty() { Value::Missing } else { Value::List(links) }
            }
        }
    }
}

/// How a value is shown: `as`, `tones` and `map` of a field or a column.
#[derive(Clone, Copy)]
struct Shape<'a> {
    format: Option<super::def::Format>,
    tones: Option<&'a Tones>,
    map: Option<&'a TextMap>,
}

/// A time as header text: its age, or "in 3d" when it is still to come.
fn plain_time(at: i64, now: i64) -> String {
    if at > now {
        format!("in {}", crate::format::format_duration(at - now).as_str())
    } else {
        format_age(now, at).as_str().to_owned()
    }
}

fn kind_of(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "a boolean",
        Json::Number(_) => "a number",
        Json::String(_) => "a string",
        Json::Array(_) => "a list",
        Json::Object(_) => "an object",
    }
}

/// A value as plain text (header stats).
fn plain(value: &Value) -> String {
    match value {
        Value::Missing => String::new(),
        Value::Text(text) | Value::Mono(text) => text.to_string(),
        Value::Badge(badge) => badge.text.to_string(),
        Value::Time(unix) | Value::TimeTone { at: unix, .. } => unix.to_string(),
        Value::Link(link) => link.text.to_string(),
        Value::Ratio { have, want, .. } => format!("{have}/{want}"),
        Value::List(items) => items.iter().map(plain).collect::<Vec<_>>().join(", "),
        Value::Pairs(pairs) => pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", "),
    }
}

/// `hide_empty`: the query answered with nothing, or was never made.
fn is_empty_view(view: &RelatedView) -> bool {
    match &view.state {
        RelatedState::Ready => view.rollup.total == 0,
        RelatedState::Unavailable(_) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::pages::registry::PageRegistry;
    use crate::pages::related::SetState;
    use crate::pages::testing::{self, Case, NOW};
    use crate::types::{Scope, TableQuery};

    const WIDGET_PAGE: &str = r#"
match: {group: example.com, kind: Widget}
header:
  badges:
    - {text: "{.status.state}", tones: {Ready: good, "*": info}, tooltip: "{.status.reason}"}
    - {text: Paused, tone: warn, when: .spec.paused}
    - {text: "{.status.health}"}
  stats:
    - {label: Size, value: "{.spec.size}"}
    - {label: Missing, value: "{.spec.nope}"}
    - {label: Retries, value: "{.status.retries}", tones: {">0": warn}}
related:
  pods:
    kind: Pod
    selector: {labels: {widget: "{.metadata.name}"}}
    labels: [part]
    group_by: part
    want: "{.spec.parts[*].replicas}"
  config:
    title: Configuration
    kind: ConfigMap
    owned: true
  secret:
    kind: Secret
    names: "{.spec.secretName}"
  nodes:
    kind: Node
    names: "{.spec.nodes}"
  claims:
    kind: PersistentVolumeClaim
    selector: {from: .spec.claimSelector}
    header: false
sections:
  - title: Problem
    when: .status.error
    message: {tone: bad, title: "Failed: {.status.reason|unknown}", detail: "{.status.detail}"}
  - title: Spec
    fields:
      - {label: Size, value: "{.spec.size}"}
      - {label: Image, value: "{.spec.image}", as: mono}
      - {label: Nope, value: "{.spec.nope}"}
      - {label: Kept, value: "{.spec.nope}", keep: true}
      - {label: Secret, value: "{.spec.secretName}", link: {kind: Secret}}
      - {label: Nodes, value: "{.spec.nodes}", link: {kind: Node}}
      - {label: Gadget, value: "{.spec.gadget}", link: {kind: Gadget, group: example.com}}
      - {label: Created, value: "{.metadata.creationTimestamp}", as: age}
      - {label: Hidden, value: "{.spec.size}", unless: .spec.size}
  - title: Flags
    badges:
      - {text: Paused, tone: warn, when: .spec.paused}
  - title: Parts
    table:
      rows: .spec.parts
      columns:
        - {title: Name, value: "{.name}", as: mono}
        - {title: Of, value: "{$.metadata.name}"}
        - title: Pods
          join: {related: pods, label: part, equals: "{.name}", want: "{.replicas}"}
        - title: Count
          join: {related: pods, label: part, equals: "{.name}", show: count}
        - title: Worst
          join: {related: pods, label: part, equals: "{.name}", show: status}
        - title: Links
          join: {related: pods, label: part, equals: "{.name}", show: links}
        - {title: Note, value: "{.note}", flex: true}
  - title: Empty
    table: {rows: .spec.nothing, columns: [{title: A, value: "{.a}"}]}
  - title: Kept empty
    table: {rows: .spec.nothing, empty: Nothing here, columns: [{title: A, value: "{.a}"}]}
  - title: Progress
    progress:
      - {label: Ready, have: "{.status.ready|0}", want: "{.spec.size}"}
      - {label: Skipped, have: "{.status.nope}", want: "{.status.nope}"}
  - {related: pods}
  - {related: config, hide_empty: true}
  - {related: secret, title: Credentials}
  - {related: nodes, collapsed: true}
  - {related: claims, hide_empty: true}
"#;

    fn widget() -> Json {
        json!({
            "apiVersion": "example.com/v1", "kind": "Widget",
            "metadata": {"name": "w1", "namespace": "team-search", "uid": "uid-w1",
                         "creationTimestamp": "2025-06-15T14:06:40Z"},
            "spec": {
                "size": 3, "image": "widget:1", "paused": true, "secretName": "w1-credentials",
                "nodes": ["node-a", "node-b"], "gadget": "g1",
                "parts": [{"name": "front", "replicas": 2, "note": "serves"}, {"name": "back", "replicas": 1}]
            },
            "status": {"state": "Ready", "health": "yellow", "ready": 2, "retries": 2}
        })
    }

    fn case(value: Json) -> Case {
        let registry = PageRegistry::with_user_sources(vec![("widget.yaml".to_owned(), WIDGET_PAGE.to_owned())]);
        assert!(registry.errors().is_empty(), "{:#?}", registry.errors());
        Case::of(value).registry(registry)
    }

    const POD_HEADERS: &[&str] = &["Name", "Ready", "Status", "Restarts", "Node", "label:part"];

    #[test]
    fn queries_are_planned_from_the_object() {
        let case = case(widget());
        let queries = case.queries();
        let ids: Vec<&str> = queries.iter().map(|q| &*q.id).collect();
        assert_eq!(ids, ["pods", "config", "secret", "nodes", "claims"], "in section order; no owners, no self");
        let types = testing::types();
        let watch = |id: &str| {
            let query = case.query(id);
            let ty = resolve_type(&types, &query.target).unwrap_or_else(|| panic!("{id}"));
            query.watches(ty)
        };
        let ns = || Scope::Namespace("team-search".into());

        let pods = case.query("pods");
        assert_eq!(
            (&*pods.title, pods.want, pods.header, pods.group_by.as_deref()),
            ("Pods", Some(3), true, Some("part"))
        );
        assert_eq!(
            watch("pods"),
            [(
                ns(),
                TableQuery {
                    label_selector: Some("widget=w1".into()),
                    label_columns: vec!["part".into()],
                    ..TableQuery::default()
                }
            )]
        );
        assert_eq!(watch("config"), [(ns(), TableQuery { owner_column: true, ..TableQuery::default() })]);
        assert_eq!(&*case.query("config").title, "Configuration");
        let by_name =
            |name: &str| TableQuery { field_selector: Some(format!("metadata.name={name}")), ..TableQuery::default() };
        assert_eq!(watch("secret"), [(ns(), by_name("w1-credentials"))]);
        assert!(!case.query("secret").header, "by-name lookups do not roll up into the header");
        // A cluster-scoped kind is looked up cluster-wide whatever the object's namespace.
        assert_eq!(watch("nodes"), [(Scope::All, by_name("node-a")), (Scope::All, by_name("node-b"))]);
        // A selector the object does not have is not sent.
        let claims = case.query("claims");
        assert_eq!(claims.problem.as_deref(), Some("The object has no selector"));
        assert!(watch("claims").is_empty());
    }

    #[test]
    fn selectors_are_never_widened() {
        let with = |patch: Json| {
            let mut value = widget();
            for (key, v) in patch.as_object().expect("object") {
                value["spec"][key] = v.clone();
            }
            value
        };
        let problem = |value: Json, id: &str| case(value).query(id).problem.map(|p| p.to_string());
        assert_eq!(
            problem(with(json!({"claimSelector": {}})), "claims").as_deref(),
            Some("Selects everything in team-search")
        );
        assert_eq!(
            problem(with(json!({"claimSelector": {"app": "not valid!"}})), "claims").as_deref(),
            Some("\"not valid!\" is not a valid value for the label app")
        );
        let ok = case(with(
            json!({"claimSelector": {"matchLabels": {"app": "w"}, "matchExpressions": [{"key": "tier", "operator": "Exists"}]}}),
        ));
        let claims = ok.query("claims");
        assert_eq!((claims.problem, claims.select.labels.as_deref()), (None, Some("app=w,tier")));

        // A missing name: the label value is not known, so nothing is sent.
        let mut nameless = widget();
        nameless["metadata"].as_object_mut().expect("metadata").remove("name");
        assert_eq!(
            problem(nameless.clone(), "pods").as_deref(),
            Some("The value of the label widget is not known yet")
        );
        nameless["metadata"].as_object_mut().expect("metadata").remove("uid");
        assert_eq!(problem(nameless, "config").as_deref(), Some("The object has no uid yet"));
        assert_eq!(problem(with(json!({"secretName": null})), "secret").as_deref(), Some("Nothing is referenced"));

        // A cluster-scoped object has no namespace to look in.
        let mut cluster_scoped = widget();
        cluster_scoped["metadata"].as_object_mut().expect("metadata").remove("namespace");
        assert_eq!(problem(cluster_scoped.clone(), "pods").as_deref(), Some("There is no namespace to look in"));
        assert_eq!(problem(cluster_scoped, "nodes"), None, "nodes are cluster-scoped");
    }

    #[test]
    fn names_are_capped_and_owners_expand() {
        let mut value = widget();
        value["spec"]["nodes"] =
            json!((0..11).map(|n| format!("node-{n}")).chain(["node-0".to_owned()]).collect::<Vec<_>>());
        value["metadata"]["ownerReferences"] = json!([
            {"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "parent", "uid": "uid-parent", "controller": true},
            {"apiVersion": "example.com/v1", "kind": "Gadget", "name": "g", "uid": "uid-g"}
        ]);
        let case = case(value);
        let nodes = case.query("nodes");
        assert_eq!(
            (nodes.select.names.len(), nodes.dropped_names),
            (limits::MAX_NAMES, 3),
            "duplicates are dropped first"
        );

        let owner = case.query("owners/0");
        assert_eq!(
            (&*owner.target.group, &*owner.target.kind, owner.target.version.as_deref()),
            ("apps", "StatefulSet", Some("v1"))
        );
        assert_eq!(owner.select.names, [NameRef { name: "parent".into(), uid: Some("uid-parent".into()) }]);
        assert_eq!(owner.scope, QueryScope::Namespace("team-search".into()));
        assert_eq!(&*case.query("owners/1").target.kind, "Gadget");

        // The owner's status shows in the Metadata section once it answered.
        let page = case.rows("owners/0", &["Name", "Ready"], &[&["parent", "2/3"]]).page();
        let metadata = testing::dump(&page);
        assert!(metadata.contains("Owners: ->StatefulSet/parent (warn), ->Gadget/g (unresolved)"), "{metadata}");
    }

    #[test]
    fn a_page_never_holds_more_than_the_budget_of_watches() {
        let mut yaml = String::from("match: {group: example.com, kind: Widget}\nrelated:\n");
        for n in 0..10 {
            yaml.push_str(&format!("  q{n}: {{kind: Node, names: \"{{.spec.nodes}}\"}}\n"));
        }
        let registry = PageRegistry::with_user_sources(vec![("w.yaml".to_owned(), yaml)]);
        assert!(registry.errors().is_empty(), "{:?}", registry.errors());
        let mut value = widget();
        value["spec"]["nodes"] = json!(["a", "b", "c", "d", "e"]);
        let queries = Case::of(value).registry(registry).queries();
        let sent: usize = queries.iter().filter(|q| q.problem.is_none()).map(|q| q.select.names.len()).sum();
        assert_eq!(sent, 20, "four lookups of five names fit 24 watches");
        let refused: Vec<_> = queries.iter().filter_map(|q| q.problem.as_deref()).collect();
        assert_eq!(refused, ["Too many related lookups on this page"; 6]);
    }

    fn user_case(yaml: &str, value: Json) -> Case {
        let registry = PageRegistry::with_user_sources(vec![("user.yaml".to_owned(), yaml.to_owned())]);
        assert!(registry.errors().is_empty(), "{:#?}", registry.errors());
        Case::of(value).registry(registry)
    }

    #[test]
    fn a_user_page_for_secrets_never_sees_their_values() {
        // Redaction is the framework's, not the built-in Secret page's: a definition of the
        // user's that matches Secret reads sizes where the values were.
        let yaml = r#"
match: {kind: Secret}
header:
  badges:
    - {text: "{.data.password}"}
  stats:
    - {label: Token, value: "{.stringData.token}"}
related:
  named:
    kind: ConfigMap
    names: "{.data.password}"
sections:
  - title: Everything
    fields:
      - {label: Data, value: "{.data}", as: json}
      - {label: Pairs, value: "{.data}", as: pairs}
      - {label: Password, value: "{.data.password}"}
      - {label: Token, value: "{.stringData.token}"}
      - {label: Applied, value: '{.metadata.annotations."kubectl.kubernetes.io/last-applied-configuration"}'}
      - {label: Annotations, value: "{.metadata.annotations}", as: json}
  - title: Keys
    table:
      rows: .data
      columns: [{title: Value, value: "{.}"}]
"#;
        let secret = json!({
            "apiVersion": "v1", "kind": "Secret", "type": "Opaque",
            "metadata": {"name": "db", "namespace": "team-search", "uid": "uid-db", "annotations": {
                "kubectl.kubernetes.io/last-applied-configuration":
                    "{\"data\":{\"password\":\"c3VwZXItc2VjcmV0\"},\"stringData\":{\"token\":\"tok-123\"}}"}},
            "data": {"password": "c3VwZXItc2VjcmV0", "ca.crt": "bm90LXNlY3JldA=="},
            "stringData": {"token": "tok-123"}
        });
        let case = user_case(yaml, secret);
        let page = case.page();
        assert_eq!(&*page.source, "user:user.yaml");
        let everything = format!("{page:?} {:?}", case.queries());
        for leaked in ["c3VwZXItc2VjcmV0", "super-secret", "bm90LXNlY3JldA", "not-secret", "tok-123"] {
            assert!(!everything.contains(leaked), "{leaked} is on the page:\n{}", case.dump());
        }
        // The sizes are there: "super-secret" is 12 bytes, the token 7 characters.
        assert!(case.section("everything").contains("  Password: 12\n  Token: 7\n"), "{}", case.dump());
    }

    #[test]
    fn huge_counts_do_not_overflow() {
        let mut value = widget();
        value["spec"]["parts"] = json!([
            {"name": "front", "replicas": i64::MAX}, {"name": "back", "replicas": i64::MAX}, {"name": "x", "replicas": 9e300}
        ]);
        value["spec"]["size"] = json!(u64::MAX);
        let case = case(value);
        assert_eq!(case.query("pods").want, Some(crate::pages::template::MAX_COUNT));
        let page = case.rows("pods", POD_HEADERS, &[&["w1-front-0", "1/1", "Running", "0", "node-a", "front"]]).page();
        assert!(page.related("pods").is_some_and(|view| view.rollup.want == Some(crate::pages::template::MAX_COUNT)));
    }

    #[test]
    fn stats_can_be_kept_and_can_be_links() {
        let yaml = r#"
match: {group: example.com, kind: Widget}
header:
  stats:
    - {label: Gone, value: "{.spec.nope}"}
    - {label: Kept, value: "{.spec.nope}", keep: true}
    - {label: Secret, value: "{.spec.secretName}", link: {kind: Secret}}
    - {label: Gadget, value: "{.spec.gadget}", link: {kind: Gadget, group: example.com}}
related:
  secret:
    kind: Secret
    names: "{.spec.secretName}"
"#;
        let case = user_case(yaml, widget()).rows("secret", &["Name", "Type"], &[&["w1-credentials", "Opaque"]]);
        assert!(
            case.dump().contains(
                "stats: Kept - (neutral) · Secret w1-credentials (neutral) => secrets/w1-credentials · Gadget g1 (neutral)\n"
            ),
            "{}",
            case.dump()
        );
        let page = case.page();
        let secret = page.header.stats.iter().find(|stat| &*stat.label == "Secret").expect("the stat");
        let target = secret.link.as_ref().expect("a stat with a link opens the object");
        assert_eq!((&*target.name, target.namespace.as_deref()), ("w1-credentials", Some("team-search")));
        // A kind the cluster does not serve is text, not a dead link.
        assert!(page.header.stats.iter().any(|stat| &*stat.label == "Gadget" && stat.link.is_none()));
    }

    #[test]
    fn a_name_that_does_not_exist_counts_in_the_header() {
        // The header and the section say the same: two of the three backends are there.
        let yaml = r#"
match: {group: example.com, kind: Widget}
related:
  backends:
    title: Backends
    kind: Service
    names: "{.spec.backends}"
    header: true
sections:
  - {related: backends}
"#;
        let mut value = widget();
        value["spec"]["backends"] = json!(["web", "api", "gone"]);
        let case =
            user_case(yaml, value).rows("backends", &["Name", "Type"], &[&["web", "ClusterIP"], &["api", "ClusterIP"]]);
        let dump = case.dump();
        let stat = dump.lines().find(|line| line.starts_with("stats: ")).unwrap_or_default();
        let summary = case.section("backends").lines().next().unwrap_or_default().to_owned();
        assert_eq!(stat, "stats: Backends 2/3 ready (warn) -> backends", "{dump}");
        assert!(summary.ends_with("[2/3 ready warn]"), "{dump}");
    }

    #[test]
    fn the_owners_section_shows_the_owners_query_whatever_its_id() {
        let yaml = r#"
match: {group: example.com, kind: Widget}
defaults: false
related:
  parents:
    title: Made by
    owners: true
sections:
  - {builtin: owners}
"#;
        let mut value = widget();
        value["metadata"]["ownerReferences"] =
            json!([{"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "parent", "uid": "uid-parent"}]);
        let case = user_case(yaml, value);
        let ids: Vec<String> = case.queries().iter().map(|query| query.id.to_string()).collect();
        assert_eq!(ids, ["parents/0"]);
        let case = case.rows("parents/0", &["Name", "Ready"], &[&["parent", "3/3"]]);
        let page = case.page();
        assert!(page.diagnostics.is_empty(), "{}", case.dump());
        let owners = page.sections.iter().find_map(|section| match &section.body {
            SectionBody::Related(view) => Some(view),
            _ => None,
        });
        let names: Vec<&str> = owners.expect("an owners section").items().map(|item| &*item.target.name).collect();
        assert_eq!(names, ["parent"], "{}", case.dump());
    }

    #[test]
    fn related_queries_can_be_conditional_and_narrowed() {
        let yaml = r#"
match: {group: example.com, kind: Widget}
related:
  autoscalers:
    kind: HorizontalPodAutoscaler
    group: autoscaling
    all: true
    when: .spec.size > 1
    match: {column: Reference, equals: "Widget/{.metadata.name}"}
  missing:
    title: Maybe there
    kind: ConfigMap
    names: "{.spec.secretName}"
    optional: true
sections:
  - {related: autoscalers, hide_empty: true}
  - {related: missing, hide_empty: true}
"#;
        let headers = &["Name", "Reference", "MinPods"];
        let rows: &[&[&str]] =
            &[&["mine", "Widget/w1", "1"], &["other", "Widget/w2", "1"], &["d", "Deployment/w1", "2"]];
        let case = user_case(yaml, widget()).rows("autoscalers", headers, rows);
        let section = case.section("autoscalers");
        assert!(section.contains(" mine ") && !section.contains("other") && !section.contains(" d "), "{section}");
        assert!(!section.contains("open:"), "the table would show the whole namespace: {section}");
        assert_eq!(case.section("missing"), "", "an optional name that is not there is not announced");
        // While loading, a narrowed list says nothing yet.
        assert_eq!(user_case(yaml, widget()).loading().section("autoscalers"), "");
        // The condition decides whether the query is made at all.
        let mut small = widget();
        small["spec"]["size"] = json!(1);
        let ids: Vec<String> = user_case(yaml, small).queries().iter().map(|query| query.id.to_string()).collect();
        assert_eq!(ids, ["missing"]);
    }

    #[test]
    fn the_page_is_built_from_the_definition() {
        let case = case(widget())
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["w1-front-0", "1/1", "Running", "0", "node-a", "front"],
                    &["w1-front-1", "0/1", "CrashLoopBackOff", "7", "node-b", "front"],
                    &["w1-back-0", "1/1", "Running", "0", "node-a", "back"],
                ],
            )
            .rows("secret", &["Name", "Type"], &[&["w1-credentials", "Opaque"]])
            .rows("nodes", &["Name", "Status"], &[&["node-a", "Ready"]]);
        let page = case.page();
        let dump = testing::dump(&page);
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert_eq!(&*page.source, "user:widget.yaml");

        // Header: badges in order, the default tone for a bare value, stats then rollups.
        assert!(dump.contains("badges: [Ready good] [Paused warn] [yellow warn]\n"), "{dump}");
        assert!(dump.contains("stats: Size 3 (neutral) · Retries 2 (warn) · Pods 2/3 ready (bad) -> pods\n"), "{dump}");

        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "spec", "flags", "parts", "kept-empty", "progress", "pods", "secret", "nodes"]);

        let spec = case.section("spec");
        assert_eq!(
            spec,
            "== spec: Spec (fields)\n  Size: 3\n  Image: `widget:1`\n  Kept: -\n  Secret: ->w1-credentials (neutral)\n  Nodes: ->node-a (good), ->node-b (warn)\n  Gadget: ->g1 (unresolved)\n  Created: @1749996400\n"
        );
        assert_eq!(case.section("flags"), "== flags: Flags (badges)\n  [Paused warn]\n");
        assert_eq!(
            case.section("parts"),
            "== parts: Parts (table)\n  | Name | Of | Pods | Count | Worst | Links | Note* |\n  | `front` | w1 | 1/2 bad | 2 | [CrashLoopBackOff bad] | ->w1-front-0 (good), ->w1-front-1 (bad) | serves |\n  | `back` | w1 | 1/1 good | 1 | [Running good] | ->w1-back-0 (good) | - |\n"
        );
        assert_eq!(case.section("kept-empty"), "== kept-empty: Kept empty (table)\n  | A |\n  (Nothing here)\n");
        assert_eq!(case.section("progress"), "== progress: Progress (progress)\n  Ready 2/3 warn\n");
        assert_eq!(
            case.section("pods"),
            "== pods: Pods (related) [2/3 ready bad]\n  (ready) 2/3 ready bad\n  -- back 1/1 ready\n  [Running good] w1-back-0  1/1 | Running | 0 | node-a\n  -- front 1/2 ready\n  [CrashLoopBackOff bad] w1-front-1  0/1 | CrashLoopBackOff | 7 | node-b\n  [Running good] w1-front-0  1/1 | Running | 0 | node-a\n  open: Pods of widget/w1\n"
        );
        assert!(case.section("secret").starts_with("== secret: Credentials (related)"), "{dump}");
        assert!(case.section("nodes").starts_with("== nodes: Nodes (related) [1/2 ready warn] collapsed\n"), "{dump}");
        assert!(case.section("nodes").contains("[Not found warn] node-b"), "{dump}");
        assert_eq!(page.youngest, Some(NOW - 3600), "the newest age on the page");
    }

    #[test]
    fn related_states_show_in_their_sections() {
        // Loading: joins have nothing honest to say, rollups stay out of the header.
        let loading = case(widget()).loading();
        let page = loading.page();
        assert!(
            loading.section("parts").contains("| `front` | w1 | - | - | - | - | serves |"),
            "{}",
            loading.section("parts")
        );
        assert!(page.header.stats.iter().all(|s| s.section.is_none()), "{:?}", page.header.stats);
        assert!(loading.section("pods").contains("(loading)"));
        assert!(loading.section("config").contains("(loading)"), "hide_empty does not hide a list still loading");
        assert_eq!(page.section("pods").and_then(|s| s.summary.clone()), None);

        // Answered with nothing: hide_empty hides, wanted pods are a warning.
        let empty = case(widget());
        assert_eq!(empty.section("config"), "");
        assert_eq!(empty.section("claims"), "", "a query that was never made hides too");
        assert!(
            empty.section("pods").starts_with("== pods: Pods (related) [0/3 ready warn]"),
            "{}",
            empty.section("pods")
        );
        assert!(empty.dump().contains("Pods 0/3 ready (warn) -> pods"));

        // Forbidden and failed lists say so and stay out of the header.
        let refused = case(widget())
            .state("pods", SetState::Forbidden("pods is forbidden".into()))
            .state("config", SetState::Failed("boom".into()));
        assert!(refused.section("pods").contains("(forbidden: pods is forbidden)"));
        assert!(refused.section("config").contains("(failed: boom)"), "a failure is never hidden");
        assert!(!refused.dump().contains("Pods 0/3"));

        // The error message section appears with its condition.
        let mut failed = widget();
        failed["status"]["error"] = json!(true);
        assert_eq!(case(failed.clone()).section("problem"), "== problem: Problem (message)\n  bad: Failed: unknown\n");
        failed["status"]["reason"] = json!("disk full");
        failed["status"]["detail"] = json!("see events");
        assert_eq!(
            case(failed).section("problem"),
            "== problem: Problem (message)\n  bad: Failed: disk full\n  see events\n"
        );
    }

    #[test]
    fn defaults_can_be_turned_off_and_conditions_declared() {
        let yaml = "match: {group: example.com, kind: Widget}\ndefaults: false\nsections:\n  - {title: Health, conditions: .status.health.conditions}\n  - {builtin: metadata}\n";
        let registry = PageRegistry::with_user_sources(vec![("w.yaml".to_owned(), yaml.to_owned())]);
        assert!(registry.errors().is_empty(), "{:?}", registry.errors());
        let mut value = widget();
        value["status"]["phase"] = json!("Running");
        value["status"]["conditions"] = json!([{"type": "Ready", "status": "True"}]);
        value["status"]["health"] = json!({"conditions": [{"type": "Synced", "status": "False", "reason": "Lag"}]});
        value["metadata"]["ownerReferences"] = json!([{"apiVersion": "v1", "kind": "Pod", "name": "p", "uid": "u"}]);
        let case = Case::of(value.clone()).registry(registry);
        let page = case.page();
        assert!(page.header.badges.is_empty(), "no default badges");
        assert!(case.queries().is_empty(), "owners are not looked up");
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["health", "metadata"], "metadata where the definition puts it; no default conditions");
        assert_eq!(case.section("health"), "== health: Health (conditions)\n  Synced [False warn] Lag \n");

        // With the defaults, undeclared conditions are appended and badges derived.
        let registry = PageRegistry::with_user_sources(vec![(
            "w.yaml".to_owned(),
            "match: {group: example.com, kind: Widget}\n".to_owned(),
        )]);
        let case = Case::of(value).registry(registry);
        let page = case.page();
        assert_eq!(page.header.badges, [Badge::new("Running", Tone::Good)]);
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "conditions"]);
        assert_eq!(case.queries().len(), 1, "the owner");
    }

    #[test]
    fn the_generic_page_shows_what_the_overview_did() {
        let mut value = widget();
        value["status"]["phase"] = json!("Degraded");
        value["status"]["conditions"] = json!([{"type": "Ready", "status": "False", "reason": "Lag", "lastTransitionTime": "2025-06-15T15:00:00Z"}]);
        let case = Case::of(value.clone());
        let ids: Vec<String> = case.queries().iter().map(|q| q.id.to_string()).collect();
        assert_eq!(
            ids,
            [
                "scale_target",
                "target",
                "self",
                "children/deployments",
                "children/statefulsets",
                "children/daemonsets",
                "children/jobs",
                "children/services",
                "children/configmaps",
                "children/persistentvolumeclaims"
            ]
        );
        let me = case.query("self");
        assert_eq!((&*me.target.kind, me.select.names[0].name.as_ref(), me.header), ("Widget", "w1", false));
        let children = case.query("children/statefulsets");
        assert_eq!((children.select.owner_uid.as_deref(), children.header), (Some("uid-w1"), false));

        let case = case
            .rows("self", &["Name", "Desired", "Phase", "Age", "Zone+"], &[&["w1", "3", "Degraded", "5m", "a"]])
            .rows(
                "children/statefulsets",
                &["Name", "Ready", "owner:"],
                &[&["w1-0", "1/1", "uid-w1"], &["w1-1", "0/1", "uid-w1"], &["other", "0/3", "uid-another"]],
            )
            .rows("children/services", &["Name", "Type"], &[&["w1", "ClusterIP"]])
            .state("children/configmaps", SetState::Forbidden("no".into()));
        let page = case.page();
        let dump = testing::dump(&page);
        assert_eq!(&*page.source, "generic");
        assert!(dump.contains("badges: [Degraded bad]\n"), "{dump}");
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "summary", "spec", "status", "references", "children", "conditions"]);
        assert_eq!(
            case.section("summary"),
            "== summary: Summary (fields)\n  Desired: 3\n  Phase: Degraded\n  Zone: a\n"
        );
        assert!(case.section("spec").contains("  size: 3\n  image: widget:1\n  paused: true\n"), "{dump}");
        assert_eq!(
            case.section("children"),
            "== children: Children (related)\n  (ready) 2/3 ready warn\n  -- Services 1\n  [ neutral] Service/w1  \n  -- StatefulSets 1/2 ready\n  [0/1 warn] StatefulSet/w1-1  \n  [1/1 good] StatefulSet/w1-0  \n  -- Not allowed to list ConfigMaps 0\n"
        );
        assert_eq!(page.youngest, Some(NOW - 400), "the condition's transition");

        // Nothing owned: no Children section. Cluster-scoped objects are not probed at all.
        let alone = Case::of(value.clone());
        assert_eq!(alone.section("children"), "");
        value["metadata"].as_object_mut().expect("metadata").remove("namespace");
        let ids: Vec<String> = Case::of(value).queries().iter().map(|q| q.id.to_string()).collect();
        assert_eq!(ids, ["scale_target", "target", "self"], "the conventions are planned but never sent");
    }
}
