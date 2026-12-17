//! Helpers for the unit tests of pages: discovery, Table rows written as strings, a [`Case`]
//! that plans and builds the page of a fixture, and a stable text dump of a [`Page`].
//!
//! ```ignore
//! let case = Case::new(include_str!("../fixtures/workloads/deployment-rolling.json"))
//!     .rows("pods", &["Name", "Ready", "Status", "Restarts", "Node"], &[&["api-1", "1/1", "Running", "0", "node-a"]]);
//! let page = case.page();
//! assert!(case.dump().contains("[Rolling out 1/3 info]"));
//! ```

// A toolbox for page authors: not every helper is used by the framework's own tests.
#![allow(dead_code)]

use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use serde_json::Value as Json;

use super::model::{
    Badge, BudgetSource, LineKind, MetricsLine, Page, RelatedState, Section, SectionBody, Tone, Value, Width,
};
use super::registry::{PageRegistry, PageSpec};
use super::related::{RelatedData, RelatedQuery, RelatedSet, SetState, TypeRef, resolve_type};
use super::{PageContext, StatusRule};
use crate::metrics::{Budget, Members, format_cpu, format_memory};
use crate::object::KubeObject;
use crate::types::{Cell, ColumnDef, ColumnKind, OWNER_COLUMN, OWNER_FORMAT, ResourceType, Row, TypeKey};

/// `now` of every test context: 2025-06-15T15:06:40Z.
pub const NOW: i64 = 1_750_000_000;
/// Namespace of the rows [`rows`] makes.
pub const NAMESPACE: &str = "team-search";

pub fn ty(group: &str, version: &str, plural: &str, kind: &str, namespaced: bool) -> ResourceType {
    ResourceType {
        key: TypeKey::new(group, version, plural),
        kind: kind.into(),
        namespaced,
        verbs: ["get", "list", "watch"].into_iter().map(Arc::from).collect(),
        short_names: Vec::new(),
        categories: Vec::new(),
    }
}

/// Discovery of a cluster that serves every kind a built-in page refers to, the OpenSearch
/// operator's kinds, and `example.com/v1 Widget` (a CRD without a page).
pub fn types() -> Vec<ResourceType> {
    vec![
        ty("", "v1", "pods", "Pod", true),
        ty("", "v1", "nodes", "Node", false),
        ty("", "v1", "namespaces", "Namespace", false),
        ty("", "v1", "services", "Service", true),
        ty("", "v1", "configmaps", "ConfigMap", true),
        ty("", "v1", "secrets", "Secret", true),
        ty("", "v1", "serviceaccounts", "ServiceAccount", true),
        ty("", "v1", "persistentvolumeclaims", "PersistentVolumeClaim", true),
        ty("", "v1", "persistentvolumes", "PersistentVolume", false),
        ty("", "v1", "events", "Event", true),
        ty("apps", "v1", "deployments", "Deployment", true),
        ty("apps", "v1", "replicasets", "ReplicaSet", true),
        ty("apps", "v1", "statefulsets", "StatefulSet", true),
        ty("apps", "v1", "daemonsets", "DaemonSet", true),
        ty("batch", "v1", "jobs", "Job", true),
        ty("batch", "v1", "cronjobs", "CronJob", true),
        ty("policy", "v1", "poddisruptionbudgets", "PodDisruptionBudget", true),
        ty("autoscaling", "v2", "horizontalpodautoscalers", "HorizontalPodAutoscaler", true),
        ty("networking.k8s.io", "v1", "ingresses", "Ingress", true),
        ty("networking.k8s.io", "v1", "ingressclasses", "IngressClass", false),
        ty("networking.k8s.io", "v1", "networkpolicies", "NetworkPolicy", true),
        ty("discovery.k8s.io", "v1", "endpointslices", "EndpointSlice", true),
        ty("storage.k8s.io", "v1", "storageclasses", "StorageClass", false),
        ty("opensearch.opster.io", "v1", "opensearchclusters", "OpenSearchCluster", true),
        ty("opensearch.opster.io", "v1", "opensearchusers", "OpensearchUser", true),
        ty("opensearch.opster.io", "v1", "opensearchroles", "OpensearchRole", true),
        ty("example.com", "v1", "widgets", "Widget", true),
    ]
}

/// A context for an object of `kind` named `test`.
pub fn ctx<'a>(types: &'a [ResourceType], kind: &str) -> PageContext<'a> {
    let ty =
        types.iter().find(|t| t.kind.eq_ignore_ascii_case(kind)).unwrap_or_else(|| panic!("{kind} is not a test type"));
    PageContext { ty, types, now: NOW, object_name: "test" }
}

/// Table columns and rows from strings.
///
/// * the `Name` column also gives the row its name; the uid is `uid-<name>`, the namespace
///   [`NAMESPACE`], the creation time an hour before [`NOW`];
/// * a header `label:<key>` is a label column (as `TableQuery::label_columns` appends them);
/// * a header `owner:` is the owner-uid column (as `TableQuery::owner_column` appends it).
///   [`Case::rows`] adds it for `owned` queries, naming the object itself, unless the test
///   gives one: write it to put other owners' children into the list;
/// * a header ending in `+` is a wide (priority 1) column;
/// * `""` is an empty cell; a name ending in ` (deleting)` marks the row as terminating.
pub fn rows(headers: &[&str], cells: &[&[&str]]) -> (Vec<ColumnDef>, Vec<Row>) {
    let columns: Vec<ColumnDef> = headers
        .iter()
        .map(|header| {
            let (name, format, priority) = match (header.strip_prefix("label:"), header.strip_suffix('+')) {
                _ if *header == "owner:" => (OWNER_COLUMN, OWNER_FORMAT, 1),
                (Some(key), _) => (key, "label", 1),
                (None, Some(wide)) => (wide, "", 1),
                (None, None) if header.eq_ignore_ascii_case("name") => (*header, "name", 0),
                (None, None) => (*header, "", 0),
            };
            ColumnDef {
                name: name.into(),
                kind: ColumnKind::Text,
                format: format.into(),
                description: "".into(),
                priority,
            }
        })
        .collect();
    let name_at = columns.iter().position(|c| c.name.eq_ignore_ascii_case("name"));
    let rows = cells
        .iter()
        .enumerate()
        .map(|(at, cells)| {
            assert_eq!(cells.len(), headers.len(), "row {at} has {} cells for {} headers", cells.len(), headers.len());
            let raw = name_at.map_or_else(|| format!("row-{at}"), |i| cells[i].to_owned());
            let (name, deleting) = match raw.strip_suffix(" (deleting)") {
                Some(name) => (name.to_owned(), true),
                None => (raw, false),
            };
            Row {
                uid: format!("uid-{name}").into(),
                name: name.as_str().into(),
                namespace: Some(NAMESPACE.into()),
                created: Some(NOW - 3600),
                deleting,
                cells: cells
                    .iter()
                    .enumerate()
                    .map(|(i, text)| match *text {
                        "" => Cell::Empty,
                        _ if Some(i) == name_at => Cell::Text(name.as_str().into()),
                        text => Cell::Text(text.into()),
                    })
                    .collect(),
            }
        })
        .collect();
    (columns, rows)
}

fn registry() -> &'static PageRegistry {
    static REGISTRY: OnceLock<PageRegistry> = OnceLock::new();
    REGISTRY.get_or_init(PageRegistry::builtin)
}

struct Table {
    id: String,
    columns: Vec<ColumnDef>,
    rows: Vec<Row>,
    state: SetState,
}

/// One object and the related rows a test gives it. Queries are planned by the page of the
/// object's kind exactly as the app does; a query the test gives no rows is answered with
/// zero rows (`Ready`), unless [`Case::loading`] says otherwise.
pub struct Case {
    pub types: Vec<ResourceType>,
    pub obj: KubeObject,
    tables: Vec<Table>,
    loading: bool,
    registry: Option<PageRegistry>,
}

impl Case {
    /// From a JSON fixture (`include_str!`), with [`types`].
    pub fn new(fixture: &str) -> Case {
        let value: Json = serde_json::from_str(fixture).unwrap_or_else(|e| panic!("the fixture is not JSON: {e}"));
        Case::with_types(value, types())
    }

    pub fn of(value: Json) -> Case {
        Case::with_types(value, types())
    }

    pub fn with_types(value: Json, types: Vec<ResourceType>) -> Case {
        Case { types, obj: KubeObject::new(value), tables: Vec::new(), loading: false, registry: None }
    }

    /// Uses the pages of `registry` (user definitions) instead of the built-ins.
    pub fn registry(mut self, registry: PageRegistry) -> Case {
        self.registry = Some(registry);
        self
    }

    /// The rows the related query `id` (or `owners/0`, `children/pods`, `self`) answers with.
    pub fn rows(mut self, id: &str, headers: &[&str], cells: &[&[&str]]) -> Case {
        let (mut columns, mut rows) = rows(headers, cells);
        // An `owned` query lists the whole namespace with owner uids captured. Rows written
        // without an `owner:` column are the object's own children.
        let owner = self.queries().into_iter().find(|query| *query.id == *id).and_then(|query| query.select.owner_uid);
        if let Some(owner) = owner.filter(|_| !columns.iter().any(|column| &*column.format == OWNER_FORMAT)) {
            columns.push(ColumnDef {
                name: OWNER_COLUMN.into(),
                kind: ColumnKind::Text,
                format: OWNER_FORMAT.into(),
                description: "".into(),
                priority: 1,
            });
            for row in &mut rows {
                row.cells = row.cells.iter().cloned().chain([Cell::Text(owner.clone())]).collect();
            }
        }
        self.tables.retain(|table| table.id != id);
        self.tables.push(Table { id: id.to_owned(), columns, rows, state: SetState::Ready });
        self
    }

    /// The state of the related query `id` (its rows, if any, are kept).
    pub fn state(mut self, id: &str, state: SetState) -> Case {
        match self.tables.iter_mut().find(|table| table.id == id) {
            Some(table) => table.state = state,
            None => self.tables.push(Table { id: id.to_owned(), columns: Vec::new(), rows: Vec::new(), state }),
        }
        self
    }

    /// Queries without rows are still loading instead of answered with nothing.
    pub fn loading(mut self) -> Case {
        self.loading = true;
        self
    }

    fn ty(&self, kind: Option<&str>) -> ResourceType {
        let api_version = self.obj.api_version().unwrap_or("v1");
        let kind = kind.or(self.obj.kind()).unwrap_or("Unknown");
        let r = TypeRef::from_api_version(api_version, kind);
        resolve_type(&self.types, &r).cloned().unwrap_or_else(|| {
            let version = r.version.as_deref().unwrap_or("v1");
            ty(&r.group, version, &format!("{}s", kind.to_lowercase()), kind, self.obj.namespace().is_some())
        })
    }

    fn spec<'a>(&'a self, ty: &ResourceType) -> &'a PageSpec {
        self.registry.as_ref().unwrap_or_else(|| registry()).page_for(ty)
    }

    fn with<T>(&self, kind: Option<&str>, f: impl FnOnce(&PageSpec, &PageContext, &[RelatedQuery]) -> T) -> T {
        let ty = self.ty(kind);
        let cx =
            PageContext { ty: &ty, types: &self.types, now: NOW, object_name: self.obj.name().unwrap_or_default() };
        let spec = self.spec(&ty);
        let queries = spec.queries(&self.obj, &cx);
        f(spec, &cx, &queries)
    }

    /// The queries the page plans for the object.
    pub fn queries(&self) -> Vec<RelatedQuery> {
        self.with(None, |_, _, queries| queries.to_vec())
    }

    /// The planned query `id`.
    pub fn query(&self, id: &str) -> RelatedQuery {
        let queries = self.queries();
        let ids: Vec<&str> = queries.iter().map(|q| &*q.id).collect();
        queries.iter().find(|q| &*q.id == id).cloned().unwrap_or_else(|| panic!("no query {id}; planned: {ids:?}"))
    }

    pub fn page(&self) -> Page {
        self.build(None)
    }

    /// The page as if the object were of `kind` (for objects without `kind` / `apiVersion`).
    pub fn page_for_kind(&self, kind: &str) -> Page {
        self.build(Some(kind))
    }

    fn build(&self, kind: Option<&str>) -> Page {
        self.with(kind, |spec, cx, queries| {
            for table in &self.tables {
                let ids: Vec<&str> = queries.iter().map(|q| &*q.id).collect();
                assert!(
                    ids.contains(&table.id.as_str()),
                    "rows were given for {:?}, but the page plans {ids:?}",
                    table.id
                );
            }
            let empty: &[ColumnDef] = &[];
            let sets = queries
                .iter()
                .map(|query| {
                    let ty = resolve_type(&self.types, &query.target);
                    match self.tables.iter().find(|table| *table.id == *query.id) {
                        Some(table) => RelatedSet {
                            query,
                            ty,
                            state: table.state.clone(),
                            columns: &table.columns,
                            rows: table.rows.iter().collect(),
                        },
                        None => RelatedSet {
                            query,
                            ty,
                            state: if self.loading { SetState::Loading } else { SetState::Ready },
                            columns: empty,
                            rows: Vec::new(),
                        },
                    }
                })
                .collect();
            spec.build(&self.obj, &RelatedData { sets }, cx)
        })
    }

    /// [`dump`] of the page.
    pub fn dump(&self) -> String {
        dump(&self.page())
    }

    /// The dump of one section (its title line and body), or `""` when the page has no such
    /// section.
    pub fn section(&self, id: &str) -> String {
        self.page().section(id).map(dump_section).unwrap_or_default()
    }
}

/// `StatusRule` from pairs, for tests of related views.
pub fn status_rule(column: &str, tones: &[(&str, Tone)]) -> StatusRule {
    let map = tones.iter().map(|(key, tone)| ((*key).to_owned(), *tone)).collect();
    StatusRule { column: column.into(), tones: super::template::Tones::compile(&map).expect("valid tones") }
}

fn tone(tone: Tone) -> &'static str {
    match tone {
        Tone::Neutral => "neutral",
        Tone::Good => "good",
        Tone::Warn => "warn",
        Tone::Bad => "bad",
        Tone::Info => "info",
    }
}

fn badge(b: &Badge) -> String {
    format!("[{} {}]", b.text, tone(b.tone))
}

/// One value as text: `-` missing, `` `mono` ``, `[badge tone]`, `@unix` time,
/// `->Kind/name` link (`(tone)` when live, `(unresolved)` without a target), `2/3 warn` ratio,
/// list items joined with `, `, pairs as `k=v`.
pub fn value(v: &Value) -> String {
    match v {
        Value::Missing => "-".to_owned(),
        Value::Text(text) => text.to_string(),
        Value::Mono(text) => format!("`{text}`"),
        Value::Badge(b) => badge(b),
        Value::Time(unix) => format!("@{unix}"),
        Value::TimeTone { at, tone: t } => format!("@{at} ({})", tone(*t)),
        Value::Link(link) => {
            let mut out = String::from("->");
            if let Some(prefix) = &link.prefix {
                let _ = write!(out, "{prefix}/");
            }
            out.push_str(&link.text);
            match (&link.target, link.tone) {
                (None, _) => out.push_str(" (unresolved)"),
                (Some(_), Some(t)) => {
                    let _ = write!(out, " ({})", tone(t));
                }
                (Some(_), None) => {}
            }
            out
        }
        Value::Ratio { have, want, tone: t } => format!("{have}/{want} {}", tone(*t)),
        Value::List(items) => items.iter().map(value).collect::<Vec<_>>().join(", "),
        Value::Pairs(pairs) => pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", "),
    }
}

/// One line of a metrics section: `kind label: members budget [sparkline] [-> pod]`.
/// Budgets are `cpu request/limit memory request/limit`, with `-` for what is not set.
fn metrics_line(line: &MetricsLine) -> String {
    let kind = match line.kind {
        LineKind::Total => "total",
        LineKind::Container { sidecar: true, .. } => "sidecar",
        LineKind::Container { init: true, .. } => "init",
        LineKind::Container { .. } => "container",
        LineKind::Group => "group",
        LineKind::Pod => "pod",
        LineKind::Node => "node",
    };
    let members = match &line.members {
        Members::Node(name) => format!("node {name}"),
        Members::Pod(key) => format!("pod {}/{}", key.namespace, key.name),
        Members::Container(key, container) => format!("container {}/{}/{container}", key.namespace, key.name),
        Members::Pods(pods) => format!("{} pods", pods.len()),
    };
    let amount = |value: Option<u64>, format: fn(u64) -> String| value.map_or_else(|| "-".to_owned(), format);
    let known = |b: &Budget| {
        format!(
            "cpu {}/{} memory {}/{}",
            amount(b.cpu_request, format_cpu),
            amount(b.cpu_limit, format_cpu),
            amount(b.memory_request, format_memory),
            amount(b.memory_limit, format_memory)
        )
    };
    let budget = match &line.budget {
        BudgetSource::Known(budget) => known(budget),
        BudgetSource::Node(node) => format!(
            "allocatable cpu {} memory {}",
            format_cpu(node.allocatable.cpu_nanos),
            format_memory(node.allocatable.memory_bytes)
        ),
        BudgetSource::PodSpecs => "pod-specs".to_owned(),
        BudgetSource::None => "no budget".to_owned(),
    };
    let mut out = format!("{kind} {}: {members}; {budget}", line.label);
    if line.sparkline {
        out.push_str("; sparkline");
    }
    if let Some(link) = &line.link {
        let _ = write!(out, "; ->{}/{}", link.ty.plural, link.name);
    }
    out
}

fn dump_section(section: &Section) -> String {
    let mut out = String::new();
    let _ = write!(out, "== {}: {} ({})", section.id, section.title, section.body.kind());
    if let Some(summary) = &section.summary {
        let _ = write!(out, " {}", badge(summary));
    }
    if section.collapsed {
        out.push_str(" collapsed");
    }
    out.push('\n');
    match &section.body {
        SectionBody::Fields(fields) => {
            for field in fields {
                let _ = writeln!(out, "  {}: {}", field.label, value(&field.value));
            }
        }
        SectionBody::Badges(badges) => {
            let _ = writeln!(out, "  {}", badges.iter().map(badge).collect::<Vec<_>>().join(" "));
        }
        SectionBody::Conditions(conditions) => {
            for c in conditions {
                let _ = writeln!(out, "  {} {} {} {}", c.ty, badge(&c.status), c.reason, c.message);
            }
        }
        SectionBody::Table(table) => {
            let titles: Vec<String> = table
                .columns
                .iter()
                .map(|c| if c.width == Width::Flex { format!("{}*", c.title) } else { c.title.to_string() })
                .collect();
            let _ = writeln!(out, "  | {} |", titles.join(" | "));
            for row in &table.rows {
                let _ = writeln!(out, "  | {} |", row.iter().map(value).collect::<Vec<_>>().join(" | "));
            }
            if table.rows.is_empty() {
                let _ = writeln!(out, "  ({})", table.empty);
            }
            if table.truncated > 0 {
                let _ = writeln!(out, "  +{} more", table.truncated);
            }
        }
        SectionBody::Progress(bars) => {
            for bar in bars {
                let _ = writeln!(out, "  {} {}/{} {}", bar.label, bar.have, bar.want, tone(bar.tone));
            }
        }
        SectionBody::Related(view) => {
            let state = match &view.state {
                RelatedState::Forbidden(m) | RelatedState::Failed(m) | RelatedState::Unavailable(m) => {
                    format!("{}: {m}", view.state.name())
                }
                other => other.name().to_owned(),
            };
            let _ = writeln!(out, "  ({state}) {} {}", view.rollup.text(), tone(view.rollup.tone));
            for group in &view.groups {
                if let Some(title) = &group.title {
                    let _ = writeln!(out, "  -- {title} {}", group.rollup.text());
                }
                for item in &group.items {
                    let kind = item.kind.as_ref().map(|kind| format!("{kind}/")).unwrap_or_default();
                    let cells: Vec<&str> = item.cells.iter().map(|c| &**c).collect();
                    let _ =
                        writeln!(out, "  {} {kind}{}  {}", badge(&item.status), item.target.name, cells.join(" | "));
                }
            }
            if view.hidden > 0 {
                let _ = writeln!(out, "  +{} more", view.hidden);
            }
            if let Some(open) = &view.open {
                let _ = writeln!(out, "  open: {}", open.label);
            }
        }
        SectionBody::Message(message) => {
            let _ = writeln!(out, "  {}: {}", tone(message.tone), message.title);
            if let Some(detail) = &message.detail {
                let _ = writeln!(out, "  {detail}");
            }
        }
        SectionBody::Metrics(block) => {
            let demands: Vec<String> = block.demands.iter().map(|demand| demand.label()).collect();
            let _ = writeln!(out, "  demands: {}", demands.join(", "));
            if let Some(problem) = &block.problem {
                let _ = writeln!(out, "  problem: {problem}");
            }
            for line in block.all_lines() {
                let _ = writeln!(out, "  {} [{}]", metrics_line(line), line.series.0);
            }
            if block.hidden > 0 {
                let _ = writeln!(out, "  +{} more", block.hidden);
            }
        }
        SectionBody::Slot => {}
    }
    out
}

/// The whole page as text: source, header badges and stats, then every section. Stable, so
/// tests can assert on lines of it.
pub fn dump(page: &Page) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "source: {}", page.source);
    let _ = writeln!(out, "badges: {}", page.header.badges.iter().map(badge).collect::<Vec<_>>().join(" "));
    let stats: Vec<String> = page
        .header
        .stats
        .iter()
        .map(|s| {
            let jump = s.section.as_ref().map(|id| format!(" -> {id}")).unwrap_or_default();
            let open = s.link.as_ref().map(|target| format!(" => {}/{}", target.ty.plural, target.name));
            format!("{} {} ({}){jump}{}", s.label, s.value, tone(s.tone), open.unwrap_or_default())
        })
        .collect();
    let _ = writeln!(out, "stats: {}", stats.join(" · "));
    for section in &page.sections {
        out.push_str(&dump_section(section));
    }
    for diagnostic in &page.diagnostics {
        let _ = writeln!(out, "diagnostic: {diagnostic}");
    }
    out
}
