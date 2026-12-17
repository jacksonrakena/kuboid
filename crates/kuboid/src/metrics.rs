//! Resource metrics in the app: what the panes share to show CPU and memory usage.
//!
//! The numbers live in the engine (`kuboid_core::metrics::MetricsStore`, one per session) and
//! are polled only while somebody asks. This module is the app's side of that:
//!
//! * [`MetricsHub`] — one entity per [`crate::session_state::ClusterSession`]: the session's
//!   store, the poll interval from `KUBOID_METRICS_INTERVAL_MS`, and a small cache of node
//!   allocatable (table rows carry none).
//! * [`MetricsLease`] — what a pane holds while it shows metrics: a subscription and a task
//!   that tells the pane, at most once per frame, that its demands have new answers. Dropping
//!   the lease unsubscribes; a pane in a background tab pauses it.
//! * [`TableMetrics`] — the snapshot the pods and nodes tables read while painting and
//!   sorting, so a poll never touches the row model.
//! * Pure helpers: which demands a table has, when its columns are shown, what a cell and its
//!   tooltip say, the phase and text of a page's metrics section, bar and sparkline geometry.
//! * Elements: [`usage_bar`], [`sparkline`].
//!
//! See `docs/metrics.md`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use futures::channel::mpsc;
use futures::future::{Either, select};
use gpui::{
    App, Context, Div, Entity, Hsla, IntoElement, ParentElement as _, PathBuilder, Pixels, Styled as _, Task, canvas,
    div, point, px, relative,
};
use gpui_component::ActiveTheme as _;
use kuboid_core::dashboard::Tone;
use kuboid_core::format::format_duration;
use kuboid_core::metrics::{
    Budget, DemandStats, MAX_NAMESPACE_DEMANDS, MetricsDemand, MetricsIntervals, MetricsState, MetricsStats,
    MetricsStore, NodeBudget, NodeSamples, PodKey, PodSamples, Resource, Sample, SeriesSpec, Usage, format_cpu,
    format_memory, fraction, node_budget, node_tone, resolve, tone,
};
use kuboid_core::pages::{MetricsBlock, MetricsLine};
use kuboid_core::session::Session;
use kuboid_core::types::{ApiError, ApiErrorKind, ObjectRef, Row, TypeKey};

use crate::stores::StoreScope;
use crate::theme::tone_color;

/// A pane hears about new answers at most this often.
const FRAME: Duration = Duration::from_millis(16);
/// The narrow poll interval in milliseconds (default 15000); every other duration scales.
pub const INTERVAL_ENV: &str = "KUBOID_METRICS_INTERVAL_MS";
/// Fixed widths of the metric columns; the user may resize them like any column.
pub const POD_COLUMN_WIDTH: f32 = 96.;
pub const NODE_COLUMN_WIDTH: f32 = 120.;
/// Keys of the two virtual columns.
pub const CPU_KEY: &str = "@cpu";
pub const MEMORY_KEY: &str = "@memory";
/// Size of a line's sparkline on a detail page.
pub const SPARKLINE_WIDTH: f32 = 80.;
pub const SPARKLINE_HEIGHT: f32 = 16.;

/// How long a node's allocatable is believed, and how many are fetched at once.
const NODE_BUDGET_TTL: Duration = Duration::from_secs(600);
const NODE_FETCHES: usize = 8;
const NODE_QUEUE: usize = 256;

/// Reads [`INTERVAL_ENV`]: whole milliseconds, at least 100.
pub fn parse_interval(value: Option<&str>) -> Option<Duration> {
    let millis: u64 = value?.trim().parse().ok()?;
    (millis > 0).then(|| Duration::from_millis(millis.max(100)))
}

// ---------------------------------------------------------------------------------------------
// The hub
// ---------------------------------------------------------------------------------------------

/// The metrics of one cluster session, as the app's panes see them. Notifies its observers
/// when a node's allocatable arrived (the nodes table repaints).
pub struct MetricsHub {
    store: MetricsStore,
    session: Session,
    /// Allocatable and capacity by node name; `None` when the node could not be read.
    nodes: HashMap<Arc<str>, (Option<NodeBudget>, Instant)>,
    /// Queued or being fetched.
    wanted: HashSet<Arc<str>>,
    queue: VecDeque<Arc<str>>,
    fetching: usize,
}

impl MetricsHub {
    pub fn new(session: &Session) -> Self {
        let store = session.metrics();
        if let Some(narrow) = parse_interval(std::env::var(INTERVAL_ENV).ok().as_deref()) {
            store.set_intervals(MetricsIntervals::scaled_to(narrow));
        }
        Self {
            store,
            session: session.clone(),
            nodes: HashMap::new(),
            wanted: HashSet::new(),
            queue: VecDeque::new(),
            fetching: 0,
        }
    }

    pub fn store(&self) -> &MetricsStore {
        &self.store
    }

    /// Discovery was refreshed: forget "forbidden" and "not served" and ask again.
    pub fn refresh(&mut self) {
        self.nodes.clear();
        self.store.refresh();
    }

    /// A demand that fails because the credentials are no longer accepted. The engine reports
    /// that as an error of the demand; the session has to be told.
    pub fn auth_error(&self, demands: &[MetricsDemand]) -> Option<ApiError> {
        demands.iter().find_map(|demand| match self.store.state(demand) {
            MetricsState::Error(error) | MetricsState::Stale { error: Some(error), .. }
                if matches!(error.kind, ApiErrorKind::Unauthorized | ApiErrorKind::Auth) =>
            {
                Some(error)
            }
            _ => None,
        })
    }

    pub fn node_budget(&self, name: &str) -> Option<NodeBudget> {
        self.nodes.get(name).and_then(|(budget, _)| *budget)
    }

    /// Asks for allocatable and capacity of these nodes (the rows on screen): one GET each, a
    /// few at a time, cached.
    pub fn want_node_budgets(&mut self, names: &[Arc<str>], cx: &mut Context<Self>) {
        let now = Instant::now();
        for name in names {
            let fresh =
                self.nodes.get(name).is_some_and(|(_, at)| now.saturating_duration_since(*at) < NODE_BUDGET_TTL);
            if fresh || self.queue.len() >= NODE_QUEUE || !self.wanted.insert(name.clone()) {
                continue;
            }
            self.queue.push_back(name.clone());
        }
        self.pump(cx);
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        while self.fetching < NODE_FETCHES {
            let Some(name) = self.queue.pop_front() else { break };
            self.fetching += 1;
            let session = self.session.clone();
            let r = ObjectRef { ty: TypeKey::new("", "v1", "nodes"), namespace: None, name: name.clone() };
            cx.spawn(async move |this, cx| {
                let result = session.get_object(&r).await;
                this.update(cx, |this, cx| {
                    this.fetching -= 1;
                    this.wanted.remove(&name);
                    let budget = result.ok().and_then(|node| node_budget(node.value()));
                    this.nodes.insert(name, (budget, Instant::now()));
                    cx.notify();
                    this.pump(cx);
                })
                .ok();
            })
            .detach();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The lease
// ---------------------------------------------------------------------------------------------

enum Command {
    Demands(Vec<MetricsDemand>),
    Series(Vec<SeriesSpec>),
    Paused(bool),
}

/// What a pane holds while it shows metrics. The engine polls a demand only while an unpaused
/// lease (of any pane) asks for it; dropping the lease unsubscribes.
pub struct MetricsLease {
    commands: mpsc::UnboundedSender<Command>,
    demands: Vec<MetricsDemand>,
    series: Vec<SeriesSpec>,
    paused: bool,
    _task: Task<()>,
}

impl MetricsLease {
    /// Subscribes `demands` for the view of `cx`. `on_change` runs on the view, at most once
    /// per frame, when one of the demands has a new answer or state (or a pod budget arrived).
    pub fn new<V: 'static>(
        store: &MetricsStore,
        demands: Vec<MetricsDemand>,
        paused: bool,
        cx: &mut Context<V>,
        on_change: impl Fn(&mut V, &mut Context<V>) + 'static,
    ) -> Self {
        // A lease that starts paused must not count as a subscriber even for a moment.
        let mut subscription = store.subscribe(Vec::new());
        subscription.set_paused(paused);
        subscription.set_demands(demands.clone());
        let (commands, mut inbox) = mpsc::unbounded();
        let task = cx.spawn(async move |this, cx| {
            enum Event {
                Changed(bool),
                Command(Option<Command>),
            }
            loop {
                let event = {
                    let changed = pin!(subscription.changed());
                    match select(changed, inbox.next()).await {
                        Either::Left((alive, _)) => Event::Changed(alive),
                        Either::Right((command, _)) => Event::Command(command),
                    }
                };
                match event {
                    Event::Changed(false) | Event::Command(None) => break,
                    Event::Changed(true) => {
                        if this.update(cx, |this, cx| on_change(this, cx)).is_err() {
                            break;
                        }
                        cx.background_executor().timer(FRAME).await;
                    }
                    Event::Command(Some(Command::Demands(demands))) => subscription.set_demands(demands),
                    Event::Command(Some(Command::Series(series))) => subscription.set_series(series),
                    Event::Command(Some(Command::Paused(paused))) => subscription.set_paused(paused),
                }
            }
        });
        Self { commands, demands, series: Vec::new(), paused, _task: task }
    }

    pub fn demands(&self) -> &[MetricsDemand] {
        &self.demands
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn set_demands(&mut self, demands: Vec<MetricsDemand>) {
        if self.demands != demands {
            self.demands = demands.clone();
            self.commands.unbounded_send(Command::Demands(demands)).ok();
        }
    }

    /// The history series to keep (the lines of a page that draw a sparkline).
    pub fn set_series(&mut self, series: Vec<SeriesSpec>) {
        if self.series != series {
            self.series = series.clone();
            self.commands.unbounded_send(Command::Series(series)).ok();
        }
    }

    /// A paused lease does not count as a subscriber: its demands stop being polled once
    /// nobody else asks.
    pub fn set_paused(&mut self, paused: bool) {
        if self.paused != paused {
            self.paused = paused;
            self.commands.unbounded_send(Command::Paused(paused)).ok();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------------------------

/// The two tables that get `CPU` and `Memory` columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    Pods,
    Nodes,
}

impl TableKind {
    pub fn column_width(self) -> f32 {
        match self {
            TableKind::Pods => POD_COLUMN_WIDTH,
            TableKind::Nodes => NODE_COLUMN_WIDTH,
        }
    }
}

/// Core pods and core nodes only (not, say, `pods.metrics.k8s.io`).
pub fn table_kind(ty: &TypeKey) -> Option<TableKind> {
    match (&*ty.group, &*ty.plural) {
        ("", "pods") => Some(TableKind::Pods),
        ("", "nodes") => Some(TableKind::Nodes),
        _ => None,
    }
}

pub fn resource_key(resource: Resource) -> &'static str {
    match resource {
        Resource::Cpu => CPU_KEY,
        Resource::Memory => MEMORY_KEY,
    }
}

pub fn resource_title(resource: Resource) -> &'static str {
    match resource {
        Resource::Cpu => "CPU",
        Resource::Memory => "Memory",
    }
}

/// What a table asks the engine to poll: all nodes; for pods, one request per namespace when
/// the table shows at most [`MAX_NAMESPACE_DEMANDS`] of them (a namespace-scoped store, or a
/// small namespace selection), else every pod of the cluster. A role that may not read the
/// cluster's pod metrics therefore gets them for the namespaces it selects.
pub fn table_demands(kind: TableKind, scope: &StoreScope, selected: Option<&HashSet<Arc<str>>>) -> Vec<MetricsDemand> {
    if kind == TableKind::Nodes {
        return vec![MetricsDemand::AllNodes];
    }
    let mut namespaces: Vec<Arc<str>> = match scope {
        StoreScope::Namespace(namespace) => vec![namespace.clone()],
        StoreScope::Namespaces(namespaces) => namespaces.to_vec(),
        StoreScope::All => selected.map(|selected| selected.iter().cloned().collect()).unwrap_or_default(),
    };
    if namespaces.is_empty() || namespaces.len() > MAX_NAMESPACE_DEMANDS {
        return vec![MetricsDemand::AllPods];
    }
    namespaces.sort_unstable();
    namespaces.into_iter().map(MetricsDemand::NamespacePods).collect()
}

/// Whether the metric columns are shown, from `(had an answer in this session, state)` of each
/// demand. They appear with the first answer and stay through `Stale` and `Error`; they go
/// when every demand is refused or not served; while the demands of a changed namespace
/// selection are still loading they stay as they were (`previous`), so they do not flicker.
pub fn columns_shown(previous: bool, states: &[(bool, MetricsState)]) -> bool {
    let terminal = |state: &MetricsState| matches!(state, MetricsState::Forbidden | MetricsState::Unsupported);
    if states.iter().any(|(was_ready, state)| !terminal(state) && (*was_ready || state.has_values())) {
        true
    } else if states.iter().all(|(_, state)| terminal(state)) {
        false
    } else {
        previous
    }
}

/// What changed in a [`TableMetrics::refresh`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Refreshed {
    /// The columns appeared or went away.
    pub columns: bool,
    /// The samples are others than before (a sort by usage is out of date).
    pub data: bool,
}

/// The answers a pods or nodes table reads while it paints and sorts: `Arc`s of the engine's
/// immutable snapshots, swapped when the pane's lease reports a change.
pub struct TableMetrics {
    kind: TableKind,
    hub: Entity<MetricsHub>,
    store: MetricsStore,
    demands: Vec<MetricsDemand>,
    pods: Vec<Arc<PodSamples>>,
    nodes: Option<Arc<NodeSamples>>,
    shown: bool,
    stale: bool,
    fingerprint: u64,
}

impl TableMetrics {
    pub fn new(kind: TableKind, hub: Entity<MetricsHub>, demands: Vec<MetricsDemand>, cx: &App) -> Self {
        let store = hub.read(cx).store().clone();
        let mut this = Self {
            kind,
            hub,
            store,
            demands,
            pods: Vec::new(),
            nodes: None,
            shown: false,
            stale: false,
            fingerprint: 0,
        };
        this.refresh();
        this
    }

    pub fn kind(&self) -> TableKind {
        self.kind
    }

    /// Whether the columns are shown.
    pub fn shown(&self) -> bool {
        self.shown
    }

    /// The values are old (the last poll failed, or nobody polled for a while): drawn dimmed.
    pub fn stale(&self) -> bool {
        self.stale
    }

    pub fn set_demands(&mut self, demands: Vec<MetricsDemand>) -> Refreshed {
        if self.demands == demands {
            return Refreshed::default();
        }
        self.demands = demands;
        self.refresh()
    }

    /// Takes the newest answers from the store.
    pub fn refresh(&mut self) -> Refreshed {
        let states: Vec<(bool, MetricsState)> =
            self.demands.iter().map(|demand| (self.store.was_ready(demand), self.store.state(demand))).collect();
        let shown = columns_shown(self.shown, &states);
        self.stale = !states.iter().any(|(_, state)| matches!(state, MetricsState::Ready { .. }));
        let mut fingerprint = 0u64;
        let mut mix = |generation: u64| fingerprint = fingerprint.wrapping_mul(31).wrapping_add(generation + 1);
        match self.kind {
            TableKind::Pods => {
                self.pods = self.demands.iter().filter_map(|demand| self.store.pods(demand)).collect();
                self.pods.iter().for_each(|pods| mix(pods.generation()));
            }
            TableKind::Nodes => {
                self.nodes = self.store.nodes();
                self.nodes.iter().for_each(|nodes| mix(nodes.generation()));
            }
        }
        let refreshed = Refreshed { columns: shown != self.shown, data: fingerprint != self.fingerprint };
        (self.shown, self.fingerprint) = (shown, fingerprint);
        refreshed
    }

    /// `(usage, sample time, window)` of a row, if it has a sample.
    pub fn sample(&self, row: &Row) -> Option<(Usage, i64, u32)> {
        match self.kind {
            TableKind::Pods => {
                let namespace = row.namespace.as_deref()?;
                let sample = self.pods.iter().find_map(|pods| pods.get(namespace, &row.name))?;
                Some((sample.usage, sample.at, sample.window_ms))
            }
            TableKind::Nodes => {
                let sample = self.nodes.as_ref()?.get(&row.name)?;
                Some((sample.usage, sample.at, sample.window_ms))
            }
        }
    }

    /// The sort key of a row: absolute usage; `None` without a sample.
    pub fn usage(&self, row: &Row, resource: Resource) -> Option<u64> {
        self.sample(row).map(|(usage, ..)| usage.of(resource))
    }

    /// Requests and limits of a pod row, once its spec has been fetched.
    pub fn pod_budget(&self, row: &Row) -> Option<Budget> {
        let key = pod_key(row)?;
        self.store.budget(&key).map(|budget| budget.total)
    }

    pub fn node_budget(&self, row: &Row, cx: &App) -> Option<NodeBudget> {
        self.hub.read(cx).node_budget(&row.name)
    }

    /// What a cell shows; `None` for a row without a sample (a muted dash).
    pub fn meter(&self, row: &Row, resource: Resource, cx: &App) -> Option<Meter> {
        let value = self.usage(row, resource)?;
        Some(match self.kind {
            TableKind::Pods => pod_meter(resource, value, self.pod_budget(row).as_ref()),
            TableKind::Nodes => node_meter(resource, value, self.node_budget(row, cx).as_ref()),
        })
    }

    pub fn tooltip(&self, row: &Row, resource: Resource, now: i64, cx: &App) -> Vec<String> {
        let sample = self.sample(row);
        let (budget, node) = match self.kind {
            TableKind::Pods => (self.pod_budget(row), None),
            TableKind::Nodes => (None, self.node_budget(row, cx)),
        };
        meter_tooltip(
            self.kind,
            resource,
            sample.map(|(usage, ..)| usage.of(resource)),
            budget.as_ref(),
            node.as_ref(),
            sample.map(|(_, at, window)| (at, window)),
            now,
        )
    }
}

pub fn pod_key(row: &Row) -> Option<PodKey> {
    Some(PodKey { namespace: row.namespace.clone()?, name: row.name.clone() })
}

// ---------------------------------------------------------------------------------------------
// Cells
// ---------------------------------------------------------------------------------------------

/// `850m`, `1.2Gi`.
pub fn format_usage(resource: Resource, value: u64) -> String {
    match resource {
        Resource::Cpu => format_cpu(value),
        Resource::Memory => format_memory(value),
    }
}

/// `38%`; a fraction is not clamped (`140%` of a request).
pub fn percent_text(fraction: f32) -> String {
    format!("{:.0}%", f64::from(fraction.max(0.)) * 100.)
}

/// One value as a table cell draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct Meter {
    pub text: String,
    /// Usage against the request, else the limit (a node: allocatable); `None` while unknown.
    /// Not clamped.
    pub fraction: Option<f32>,
    pub tone: Tone,
}

pub fn pod_meter(resource: Resource, usage: u64, budget: Option<&Budget>) -> Meter {
    let against = budget.and_then(|budget| fraction(usage, budget.request(resource), budget.limit(resource)));
    Meter {
        text: format_usage(resource, usage),
        fraction: against.map(|(fraction, _)| fraction),
        tone: budget.map_or(Tone::Neutral, |budget| tone(resource, usage, budget)),
    }
}

/// A node shows the percentage of allocatable in the text: `3.1 / 38%`.
pub fn node_meter(resource: Resource, usage: u64, node: Option<&NodeBudget>) -> Meter {
    let value = format_usage(resource, usage);
    match node.map(|node| node.allocatable.of(resource)).filter(|allocatable| *allocatable > 0) {
        Some(allocatable) => {
            let fraction = (usage as f64 / allocatable as f64) as f32;
            Meter {
                text: format!("{value} / {}", percent_text(fraction)),
                fraction: Some(fraction),
                tone: node_tone(usage, allocatable),
            }
        }
        None => Meter { text: value, fraction: None, tone: Tone::Neutral },
    }
}

fn sampled_line(at: i64, window_ms: u32, now: i64) -> String {
    let ago = match now.saturating_sub(at) {
        ..=0 => "just now".to_owned(),
        secs => format!("{} ago", format_duration(secs)),
    };
    match window_ms {
        0 => format!("Sampled {ago}"),
        window => format!("Sampled {ago}, averaged over {:.0}s", f64::from(window) / 1000.),
    }
}

/// The lines of a cell's tooltip: usage, request, limit (a node: allocatable and capacity),
/// sample time and window.
pub fn meter_tooltip(
    kind: TableKind,
    resource: Resource,
    usage: Option<u64>,
    budget: Option<&Budget>,
    node: Option<&NodeBudget>,
    sample: Option<(i64, u32)>,
    now: i64,
) -> Vec<String> {
    let title = resource_title(resource);
    let Some(usage) = usage else {
        return vec![format!("{title}: no sample (the pod is not running, is new, or reports nothing)")];
    };
    let of = |budget: u64| match budget {
        0 => String::new(),
        budget => format!(" ({})", percent_text((usage as f64 / budget as f64) as f32)),
    };
    let mut lines = vec![format!("{title} {}", format_usage(resource, usage))];
    match kind {
        TableKind::Pods => match budget {
            None => lines.push("Requests and limits are being read".to_owned()),
            Some(budget) => {
                let line = |label: &str, value: Option<u64>| match value {
                    Some(value) => format!("{label} {}{}", format_usage(resource, value), of(value)),
                    None => format!("{label} not set"),
                };
                lines.push(line("Request", budget.request(resource)));
                lines.push(line("Limit", budget.limit(resource)));
            }
        },
        TableKind::Nodes => {
            if let Some(node) = node {
                let (allocatable, capacity) = (node.allocatable.of(resource), node.capacity.of(resource));
                lines.push(format!("Allocatable {}{}", format_usage(resource, allocatable), of(allocatable)));
                lines.push(format!("Capacity {}", format_usage(resource, capacity)));
            }
        }
    }
    if let Some((at, window_ms)) = sample.filter(|(at, _)| *at > 0) {
        lines.push(sampled_line(at, window_ms, now));
    }
    lines
}

// ---------------------------------------------------------------------------------------------
// Detail pages
// ---------------------------------------------------------------------------------------------

/// What a page's metrics section has to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The definition cannot be shown ("The related list is not pods").
    Problem,
    Unsupported,
    Forbidden,
    Loading,
    /// No values, and the last poll failed with this message.
    Failed(String),
    /// Answered, and nothing reports.
    Empty,
    /// The lines. `stale`: when the values were read, if they are old.
    Values {
        stale: Option<i64>,
    },
}

impl Phase {
    pub fn name(&self) -> &'static str {
        match self {
            Phase::Problem => "problem",
            Phase::Unsupported => "unsupported",
            Phase::Forbidden => "forbidden",
            Phase::Loading => "loading",
            Phase::Failed(_) => "error",
            Phase::Empty => "empty",
            Phase::Values { stale: None } => "ready",
            Phase::Values { stale: Some(_) } => "stale",
        }
    }

    pub fn has_lines(&self) -> bool {
        matches!(self, Phase::Values { .. })
    }
}

/// The phase of a section from the states of its demands. `reporting`: any line has a value.
pub fn phase(problem: bool, states: &[MetricsState], reporting: bool) -> Phase {
    if problem {
        return Phase::Problem;
    }
    if states.iter().any(MetricsState::has_values) {
        if !reporting {
            return Phase::Empty;
        }
        let fresh = states.iter().any(|state| matches!(state, MetricsState::Ready { .. }));
        let read = states.iter().filter_map(|state| match state {
            MetricsState::Stale { at, .. } => Some(*at),
            _ => None,
        });
        return Phase::Values { stale: if fresh { None } else { read.max() } };
    }
    if states.is_empty() || states.iter().any(|state| matches!(state, MetricsState::Loading | MetricsState::Unknown)) {
        return Phase::Loading;
    }
    if let Some(error) = states.iter().find_map(|state| match state {
        MetricsState::Error(error) => Some(error),
        _ => None,
    }) {
        return Phase::Failed(error.message.clone());
    }
    if states.iter().any(|state| matches!(state, MetricsState::Forbidden)) {
        Phase::Forbidden
    } else {
        Phase::Unsupported
    }
}

/// The phase of `block` right now.
pub fn block_phase(block: &MetricsBlock, store: &MetricsStore) -> Phase {
    let states: Vec<MetricsState> = block.demands.iter().map(|demand| store.state(demand)).collect();
    let reporting = block.all_lines().any(|line| resolve(line, store, &block.demands).usage.is_some());
    phase(block.problem.is_some(), &states, reporting)
}

/// The one muted line a section shows instead of (or, when stale, above) its lines.
pub fn phase_text(phase: &Phase, problem: Option<&str>, now: i64) -> Option<String> {
    Some(match phase {
        Phase::Problem => problem.unwrap_or("Metrics cannot be shown here.").to_owned(),
        Phase::Unsupported => "This cluster does not serve metrics (metrics.k8s.io).".to_owned(),
        Phase::Forbidden => "You are not allowed to read metrics here.".to_owned(),
        Phase::Loading => "Loading metrics…".to_owned(),
        Phase::Failed(message) => {
            format!("Metrics are unavailable: {}. Retrying.", message.trim().trim_end_matches('.'))
        }
        Phase::Empty => "No metrics reported yet.".to_owned(),
        Phase::Values { stale: Some(at) } => format!("as of {} ago", format_duration(now.saturating_sub(*at).max(1))),
        Phase::Values { stale: None } => return None,
    })
}

/// The history series a page's lease keeps: the lines that draw a sparkline.
pub fn series_of<'a>(blocks: impl IntoIterator<Item = &'a MetricsBlock>) -> Vec<SeriesSpec> {
    let lines = blocks.into_iter().flat_map(MetricsBlock::all_lines);
    lines
        .filter(|line| line.sparkline)
        .map(|line: &MetricsLine| SeriesSpec { id: line.series.clone(), members: line.members.clone() })
        .collect()
}

/// `req 500m · lim 1`, the part that is set; empty without either.
pub fn budget_text(resource: Resource, budget: &Budget) -> String {
    let part =
        |label: &str, value: Option<u64>| value.map(|value| format!("{label} {}", format_usage(resource, value)));
    [part("req", budget.request(resource)), part("lim", budget.limit(resource))]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// `38% of 8`, a node's usage against allocatable.
pub fn allocatable_text(resource: Resource, usage: u64, node: &NodeBudget) -> String {
    let allocatable = node.allocatable.of(resource);
    if allocatable == 0 {
        return String::new();
    }
    let share = percent_text((usage as f64 / allocatable as f64) as f32);
    let capacity = node.capacity.of(resource);
    let mut text = format!("{share} of {}", format_usage(resource, allocatable));
    if capacity != allocatable && capacity > 0 {
        text.push_str(&format!(" · capacity {}", format_usage(resource, capacity)));
    }
    text
}

// ---------------------------------------------------------------------------------------------
// Bars and sparklines
// ---------------------------------------------------------------------------------------------

/// Where a bar's fill ends and its ticks sit, as fractions of its width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BarGeometry {
    pub fill: f32,
    pub request: Option<f32>,
    pub limit: Option<f32>,
}

/// The bar is as long as the largest of usage, request and limit. `None` without a budget.
pub fn bar_geometry(usage: u64, request: Option<u64>, limit: Option<u64>) -> Option<BarGeometry> {
    let (request, limit) = (request.filter(|r| *r > 0), limit.filter(|l| *l > 0));
    let scale = usage.max(request.unwrap_or(0)).max(limit.unwrap_or(0));
    if (request.is_none() && limit.is_none()) || scale == 0 {
        return None;
    }
    let at = |value: u64| (value as f64 / scale as f64) as f32;
    Some(BarGeometry { fill: at(usage), request: request.map(at), limit: limit.map(at) })
}

/// A usage bar with the request and the limit marked as ticks. An empty box of the same size
/// when there is nothing to measure against, so columns stay aligned.
pub fn usage_bar(
    usage: u64,
    request: Option<u64>,
    limit: Option<u64>,
    tone: Tone,
    width: Pixels,
    height: Pixels,
    cx: &App,
) -> Div {
    let frame = div().w(width).h(height).flex_none();
    let Some(geometry) = bar_geometry(usage, request, limit) else { return frame };
    let theme = cx.theme();
    let color = tone_color(if tone == Tone::Neutral { Tone::Info } else { tone }, cx);
    let tick = |at: f32| {
        // Kept inside the bar: a tick at the very end would be clipped away.
        div().absolute().top_0().h_full().w(px(1.)).left(relative(at.clamp(0., 0.99))).bg(theme.foreground.opacity(0.7))
    };
    frame
        .relative()
        .rounded(px(1.))
        .bg(theme.border)
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .h_full()
                .rounded(px(1.))
                .bg(color)
                .w(relative(geometry.fill.clamp(0., 1.))),
        )
        .children(geometry.request.filter(|at| *at < 1.).map(tick))
        .children(geometry.limit.filter(|at| *at < 1.).map(tick))
}

/// The points of a sparkline in a `width` x `height` box: oldest left, the newest at the right
/// edge, `ceiling` (or the largest value, if larger) at the top. One sample is a flat line.
pub fn sparkline_points(values: &[f32], ceiling: f32, width: f32, height: f32) -> Vec<(f32, f32)> {
    let top = values.iter().copied().fold(ceiling, f32::max);
    // A pixel of air at either edge, so the stroke is not cut.
    let (inset, span) = (1., (height - 2.).max(1.));
    let y = |value: f32| {
        let share = if top > 0. { (value / top).clamp(0., 1.) } else { 0. };
        inset + span * (1. - share)
    };
    match values {
        [] => Vec::new(),
        [only] => vec![(0., y(*only)), (width, y(*only))],
        _ => {
            let step = width / (values.len() - 1) as f32;
            values.iter().enumerate().map(|(at, value)| (at as f32 * step, y(*value))).collect()
        }
    }
}

/// The values of a history for one resource, as the sparkline wants them.
pub fn history_values(history: &[Sample], resource: Resource) -> Vec<f32> {
    history.iter().map(|sample| sample.usage.of(resource) as f32).collect()
}

/// One stroke on a canvas; nothing with fewer than two samples' worth of line.
pub fn sparkline(values: Vec<f32>, ceiling: f32, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let points = sparkline_points(&values, ceiling, width, height);
            let Some(((x, y), rest)) = points.split_first() else { return };
            let at = |x: f32, y: f32| point(bounds.origin.x + px(x), bounds.origin.y + px(y));
            let mut path = PathBuilder::stroke(px(1.25));
            path.move_to(at(*x, *y));
            for (x, y) in rest {
                path.line_to(at(*x, *y));
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(SPARKLINE_WIDTH))
    .h(px(SPARKLINE_HEIGHT))
    .flex_none()
}

// ---------------------------------------------------------------------------------------------
// Debug HUD
// ---------------------------------------------------------------------------------------------

fn short_bytes(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.),
    }
}

/// `pods team-a · ready · 4s old · 3 ms · 21.3 KiB · 2 subscribers`.
pub fn demand_line(stats: &DemandStats) -> String {
    let age = stats.age.map_or_else(|| "no answer".to_owned(), |age| format!("{}s old", age.as_secs()));
    let subscribers = match stats.subscribers {
        0 => "idle".to_owned(),
        1 => "1 subscriber".to_owned(),
        n => format!("{n} subscribers"),
    };
    format!(
        "{} · {} · {age} · {:.0} ms · {} · {subscribers}",
        stats.demand.label(),
        stats.state.name(),
        stats.last_request.as_secs_f64() * 1000.,
        short_bytes(stats.last_bytes),
    )
}

/// The HUD's summary (`12 req · 2.1 MiB · 3 demands`) and one line per demand.
pub fn hud_lines(stats: &MetricsStats) -> (String, Vec<String>) {
    let mut summary =
        format!("{} req · {} · {} demands", stats.requests, short_bytes(stats.bytes), stats.demands.len());
    if stats.errors > 0 {
        summary.push_str(&format!(" · {} errors", stats.errors));
    }
    if stats.budget_requests > 0 {
        summary.push_str(&format!(" · {} pod specs", stats.budget_requests));
    }
    let mut lines: Vec<String> = stats.demands.iter().map(demand_line).collect();
    lines.sort();
    (summary, lines)
}

#[cfg(test)]
mod tests {
    use kuboid_core::metrics::{Members, SeriesId};
    use kuboid_core::pages::{BudgetSource, LineKind};

    use super::*;

    const MI: u64 = 1 << 20;
    const GI: u64 = 1 << 30;
    const CORE: u64 = 1_000_000_000;

    fn ready() -> MetricsState {
        MetricsState::Ready { at: 100, window_ms: 15_000 }
    }

    fn stale(at: i64) -> MetricsState {
        MetricsState::Stale { at, error: None }
    }

    fn failed(message: &str) -> MetricsState {
        MetricsState::Error(ApiError::new(ApiErrorKind::Timeout, None, message))
    }

    fn names(names: &[&str]) -> HashSet<Arc<str>> {
        names.iter().map(|name| Arc::from(*name)).collect()
    }

    #[test]
    fn the_interval_is_read_in_milliseconds() {
        assert_eq!(parse_interval(None), None);
        assert_eq!(parse_interval(Some("")), None);
        assert_eq!(parse_interval(Some("soon")), None);
        assert_eq!(parse_interval(Some("0")), None);
        assert_eq!(parse_interval(Some(" 1000 ")), Some(Duration::from_secs(1)));
        assert_eq!(parse_interval(Some("5")), Some(Duration::from_millis(100)), "never a busy loop");
    }

    #[test]
    fn only_core_pods_and_nodes_get_metric_columns() {
        assert_eq!(table_kind(&TypeKey::new("", "v1", "pods")), Some(TableKind::Pods));
        assert_eq!(table_kind(&TypeKey::new("", "v1", "nodes")), Some(TableKind::Nodes));
        assert_eq!(table_kind(&TypeKey::new("metrics.k8s.io", "v1beta1", "pods")), None);
        assert_eq!(table_kind(&TypeKey::new("apps", "v1", "deployments")), None);
        assert_eq!((TableKind::Pods.column_width(), TableKind::Nodes.column_width()), (96., 120.));
    }

    #[test]
    fn a_table_asks_for_no_more_than_it_shows() {
        let namespace = |name: &str| MetricsDemand::NamespacePods(name.into());
        let demands =
            |scope: &StoreScope, selected: Option<&HashSet<Arc<str>>>| table_demands(TableKind::Pods, scope, selected);
        assert_eq!(demands(&StoreScope::All, None), [MetricsDemand::AllPods]);
        // A small selection: one request per namespace, in a stable order.
        assert_eq!(demands(&StoreScope::All, Some(&names(&["b", "a"]))), [namespace("a"), namespace("b")]);
        // Too many to ask one by one.
        let many: Vec<String> = (0..=MAX_NAMESPACE_DEMANDS).map(|i| format!("ns-{i}")).collect();
        let many: HashSet<Arc<str>> = many.iter().map(|name| Arc::from(name.as_str())).collect();
        assert_eq!(demands(&StoreScope::All, Some(&many)), [MetricsDemand::AllPods]);
        // A namespace-scoped store (the forbidden fallback) names its namespaces itself.
        assert_eq!(demands(&StoreScope::Namespace("team".into()), None), [namespace("team")]);
        let merged = StoreScope::Namespaces(vec![Arc::from("y"), Arc::from("x")].into());
        assert_eq!(demands(&merged, Some(&names(&["ignored"]))), [namespace("x"), namespace("y")]);
        // Nodes are never narrowed by the namespace selection.
        assert_eq!(table_demands(TableKind::Nodes, &StoreScope::All, Some(&names(&["a"]))), [MetricsDemand::AllNodes]);
    }

    #[test]
    fn the_columns_appear_with_the_first_answer_and_stay() {
        assert!(!columns_shown(false, &[(false, MetricsState::Loading)]), "not before an answer");
        assert!(!columns_shown(false, &[(false, MetricsState::Unknown)]));
        assert!(columns_shown(false, &[(true, ready())]));
        assert!(columns_shown(false, &[(false, ready())]));
        assert!(columns_shown(false, &[(true, stale(5))]), "kept while stale");
        assert!(columns_shown(false, &[(true, failed("boom"))]), "kept through an error after an answer");
        assert!(!columns_shown(false, &[(false, failed("boom"))]), "an API that never answered shows nothing");
        // Quiet when the API is absent or refused, even if it once answered.
        assert!(!columns_shown(true, &[(true, MetricsState::Forbidden)]));
        assert!(!columns_shown(true, &[(false, MetricsState::Unsupported)]));
        // One namespace of several is enough; a refused one does not hide the others.
        assert!(columns_shown(false, &[(false, MetricsState::Forbidden), (true, ready())]));
        // A changed selection whose demands are still loading keeps what was there.
        assert!(columns_shown(true, &[(false, MetricsState::Loading)]));
        assert!(columns_shown(true, &[(false, MetricsState::Forbidden), (false, MetricsState::Loading)]));
        assert!(!columns_shown(false, &[]));
    }

    #[test]
    fn values_are_formatted_for_cells() {
        assert_eq!(format_usage(Resource::Cpu, 850_000_000), "850m");
        assert_eq!(format_usage(Resource::Memory, 512 * MI), "512Mi");
        assert_eq!(percent_text(0.384), "38%");
        assert_eq!(percent_text(1.4), "140%");
        assert_eq!(percent_text(-1.), "0%");
    }

    #[test]
    fn a_pod_cell_measures_against_the_request_else_the_limit() {
        let budget =
            Budget { cpu_request: Some(CORE / 2), cpu_limit: Some(CORE), memory_request: None, memory_limit: Some(GI) };
        let cpu = pod_meter(Resource::Cpu, 250_000_000, Some(&budget));
        assert_eq!((cpu.text.as_str(), cpu.fraction, cpu.tone), ("250m", Some(0.5), Tone::Neutral));
        // Above the request is not a problem; near the limit is.
        assert_eq!(pod_meter(Resource::Cpu, 700_000_000, Some(&budget)).tone, Tone::Neutral);
        assert_eq!(pod_meter(Resource::Cpu, 950_000_000, Some(&budget)).tone, Tone::Warn);
        let memory = pod_meter(Resource::Memory, 800 * MI, Some(&budget));
        assert_eq!((memory.text.as_str(), memory.tone), ("800Mi", Tone::Warn));
        assert!(memory.fraction.is_some_and(|fraction| (fraction - 0.78125).abs() < 1e-4), "against the limit");
        assert_eq!(pod_meter(Resource::Memory, 950 * MI, Some(&budget)).tone, Tone::Bad);
        // No bar while the budget is unknown, or when the pod sets none.
        assert_eq!(pod_meter(Resource::Cpu, 1, None).fraction, None);
        assert_eq!(pod_meter(Resource::Cpu, 1, Some(&Budget::default())).fraction, None);
    }

    #[test]
    fn a_node_cell_carries_its_share_of_allocatable() {
        let node = NodeBudget {
            allocatable: Usage { cpu_nanos: 8 * CORE, memory_bytes: 32 * GI },
            capacity: Usage { cpu_nanos: 8 * CORE, memory_bytes: 34 * GI },
        };
        let cpu = node_meter(Resource::Cpu, 3_100_000_000, Some(&node));
        assert_eq!((cpu.text.as_str(), cpu.tone), ("3.1 / 39%", Tone::Neutral));
        assert_eq!(node_meter(Resource::Memory, 30 * GI, Some(&node)).tone, Tone::Bad);
        assert_eq!(node_meter(Resource::Memory, 25 * GI, Some(&node)).tone, Tone::Warn);
        let unknown = node_meter(Resource::Cpu, 3_100_000_000, None);
        assert_eq!((unknown.text.as_str(), unknown.fraction), ("3.1", None));
        assert_eq!(allocatable_text(Resource::Memory, 16 * GI, &node), "50% of 32Gi · capacity 34Gi");
        assert_eq!(allocatable_text(Resource::Cpu, 2 * CORE, &node), "25% of 8");
    }

    #[test]
    fn the_tooltip_names_usage_budget_and_sample() {
        let budget = Budget { cpu_request: Some(CORE / 2), cpu_limit: None, ..Budget::default() };
        let lines = meter_tooltip(
            TableKind::Pods,
            Resource::Cpu,
            Some(250_000_000),
            Some(&budget),
            None,
            Some((1_000, 15_000)),
            1_012,
        );
        assert_eq!(lines, ["CPU 250m", "Request 500m (50%)", "Limit not set", "Sampled 12s ago, averaged over 15s"]);
        let lines = meter_tooltip(TableKind::Pods, Resource::Memory, Some(MI), None, None, None, 0);
        assert_eq!(lines, ["Memory 1Mi", "Requests and limits are being read"]);
        let lines = meter_tooltip(TableKind::Pods, Resource::Memory, None, None, None, None, 0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Memory: no sample"));
        let node = NodeBudget {
            allocatable: Usage { cpu_nanos: 8 * CORE, memory_bytes: 32 * GI },
            capacity: Usage { cpu_nanos: 8 * CORE, memory_bytes: 32 * GI },
        };
        let lines = meter_tooltip(TableKind::Nodes, Resource::Cpu, Some(2 * CORE), None, Some(&node), Some((5, 0)), 5);
        assert_eq!(lines, ["CPU 2", "Allocatable 8 (25%)", "Capacity 8", "Sampled just now"]);
    }

    #[test]
    fn a_section_says_one_quiet_thing_per_state() {
        let text = |phase: &Phase| phase_text(phase, Some("The related list is not pods"), 220);
        let of = |states: &[MetricsState], reporting: bool| phase(false, states, reporting);

        assert_eq!(of(&[MetricsState::Unsupported], false), Phase::Unsupported);
        assert_eq!(text(&Phase::Unsupported).as_deref(), Some("This cluster does not serve metrics (metrics.k8s.io)."));
        assert_eq!(of(&[MetricsState::Forbidden], false), Phase::Forbidden);
        assert_eq!(text(&Phase::Forbidden).as_deref(), Some("You are not allowed to read metrics here."));
        for state in [MetricsState::Loading, MetricsState::Unknown] {
            assert_eq!(of(&[state], false), Phase::Loading);
        }
        assert_eq!(of(&[], false), Phase::Loading);
        assert_eq!(text(&Phase::Loading).as_deref(), Some("Loading metrics…"));
        let error = of(&[failed("the request timed out.")], false);
        assert_eq!(error, Phase::Failed("the request timed out.".into()));
        assert_eq!(text(&error).as_deref(), Some("Metrics are unavailable: the request timed out. Retrying."));
        assert_eq!(of(&[ready()], false), Phase::Empty);
        assert_eq!(text(&Phase::Empty).as_deref(), Some("No metrics reported yet."));
        assert_eq!(of(&[ready()], true), Phase::Values { stale: None });
        assert_eq!(text(&Phase::Values { stale: None }), None);
        let old = of(&[stale(100)], true);
        assert_eq!(old, Phase::Values { stale: Some(100) });
        assert_eq!(text(&old).as_deref(), Some("as of 2m ago"));

        // Several demands: values win, then loading, then an error, then the refusal.
        assert_eq!(of(&[MetricsState::Forbidden, ready()], true), Phase::Values { stale: None });
        assert_eq!(of(&[stale(10), stale(40)], true), Phase::Values { stale: Some(40) });
        assert_eq!(of(&[MetricsState::Forbidden, MetricsState::Loading], false), Phase::Loading);
        assert_eq!(of(&[MetricsState::Forbidden, failed("x")], false), Phase::Failed("x".into()));
        assert_eq!(of(&[MetricsState::Forbidden, MetricsState::Unsupported], false), Phase::Forbidden);
        // A definition problem is said whatever the states are.
        assert_eq!(phase(true, &[ready()], true), Phase::Problem);
        assert_eq!(text(&Phase::Problem).as_deref(), Some("The related list is not pods"));
        assert!(Phase::Values { stale: None }.has_lines() && !Phase::Empty.has_lines());
        assert_eq!((Phase::Values { stale: Some(1) }.name(), Phase::Failed(String::new()).name()), ("stale", "error"));
    }

    #[test]
    fn history_is_kept_for_the_lines_that_draw_it() {
        let line = |name: &str, sparkline: bool| MetricsLine {
            series: SeriesId::new(name),
            label: name.into(),
            kind: LineKind::Pod,
            link: None,
            members: Members::Pod(PodKey::new("ns", name)),
            budget: BudgetSource::None,
            sparkline,
        };
        let block = MetricsBlock {
            demands: Vec::new(),
            total: line("total", true),
            lines: vec![line("a", true), line("b", false)],
            hidden: 0,
            problem: None,
        };
        let series = series_of([&block]);
        assert_eq!(series.iter().map(|spec| &*spec.id.0).collect::<Vec<_>>(), ["total", "a"]);
        assert_eq!(series[1].members, Members::Pod(PodKey::new("ns", "a")));
    }

    #[test]
    fn budgets_are_named_briefly() {
        let budget = Budget { cpu_request: Some(CORE / 2), cpu_limit: Some(CORE), ..Budget::default() };
        assert_eq!(budget_text(Resource::Cpu, &budget), "req 500m · lim 1");
        assert_eq!(budget_text(Resource::Memory, &budget), "");
        let only_limit = Budget { memory_limit: Some(GI), ..Budget::default() };
        assert_eq!(budget_text(Resource::Memory, &only_limit), "lim 1Gi");
    }

    #[test]
    fn a_bar_is_as_long_as_the_largest_of_usage_request_and_limit() {
        assert_eq!(bar_geometry(5, None, None), None, "nothing to measure against");
        assert_eq!(bar_geometry(0, Some(0), Some(0)), None);
        let bar = bar_geometry(25, Some(50), Some(100)).expect("bar");
        assert_eq!((bar.fill, bar.request, bar.limit), (0.25, Some(0.5), Some(1.)));
        // Usage beyond the limit: the bar is full and the ticks move in.
        let over = bar_geometry(200, Some(50), Some(100)).expect("bar");
        assert_eq!((over.fill, over.request, over.limit), (1., Some(0.25), Some(0.5)));
        let node = bar_geometry(3, None, Some(8)).expect("bar");
        assert_eq!((node.fill, node.request, node.limit), (0.375, None, Some(1.)));
    }

    #[test]
    fn a_sparkline_fills_its_box() {
        assert!(sparkline_points(&[], 10., 80., 16.).is_empty());
        // One sample is a flat line across the box.
        assert_eq!(sparkline_points(&[5.], 10., 80., 16.), [(0., 8.), (80., 8.)]);
        let points = sparkline_points(&[0., 5., 10.], 10., 80., 16.);
        assert_eq!(points, [(0., 15.), (40., 8.), (80., 1.)]);
        // A value above the ceiling (usage over the limit) raises the scale instead of leaving.
        let points = sparkline_points(&[10., 20.], 10., 80., 16.);
        assert_eq!(points, [(0., 8.), (80., 1.)]);
        // Nothing but zeroes sits on the floor.
        assert_eq!(sparkline_points(&[0., 0.], 0., 80., 16.), [(0., 15.), (80., 15.)]);
        let history = [
            Sample { at: 1, usage: Usage { cpu_nanos: 3, memory_bytes: 7 }, reporting: 1 },
            Sample { at: 2, usage: Usage { cpu_nanos: 4, memory_bytes: 9 }, reporting: 1 },
        ];
        assert_eq!(history_values(&history, Resource::Cpu), [3., 4.]);
        assert_eq!(history_values(&history, Resource::Memory), [7., 9.]);
    }

    #[test]
    fn the_hud_has_a_line_per_demand() {
        let demand = |demand: MetricsDemand, state: MetricsState, subscribers: usize| DemandStats {
            demand,
            state,
            subscribers,
            requests: 3,
            last_bytes: 21_333,
            last_request: Duration::from_micros(3_350),
            last_decode: Duration::ZERO,
            interval: Duration::from_secs(15),
            age: Some(Duration::from_secs(4)),
            samples: 47,
        };
        let line = demand_line(&demand(MetricsDemand::NamespacePods("team-a".into()), ready(), 2));
        assert_eq!(line, "pods team-a · ready · 4s old · 3 ms · 20.8 KiB · 2 subscribers");
        let idle = DemandStats { age: None, ..demand(MetricsDemand::AllNodes, MetricsState::Forbidden, 0) };
        assert_eq!(demand_line(&idle), "nodes · forbidden · no answer · 3 ms · 20.8 KiB · idle");

        let stats = MetricsStats {
            requests: 12,
            bytes: 3 << 20,
            errors: 1,
            budget_requests: 40,
            demands: vec![demand(MetricsDemand::AllPods, ready(), 1), demand(MetricsDemand::AllNodes, ready(), 1)],
            ..MetricsStats::default()
        };
        let (summary, lines) = hud_lines(&stats);
        assert_eq!(summary, "12 req · 3.0 MiB · 2 demands · 1 errors · 40 pod specs");
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("nodes ·") && lines[1].starts_with("pods ·"), "in a stable order");
    }
}
