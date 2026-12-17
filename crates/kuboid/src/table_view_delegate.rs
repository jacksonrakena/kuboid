//! The delegate behind the resource table: which columns are shown, the computed view (row
//! indices into the shared store's `TableModel`), the selection (by uid) and cell rendering.
//!
//! Nothing here is O(rows) except [`Delegate::recompute`], which runs only when the store's
//! rows or columns, the `ViewSpec` or the shown columns changed, and [`Delegate::autosize`],
//! which fits the column widths to their content (see [`sizing`] for how it stays cheap and
//! when it runs). Cells are read straight from the model while rendering; the only per-cell cost
//! is an `Arc` bump for the text.
//!
//! Column widths: a column the user has not touched is as wide as its widest header or cell
//! over the whole filtered view, within `sizing::MIN_WIDTH..=sizing::MAX_WIDTH`. A width set by
//! dragging wins for that column and is remembered in the [`SavedView`]; double-clicking a
//! column's resize handle, or "Reset column widths" in the row menu, hands it back.
//!
//! Resource metrics: the pods and nodes tables get two virtual columns, `CPU` and `Memory`
//! (`@cpu`, `@memory`), filled while painting from a [`TableMetrics`] snapshot and never from
//! the row model. A poll therefore changes neither the store's generation nor a column width:
//! it is a repaint of the visible rows, and a recompute (cause `"metrics"`) only while the
//! table is sorted by one of the two. The columns have a fixed width and are left out of the
//! fitting above.

#[path = "column_sizing.rs"]
mod sizing;
pub(crate) use sizing::{MAX_WIDTH, MIN_WIDTH};

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Empty, Entity, EntityId, Font, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, TextRun, WeakEntity, Window, WindowTextSystem, div, font, px,
};
use gpui_component::button::Button;
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use gpui_component::table::{Column, TableDelegate, TableState};
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, Size, h_flex, v_flex};
use kuboid_core::dashboard::Tone;
use kuboid_core::format::{age_refresh_interval, format_age};
use kuboid_core::metrics::{MetricsDemand, PodKey, Resource};
use kuboid_core::model::{SortKey, TableModel, ViewSpec};
use kuboid_core::types::{Cell, ColumnDef, ColumnKind, ObjectRef, ResourceType, Row, TypeKey};

use self::sizing::{Face, Metrics, Mode, Pacer, Pick, Spec, Step, TextStyle};
use super::TableView;
use crate::components::{LinkClick as _, age_text, empty_state, loading_state, mono, now_unix, tone_badge, tooltip};
use crate::metrics::{Refreshed, TableKind, TableMetrics, resource_key, resource_title};
use crate::nav::{Disposition, Involved, Navigator, ObjectTab, Route, TableParams, involved_object};
use crate::session_state::ClusterSession;
use crate::stores::{ResourceStore, ui_stats};
use crate::theme::{cell_status_tone, ready_tone, tone_color};

/// Longest a visible age may go without being checked for a change of its text.
const MAX_TICK: Duration = Duration::from_secs(15);
const MIN_TICK: Duration = Duration::from_secs(1);
/// Rough advance of one character, to decide whether a cell is likely truncated before the
/// fonts have been measured.
const CHAR_WIDTH: f32 = 6.8;
/// Gap and icon of a header's sort arrow (`gap_1` and an extra-small icon).
const SORT_ARROW: f32 = 4. + 12.;
/// Left plus right padding of a badge (`px_1p5`).
const BADGE_PADDING: f32 = 12.;
/// The table's text is `text_sm`, a badge's `text_xs`, both relative to the theme's font size.
const TEXT_SCALE: f32 = 0.875;
const BADGE_SCALE: f32 = 0.75;

/// A sort that survives column changes: columns are named, not indexed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SortBy {
    Name,
    Namespace,
    Age,
    Column(Arc<str>),
    /// By current usage, which lives outside the row model (see [`TableMetrics`]).
    Metric(Resource),
}

impl SortBy {
    pub(super) fn of(key: SortKey, model: &TableModel) -> Option<Self> {
        Some(match key {
            SortKey::Name => SortBy::Name,
            SortKey::Namespace => SortBy::Namespace,
            SortKey::Age => SortBy::Age,
            SortKey::Column(at) => SortBy::Column(model.columns().get(at)?.name.clone()),
        })
    }

    fn resolve(&self, model: &TableModel) -> Option<SortKey> {
        match self {
            SortBy::Name => Some(SortKey::Name),
            SortBy::Namespace => Some(SortKey::Namespace),
            SortBy::Age => Some(SortKey::Age),
            SortBy::Column(name) => model.column_index(name).map(SortKey::Column),
            // Not a key of the model: the view is sorted with `compute_view_by` instead.
            SortBy::Metric(_) => None,
        }
    }
}

/// What survives a table pane being rebuilt (back/forward) within one session.
#[derive(Clone, Debug, Default)]
pub(super) struct SavedView {
    pub search: String,
    pub search_cells: bool,
    pub wide: bool,
    pub sort: Option<(SortBy, bool)>,
    pub selected: Option<Arc<str>>,
    pub scroll: Option<gpui::Point<Pixels>>,
    /// User-resized column widths by column key. Columns not in here size themselves.
    pub widths: HashMap<SharedString, Pixels>,
}

/// Per-type [`SavedView`]s by owner (a tab): what one owner saved, another never sees.
pub(super) struct ViewCache<K> {
    views: HashMap<K, HashMap<TypeKey, SavedView>>,
}

impl<K> Default for ViewCache<K> {
    fn default() -> Self {
        Self { views: HashMap::new() }
    }
}

impl<K: Eq + std::hash::Hash> ViewCache<K> {
    /// `None` when this table has not been shown by `owner` yet.
    pub(super) fn get(&self, owner: &K, ty: &TypeKey) -> Option<&SavedView> {
        self.views.get(owner)?.get(ty)
    }

    pub(super) fn put(&mut self, owner: K, ty: TypeKey, view: SavedView) {
        self.views.entry(owner).or_default().insert(ty, view);
    }

    /// Everything `owner` saved, in no particular order.
    pub(super) fn of(&self, owner: &K) -> impl Iterator<Item = (&TypeKey, &SavedView)> {
        self.views.get(owner).into_iter().flatten()
    }

    /// The owner is gone (its tab closed, or switched to another cluster).
    pub(super) fn forget(&mut self, owner: &K) {
        self.views.remove(owner);
    }
}

impl SavedView {
    /// How a table starts out the first time it is shown: events read best newest first,
    /// everything else in namespace, name order.
    pub(super) fn initial(ty: &ResourceType) -> Self {
        Self { sort: is_events(ty).then(|| (SortBy::Column("Last Seen".into()), false)), ..Self::default() }
    }
}

/// Columns the server prints only in wide output (`priority != 0`) that this table shows
/// anyway: a pod's node is what most visits to the pods table are about.
fn shown_by_default(ty: &TypeKey, def: &ColumnDef) -> bool {
    def.priority == 0 || (ty.group.is_empty() && &*ty.plural == "pods" && def.name.eq_ignore_ascii_case("node"))
}

fn is_events(ty: &ResourceType) -> bool {
    &*ty.key.plural == "events" && (ty.key.group.is_empty() || &*ty.key.group == "events.k8s.io")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Namespace,
    /// `metadata.name` / `metadata.creationTimestamp`: only before the server's columns arrive.
    RowName,
    Created,
    /// Index into the model's columns.
    Cell(usize),
    /// Current usage, from the metrics snapshot.
    Metric(Resource),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Namespace,
    /// Opens the row's object on click.
    Link,
    Status,
    Ready,
    EventType,
    Text,
    /// A usage value over a thin bar.
    Metric,
}

impl Style {
    /// The font a text cell of this style is drawn in.
    fn face(self) -> Face {
        if self == Style::Link { Face::Mono } else { Face::Ui }
    }
}

/// The fonts the table draws with, measured: what [`sizing`] needs, and what is needed to
/// shape a string for real.
struct Fonts {
    /// `(font family, mono family, font size)` these were measured for.
    key: (SharedString, SharedString, Pixels),
    metrics: Metrics,
    ui: Font,
    mono: Font,
    text_size: Pixels,
    badge_size: Pixels,
}

impl Fonts {
    fn key(cx: &App) -> (SharedString, SharedString, Pixels) {
        let theme = cx.theme();
        (theme.font_family.clone(), theme.mono_font_family.clone(), theme.font_size)
    }

    fn new(cx: &App) -> Self {
        let key = Self::key(cx);
        let ui = font(key.0.clone());
        // Names are drawn in the mono family at medium weight (`Style::Link`).
        let mono = Font { weight: FontWeight::MEDIUM, ..font(key.1.clone()) };
        let (text_size, badge_size) = (key.2 * TEXT_SCALE, key.2 * BADGE_SCALE);
        let system = cx.text_system();
        let advances = |font: &Font, size: Pixels| {
            let id = system.resolve_font(font);
            let em = f32::from(size);
            sizing::Advances::new(
                |ch| system.advance(id, size, ch).map_or(em * 0.6, |advance| f32::from(advance.width)),
                em,
            )
        };
        // The pane draws the table with `DataTable::small()`.
        let padding = Size::Small.table_cell_padding();
        let metrics = Metrics {
            ui: advances(&ui, text_size),
            mono: advances(&mono, text_size),
            badge: advances(&ui, badge_size),
            cell_padding: f32::from(padding.left + padding.right),
            badge_padding: BADGE_PADDING,
            sort_reserve: SORT_ARROW,
        };
        Self { key, metrics, ui, mono, text_size, badge_size }
    }

    /// Shapes `text` as the table would draw it and returns its width.
    fn measure(&self, shaper: &WindowTextSystem, face: Face, text: &str) -> f32 {
        let (font, size) = match face {
            Face::Ui => (&self.ui, self.text_size),
            Face::Mono => (&self.mono, self.text_size),
            Face::Badge => (&self.ui, self.badge_size),
        };
        let run = TextRun {
            len: text.len(),
            font: font.clone(),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        f32::from(shaper.shape_line(SharedString::from(text.to_owned()), size, &[run], None).width())
    }
}

struct Col {
    source: Source,
    style: Style,
    sort: SortBy,
    column: Column,
    right: bool,
    description: SharedString,
}

impl Col {
    /// What to fit the column's width to; `None` for a column that is not fitted (a metric
    /// column: its values change with every poll and must not move the table).
    fn spec(&self) -> Option<Spec> {
        Some(Spec {
            pick: match self.source {
                Source::Namespace => Pick::Namespace,
                Source::RowName => Pick::Name,
                Source::Created => Pick::Created,
                Source::Cell(at) => Pick::Cell(at),
                Source::Metric(_) => return None,
            },
            text: match self.style {
                Style::Link => TextStyle::Mono,
                Style::Status => TextStyle::Badge,
                Style::EventType => TextStyle::WarningBadge,
                Style::Namespace | Style::Ready | Style::Text | Style::Metric => TextStyle::Plain,
            },
        })
    }

    fn is_metric(&self) -> bool {
        matches!(self.source, Source::Metric(_))
    }
}

/// A `CPU` or `Memory` column: fixed width unless the user dragged it.
fn metric_col(resource: Resource, kind: TableKind, widths: &HashMap<SharedString, Pixels>) -> Col {
    let key = SharedString::from(resource_key(resource));
    let width = widths.get(&key).copied().unwrap_or_else(|| px(kind.column_width()));
    let what = match (resource, kind) {
        (Resource::Cpu, TableKind::Pods) => "CPU in use, in cores, against the pod's request (else its limit)",
        (Resource::Memory, TableKind::Pods) => "Memory in use against the pod's request (else its limit)",
        (Resource::Cpu, TableKind::Nodes) => "CPU in use, in cores, and its share of what the node can allocate",
        (Resource::Memory, TableKind::Nodes) => "Memory in use and its share of what the node can allocate",
    };
    Col {
        source: Source::Metric(resource),
        style: Style::Metric,
        sort: SortBy::Metric(resource),
        column: Column::new(key, resource_title(resource)).width(width).min_width(px(40.)).text_right(),
        right: true,
        description: SharedString::from(format!("{what}. From metrics.k8s.io; click to sort by usage.")),
    }
}

/// Where the metric columns go: before the first `Age` column, else at the end.
fn metric_position(cols: &[Col]) -> usize {
    cols.iter()
        .position(|col| col.sort == SortBy::Age || col.column.name.eq_ignore_ascii_case("age"))
        .unwrap_or(cols.len())
}

fn insert_metric_columns(cols: &mut Vec<Col>, kind: TableKind, widths: &HashMap<SharedString, Pixels>) {
    let at = metric_position(cols);
    cols.splice(at..at, [Resource::Cpu, Resource::Memory].map(|resource| metric_col(resource, kind, widths)));
}

/// The columns [`Delegate::autosize`] fits: not the ones the user sized, not the metric ones.
fn autosized(cols: &[Col], widths: &HashMap<SharedString, Pixels>) -> Vec<usize> {
    (0..cols.len()).filter(|&at| !cols[at].is_metric() && !widths.contains_key(&cols[at].column.key)).collect()
}

/// What a change of the metrics means for the view: `(the columns must be rebuilt, the view
/// must be sorted again)`. Anything else is a repaint.
fn metrics_effect(refreshed: Refreshed, sort: Option<&(SortBy, bool)>) -> (bool, bool) {
    let by_metric = matches!(sort, Some((SortBy::Metric(_), _)));
    (refreshed.columns, by_metric && (refreshed.data || refreshed.columns))
}

/// Header click: ascending, then descending, then back to the default order. A metric column
/// starts with the largest first, which is what one looks for.
fn next_sort(current: Option<&(SortBy, bool)>, column: &SortBy) -> Option<(SortBy, bool)> {
    let first = matches!(column, SortBy::Metric(_));
    match current {
        Some((by, descending)) if by == column && *descending == first => Some((column.clone(), !first)),
        Some((by, _)) if by == column => None,
        _ => Some((column.clone(), first)),
    }
}

/// What the pane should ask the engine for, for the rows on screen.
#[derive(Default)]
pub(super) struct BudgetWants {
    pub pods: Vec<PodKey>,
    pub nodes: Vec<Arc<str>>,
}

/// Result of a recompute, applied to the `TableState` by [`sync`].
pub(super) struct Outcome {
    columns: bool,
    selected: Option<usize>,
}

pub(super) struct Delegate {
    session: Entity<ClusterSession>,
    nav: Navigator,
    pane: WeakEntity<TableView>,
    store: Entity<ResourceStore>,
    ty: ResourceType,
    is_events: bool,
    spec: ViewSpec,
    sort: Option<(SortBy, bool)>,
    wide: bool,
    hide_namespace: bool,
    /// Store indices of the visible rows in display order; valid for `seen`.
    view: Vec<u32>,
    cols: Vec<Col>,
    /// Widths the user set by dragging, by column key: these columns are left alone.
    widths: HashMap<SharedString, Pixels>,
    /// The last automatic width of every other column, so that a rebuilt column list (wide
    /// mode, a hidden namespace column) starts from where it was.
    auto: HashMap<SharedString, f32>,
    fonts: Option<Rc<Fonts>>,
    pacer: Pacer,
    /// The columns have been fitted to rows at least once.
    sized: bool,
    /// The store was still listing at the last [`Delegate::autosize`].
    was_listing: bool,
    /// A timer is waiting to call [`sync`] for a held-back re-fit.
    autosize_scheduled: bool,
    /// The set of rows in the view changed for good (namespaces, a cleared search, what the
    /// search looks at), not merely its order.
    rows_dirty: bool,
    /// The search text changed: the rows it matches change with every keystroke.
    search_dirty: bool,
    selected: Option<Arc<str>>,
    /// `(store, rows generation, columns generation)` the view was computed against.
    seen: Option<(EntityId, u64, u64)>,
    spec_dirty: bool,
    cols_dirty: bool,
    /// The clock ages are rendered against; advanced by [`Delegate::tick`].
    now: i64,
    last_recompute: Option<Duration>,
    /// Recomputes so far, and what made the last one necessary (self-test).
    recomputes: (u32, &'static str),
    /// Usage of the rows, for the pods and nodes tables.
    metrics: Option<TableMetrics>,
    /// The metric columns appeared or went away: rebuild the columns, fit nothing.
    metric_cols_dirty: bool,
    /// The table is sorted by a metric and the samples changed.
    metrics_dirty: bool,
    /// Recomputes whose only cause was a poll (self-test).
    metric_recomputes: u32,
}

impl Delegate {
    pub(super) fn new(
        session: Entity<ClusterSession>,
        nav: Navigator,
        pane: WeakEntity<TableView>,
        store: Entity<ResourceStore>,
        ty: ResourceType,
        saved: SavedView,
        metrics: Option<TableMetrics>,
    ) -> Self {
        let is_events = is_events(&ty);
        Self {
            session,
            nav,
            pane,
            store,
            ty,
            is_events,
            spec: ViewSpec { text: saved.search, search_cells: saved.search_cells, namespaces: None, sort: None },
            sort: saved.sort,
            wide: saved.wide,
            hide_namespace: false,
            view: Vec::new(),
            cols: Vec::new(),
            widths: saved.widths,
            auto: HashMap::new(),
            fonts: None,
            pacer: Pacer::default(),
            sized: false,
            was_listing: false,
            autosize_scheduled: false,
            rows_dirty: false,
            search_dirty: false,
            selected: saved.selected,
            seen: None,
            spec_dirty: true,
            cols_dirty: true,
            now: now_unix(),
            last_recompute: None,
            recomputes: (0, ""),
            metrics,
            metric_cols_dirty: false,
            metrics_dirty: false,
            metric_recomputes: 0,
        }
    }

    // ----- metrics -----

    /// Whether the `CPU` and `Memory` columns are shown.
    pub(super) fn metric_columns_shown(&self) -> bool {
        self.metrics.as_ref().is_some_and(TableMetrics::shown)
    }

    pub(super) fn metric_recomputes(&self) -> u32 {
        self.metric_recomputes
    }

    fn note_metrics(&mut self, refreshed: Refreshed) -> bool {
        let (columns, resort) = metrics_effect(refreshed, self.sort.as_ref());
        self.metric_cols_dirty |= columns;
        self.metrics_dirty |= resort;
        columns || resort
    }

    /// The pane's lease reported new answers. Returns whether the view has to be brought up
    /// to date (`sync`); otherwise the change is a repaint of the visible rows and nothing
    /// else: no recompute, no fitting, no selection change.
    pub(super) fn metrics_changed(&mut self) -> bool {
        let Some(metrics) = &mut self.metrics else { return false };
        let refreshed = metrics.refresh();
        self.note_metrics(refreshed)
    }

    /// The table shows other namespaces now: other demands answer its rows.
    pub(super) fn set_metric_demands(&mut self, demands: Vec<MetricsDemand>) -> bool {
        let Some(metrics) = &mut self.metrics else { return false };
        let refreshed = metrics.set_demands(demands);
        self.note_metrics(refreshed)
    }

    /// The metric the view is sorted by, while its column is shown.
    fn sort_metric(&self) -> Option<(Resource, bool, &TableMetrics)> {
        let metrics = self.metrics.as_ref().filter(|metrics| metrics.shown())?;
        match &self.sort {
            Some((SortBy::Metric(resource), descending)) => Some((*resource, *descending, metrics)),
            _ => None,
        }
    }

    /// The rows of `rows` (view indices) whose requests and limits, or allocatable, are not
    /// known yet.
    pub(super) fn budget_wants(&self, rows: Range<usize>, cx: &App) -> BudgetWants {
        let mut wants = BudgetWants::default();
        let Some(metrics) = self.metrics.as_ref().filter(|metrics| metrics.shown()) else { return wants };
        let model = self.store.read(cx).model();
        let rows = rows.start.min(self.view.len())..rows.end.min(self.view.len());
        for row in self.view[rows].iter().filter_map(|&at| model.row(at as usize)) {
            match metrics.kind() {
                TableKind::Pods if metrics.pod_budget(row).is_none() => {
                    wants.pods.extend(crate::metrics::pod_key(row));
                }
                TableKind::Nodes if metrics.node_budget(row, cx).is_none() => wants.nodes.push(row.name.clone()),
                _ => {}
            }
        }
        wants
    }

    /// `(name, CPU text, Memory text)` of the first rows of the view (self-test).
    pub(super) fn metric_cells(&self, limit: usize, cx: &App) -> Vec<(Arc<str>, String, String)> {
        let Some(metrics) = self.metrics.as_ref().filter(|metrics| metrics.shown()) else { return Vec::new() };
        let text = |row: &Row, resource| metrics.meter(row, resource, cx).map(|meter| meter.text).unwrap_or_default();
        (0..limit)
            .map_while(|row_ix| self.row(row_ix, cx))
            .map(|row| (row.name.clone(), text(row, Resource::Cpu), text(row, Resource::Memory)))
            .collect()
    }

    /// Sorts by the column with this header, as its header's click does (self-test).
    /// An empty name goes back to the default order.
    pub(super) fn sort_by_column(&mut self, name: &str, descending: bool) -> bool {
        if name.is_empty() {
            self.set_sort(None);
            return true;
        }
        let Some(sort) = self.column_index(name).map(|at| self.cols[at].sort.clone()) else { return false };
        self.set_sort(Some((sort, descending)));
        true
    }

    /// The lines of a metric cell's tooltip, made when it is shown.
    fn metric_tooltip(&self, uid: &str, resource: Resource, cx: &App) -> Vec<String> {
        let row = self.store.read(cx).model().find(uid);
        match (&self.metrics, row) {
            (Some(metrics), Some(row)) => metrics.tooltip(row, resource, now_unix(), cx),
            _ => Vec::new(),
        }
    }

    // ----- state read by the pane -----

    pub(super) fn visible(&self) -> usize {
        self.view.len()
    }

    pub(super) fn text(&self) -> &str {
        &self.spec.text
    }

    pub(super) fn search_cells(&self) -> bool {
        self.spec.search_cells
    }

    pub(super) fn wide(&self) -> bool {
        self.wide
    }

    pub(super) fn recomputes(&self) -> (u32, &'static str) {
        self.recomputes
    }

    pub(super) fn last_recompute(&self) -> Option<Duration> {
        self.last_recompute
    }

    /// The columns as shown (self-test). The header's needed width is known once the columns
    /// have been fitted.
    pub(super) fn column_widths(&self, cx: &App) -> Vec<crate::selftest::ColumnWidth> {
        let shaper = WindowTextSystem::new(cx.text_system().clone());
        let header = |name: &str| {
            self.fonts.as_ref().map_or(0., |fonts| {
                fonts.measure(&shaper, Face::Ui, name) + fonts.metrics.sort_reserve + fonts.metrics.cell_padding
            })
        };
        self.cols
            .iter()
            .map(|col| crate::selftest::ColumnWidth {
                name: col.column.name.to_string(),
                width: f32::from(col.column.width),
                user: self.widths.contains_key(&col.column.key),
                header: header(&col.column.name),
            })
            .collect()
    }

    /// Index of the column with this header (self-test).
    pub(super) fn column_index(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|col| &*col.column.name == name)
    }

    pub(super) fn saved(&self, scroll: Option<gpui::Point<Pixels>>) -> SavedView {
        SavedView {
            search: self.spec.text.clone(),
            search_cells: self.spec.search_cells,
            wide: self.wide,
            sort: self.sort.clone(),
            selected: self.selected.clone(),
            scroll,
            widths: self.widths.clone(),
        }
    }

    /// True when the store's rows or columns moved on since the view was computed, i.e. the
    /// view's indices may point at the wrong rows and must be recomputed before the next paint.
    pub(super) fn model_changed(&self, cx: &App) -> bool {
        self.seen != Some(self.model_key(cx))
    }

    fn model_key(&self, cx: &App) -> (EntityId, u64, u64) {
        let model = self.store.read(cx).model();
        (self.store.entity_id(), model.generation(), model.columns_generation())
    }

    // ----- mutations (each only marks what is stale; `sync` does the work) -----

    pub(super) fn set_text(&mut self, text: &str) {
        if self.spec.text != text {
            self.spec.text = text.to_owned();
            self.spec_dirty = true;
            // Clearing the search is one deliberate step back to the whole table; anything
            // else is typing, which must not move the columns at every key.
            match text.trim().is_empty() {
                true => self.rows_dirty = true,
                false => self.search_dirty = true,
            }
        }
    }

    pub(super) fn set_search_cells(&mut self, on: bool) {
        let changed = self.spec.search_cells != on;
        self.spec_dirty |= changed;
        self.rows_dirty |= changed && !self.spec.text.trim().is_empty();
        self.spec.search_cells = on;
    }

    pub(super) fn set_wide(&mut self, wide: bool) {
        self.cols_dirty |= self.wide != wide;
        self.wide = wide;
    }

    pub(super) fn set_sort(&mut self, sort: Option<(SortBy, bool)>) {
        self.spec_dirty |= self.sort != sort;
        self.sort = sort;
    }

    /// `namespaces` is the local filter; `hide_column` drops the Namespace column (exactly one
    /// namespace is shown, so it would repeat one value).
    pub(super) fn set_namespaces(&mut self, namespaces: Option<Arc<HashSet<Arc<str>>>>, hide_column: bool) {
        let same = match (&self.spec.namespaces, &namespaces) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
            _ => false,
        };
        if !same {
            self.spec.namespaces = namespaces;
            self.spec_dirty = true;
            self.rows_dirty = true;
        }
        self.cols_dirty |= self.hide_namespace != hide_column;
        self.hide_namespace = hide_column;
    }

    pub(super) fn set_store(&mut self, store: Entity<ResourceStore>) {
        self.store = store;
    }

    /// Name of the row at `row_ix` of the current view (self-test).
    pub(super) fn row_name(&self, row_ix: usize, cx: &App) -> Option<Arc<str>> {
        self.row(row_ix, cx).map(|row| row.name.clone())
    }

    /// The user selected the row at `row_ix` of the current view.
    pub(super) fn select_index(&mut self, row_ix: usize, cx: &App) {
        if let Some(row) = self.row(row_ix, cx) {
            self.selected = Some(row.uid.clone());
        }
    }

    /// The table reported new column widths: the user dragged a column, which from now on keeps
    /// that width. (A double-click fit reports the width [`Delegate::fit_column`] chose, which is
    /// already this column's and so changes nothing here.)
    pub(super) fn set_widths(&mut self, widths: &[Pixels]) {
        for (col, &width) in self.cols.iter_mut().zip(widths) {
            if (f32::from(col.column.width) - f32::from(width)).abs() >= 0.5 {
                col.column.width = width;
                self.widths.insert(col.column.key.clone(), width);
            }
        }
    }

    /// Hands every column the user resized back to automatic sizing.
    fn reset_widths(&mut self) {
        if !self.widths.is_empty() {
            self.widths.clear();
            self.cols_dirty = true;
        }
    }

    /// Header click: see [`next_sort`].
    fn cycle_sort(&mut self, col_ix: usize) {
        let Some(col) = self.cols.get(col_ix) else { return };
        let next = next_sort(self.sort.as_ref(), &col.sort);
        self.set_sort(next);
    }

    // ----- view -----

    /// Brings columns, view and selection up to date. `None` when nothing was stale.
    fn recompute(&mut self, cx: &App) -> Option<Outcome> {
        let model = self.store.read(cx).model();
        let key = (self.store.entity_id(), model.generation(), model.columns_generation());
        // The server's columns (or which of them are shown) changed, as opposed to the metric
        // columns arriving: only the former is a reason to fit the widths again.
        let layout = self.cols_dirty || self.seen.is_none_or(|seen| (seen.0, seen.2) != (key.0, key.2));
        let columns = layout || self.metric_cols_dirty;
        let rows_moved = self.seen != Some(key);
        if !columns && !self.spec_dirty && !self.metrics_dirty && !rows_moved {
            return None;
        }
        if columns {
            self.cols = self.build_columns(model);
        }
        self.spec.sort = self.sort.as_ref().and_then(|(by, descending)| Some((by.resolve(model)?, *descending)));

        let started = Instant::now();
        let view = match self.sort_metric() {
            // Absolute usage; rows without a sample come last in both directions.
            Some((resource, descending, metrics)) => {
                model.compute_view_by(&self.spec, &|row| metrics.usage(row, resource), descending)
            }
            None => model.compute_view(&self.spec),
        };
        self.view = view;
        self.last_recompute = Some(started.elapsed());
        ui_stats::count_view_recompute();
        let cause = if columns {
            "columns"
        } else if self.spec_dirty {
            "search, sort or namespaces"
        } else if rows_moved {
            "rows"
        } else {
            self.metric_recomputes += 1;
            "metrics"
        };
        self.recomputes = (self.recomputes.0 + 1, cause);
        (self.metric_cols_dirty, self.metrics_dirty) = (false, false);
        // What this means for the column widths: a different set of rows or columns is fitted
        // exactly, rows that merely came and went can only widen, a new order changes nothing.
        // Typing in the search box widens at once and fits when the text has rested.
        if layout || self.rows_dirty || !self.sized {
            self.pacer.request(Mode::Fit);
        } else if self.search_dirty {
            self.pacer.request_after_typing(Instant::now());
        } else if self.seen.is_none_or(|seen| (seen.0, seen.1) != (key.0, key.1)) {
            self.pacer.request(Mode::Grow);
        }
        (self.seen, self.spec_dirty, self.cols_dirty, self.rows_dirty) = (Some(key), false, false, false);
        self.search_dirty = false;

        let at = self.selected.as_ref().and_then(|uid| model.index_of(uid));
        // A row that is merely filtered out stays selected for when it comes back; one that is
        // gone from a fully listed store is forgotten.
        if at.is_none() && model.has_loaded() && !model.is_loading() {
            self.selected = None;
        }
        let selected = at.and_then(|at| self.view.iter().position(|&index| index as usize == at));
        Some(Outcome { columns, selected })
    }

    fn build_columns(&self, model: &TableModel) -> Vec<Col> {
        let defs = model.columns();
        let mut cols = Vec::with_capacity(defs.len() + 1);
        if self.ty.namespaced && !self.hide_namespace {
            cols.push(self.col(
                "@namespace",
                "Namespace",
                Source::Namespace,
                Style::Namespace,
                SortBy::Namespace,
                None,
            ));
        }
        if defs.is_empty() {
            cols.push(self.col("@name", "Name", Source::RowName, Style::Link, SortBy::Name, None));
            cols.push(self.col("@age", "Age", Source::Created, Style::Text, SortBy::Age, None));
        }
        let name_at = defs
            .iter()
            .position(|def| &*def.format == "name")
            .or_else(|| defs.iter().position(|def| def.name.eq_ignore_ascii_case("name")));
        for (at, def) in defs.iter().enumerate() {
            if !self.wide && !shown_by_default(&self.ty.key, def) {
                continue;
            }
            let header = |name: &str| def.name.eq_ignore_ascii_case(name);
            let (style, sort) = if Some(at) == name_at {
                (Style::Link, SortBy::Name)
            } else if def.kind != ColumnKind::Text {
                (Style::Text, SortBy::Column(def.name.clone()))
            } else {
                let style = if header("status") || header("phase") {
                    Style::Status
                } else if header("ready") {
                    Style::Ready
                } else if self.is_events && header("type") {
                    Style::EventType
                } else if self.is_events && header("object") {
                    Style::Link
                } else {
                    Style::Text
                };
                (style, SortBy::Column(def.name.clone()))
            };
            // Header names are unique in practice; the index keeps keys unique regardless.
            let key = if defs[..at].iter().any(|d| d.name == def.name) {
                format!("{}#{at}", def.name)
            } else {
                def.name.to_string()
            };
            cols.push(self.col(&key, &def.name, Source::Cell(at), style, sort, Some(def)));
        }
        if let Some(metrics) = self.metrics.as_ref().filter(|metrics| metrics.shown()) {
            insert_metric_columns(&mut cols, metrics.kind(), &self.widths);
        }
        cols
    }

    fn col(&self, key: &str, name: &str, source: Source, style: Style, sort: SortBy, def: Option<&ColumnDef>) -> Col {
        let key = SharedString::from(key.to_owned());
        let kind = def.map_or(ColumnKind::Text, |def| def.kind);
        let right = matches!(kind, ColumnKind::Integer | ColumnKind::Number);
        // The user's width, else the last automatic one, else a guess until rows arrive.
        let width = (self.widths.get(&key).copied())
            .or_else(|| self.auto.get(&key).map(|width| px(*width)))
            .unwrap_or_else(|| px(default_width(name, kind)));
        let column = Column::new(key, SharedString::from(name.to_owned())).width(width).min_width(px(40.));
        Col {
            source,
            style,
            sort,
            column: if right { column.text_right() } else { column },
            right,
            description: def.map_or_else(SharedString::default, |def| SharedString::from(def.description.clone())),
        }
    }

    fn row<'a>(&self, row_ix: usize, cx: &'a App) -> Option<&'a Row> {
        let at = *self.view.get(row_ix)?;
        self.store.read(cx).model().row(at as usize)
    }

    // ----- column widths -----

    /// The table's fonts, measured once and again when the theme's fonts change.
    fn fonts(&mut self, cx: &App) -> Rc<Fonts> {
        match &self.fonts {
            Some(fonts) if fonts.key == Fonts::key(cx) => fonts.clone(),
            _ => {
                let fonts = Rc::new(Fonts::new(cx));
                self.fonts = Some(fonts.clone());
                fonts
            }
        }
    }

    /// The widths that fit columns `which` (indices into `cols`) to the whole view. One pass
    /// over the view's rows, then a handful of strings shaped per column.
    fn fit(&self, which: &[usize], fonts: &Fonts, cx: &App) -> Vec<f32> {
        let model = self.store.read(cx).model();
        let rows = model.rows();
        let specs: Vec<Spec> = which.iter().filter_map(|&at| self.cols[at].spec()).collect();
        debug_assert_eq!(specs.len(), which.len(), "a metric column is never fitted");
        let found = sizing::scan(self.view.iter().filter_map(|&at| rows.get(at as usize)), &specs, &fonts.metrics);
        // A shaper of our own: the window's is only reachable while it paints.
        let shaper = WindowTextSystem::new(cx.text_system().clone());
        let mut measure = |face: Face, text: &str| fonts.measure(&shaper, face, text);
        found
            .iter()
            .zip(&specs)
            .zip(which)
            .map(|((widest, spec), &at)| {
                let header = measure(Face::Ui, &self.cols[at].column.name);
                sizing::resolve(widest, *spec, header, &fonts.metrics, self.now, &mut measure)
            })
            .collect()
    }

    /// Fits the automatic columns when a re-fit is due. Returns whether a width changed (the
    /// table must re-read its columns) and, when a re-fit is being held back, how long until
    /// [`sync`] should be called again.
    ///
    /// The view must be current (`recompute` first).
    fn autosize(&mut self, cx: &App) -> (bool, Option<Duration>) {
        let model = self.store.read(cx).model();
        let listing = model.is_loading() || !model.has_loaded();
        // The list is complete: the one moment rows alone may narrow a column.
        if self.was_listing && !listing {
            self.pacer.request(Mode::Fit);
        }
        self.was_listing = listing;
        // Nothing to fit to: keep the widths as they are rather than collapse to the headers.
        if self.view.is_empty() {
            self.pacer.cancel();
            return (false, None);
        }
        let mode = match self.pacer.poll(Instant::now(), cx.has_active_drag()) {
            Step::Idle => return (false, None),
            Step::Wait(wait) => return (false, Some(wait)),
            Step::Run(mode) => mode,
        };

        let started = Instant::now();
        // The fit that follows typing is still to come.
        let again = self.pacer.wake(started);
        let fonts = self.fonts(cx);
        let which = autosized(&self.cols, &self.widths);
        let fitted = self.fit(&which, &fonts, cx);
        let mut changed = false;
        for (at, fitted) in which.into_iter().zip(fitted) {
            let col = &mut self.cols[at];
            let current = f32::from(col.column.width);
            // The first fit replaces a guess, which is not a width to hold on to.
            let width = match self.auto.contains_key(&col.column.key) {
                true => sizing::merged(current, fitted, mode),
                false => fitted,
            };
            self.auto.insert(col.column.key.clone(), width);
            if (width - current).abs() >= 0.5 {
                col.column.width = px(width);
                changed = true;
            }
        }
        self.sized = true;
        // Part of what keeping this view current costs (the store paces itself by it).
        let cost = started.elapsed();
        self.last_recompute = Some(self.last_recompute.unwrap_or_default() + cost);
        tracing::debug!(
            target: "kuboid::columns",
            rows = self.view.len(),
            ?mode,
            changed,
            micros = cost.as_micros() as u64,
            "fitted column widths"
        );
        (changed, again)
    }

    // ----- ages -----

    /// Advances the age clock. Returns whether any age text in `rows` changed (repaint) and
    /// how long until the next one can.
    pub(super) fn tick(&mut self, now: i64, rows: Range<usize>, cx: &App) -> (bool, Duration) {
        let model = self.store.read(cx).model();
        let previous = std::mem::replace(&mut self.now, now);
        let mut changed = false;
        let mut next = MAX_TICK;
        let rows = rows.start.min(self.view.len())..rows.end.min(self.view.len());
        for &at in &self.view[rows] {
            let Some(row) = model.row(at as usize) else { continue };
            for col in &self.cols {
                let time = match col.source {
                    Source::Created => row.created,
                    Source::Cell(column) => match row.cells.get(column) {
                        Some(Cell::Time(time)) => Some(*time),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(time) = time {
                    changed |= format_age(now, time) != format_age(previous, time);
                    next = next.min(age_refresh_interval(now.saturating_sub(time)));
                }
            }
        }
        (changed, next.max(MIN_TICK))
    }

    // ----- opening -----

    fn object_ref(&self, row: &Row) -> ObjectRef {
        ObjectRef { ty: self.ty.key.clone(), namespace: row.namespace.clone(), name: row.name.clone() }
    }

    /// What an event row's `Object` cell (`pod/api-7c9f`) refers to; `None` for other tables.
    fn involved(&self, row: &Row, cx: &App) -> Option<Involved> {
        if !self.is_events {
            return None;
        }
        let column = self.store.read(cx).model().column_index("Object")?;
        let cell = row.cells.get(column)?.as_text()?;
        Some(involved_object(self.session.read(cx).types(), cell, row.namespace.as_ref()))
    }

    /// Opens what `enter` opens: the row's object, or for an event the object it is about.
    /// When the event's kind is served by several API groups the event itself is asked which
    /// one it means, instead of guessing the first.
    fn open_row(&self, row: &Row, cx: &mut App) {
        let own = self.object_ref(row);
        match self.involved(row, cx) {
            Some(Involved::Object(target)) => self.nav.open_object(target, cx),
            Some(Involved::Ambiguous) => self.nav.open_involved(own, None, cx),
            Some(Involved::Unknown) | None => self.nav.open_object(own, cx),
        }
    }

    pub(super) fn open_index(&self, row_ix: usize, cx: &mut App) -> bool {
        let Some(row) = self.row(row_ix, cx).cloned() else { return false };
        self.open_row(&row, cx);
        true
    }

    /// A middle click on a row: what `enter` opens, in a new tab. The row is neither selected
    /// nor does the table take focus: the table only hears the left button.
    pub(super) fn open_index_in(&self, row_ix: usize, disposition: Disposition, cx: &mut App) -> bool {
        let Some(row) = self.row(row_ix, cx).cloned() else { return false };
        self.nav.redirected(disposition, cx, |cx| self.open_row(&row, cx));
        true
    }

    fn open_uid(&self, uid: &str, cx: &mut App) {
        if let Some(row) = self.store.read(cx).model().find(uid).cloned() {
            self.open_row(&row, cx);
        }
    }

    // ----- cells -----

    /// A usage value, right-aligned, over a 2 px bar of usage against the request (else the
    /// limit; a node: allocatable). A muted dash for a row without a sample; no bar while
    /// there is nothing known to measure against; dimmed while the values are old.
    fn render_metric(
        &self,
        resource: Resource,
        col_ix: usize,
        row: &Row,
        cx: &Context<TableState<Self>>,
    ) -> AnyElement {
        let theme = cx.theme();
        let Some(metrics) = &self.metrics else { return Empty.into_any_element() };
        let (table, uid) = (cx.weak_entity(), row.uid.clone());
        let frame = v_flex().id(("metric", col_ix)).size_full().justify_center().items_end().gap(px(2.)).tooltip(
            move |window, cx| {
                let lines = table
                    .upgrade()
                    .map(|table| table.read(cx).delegate().metric_tooltip(&uid, resource, cx))
                    .unwrap_or_default();
                Tooltip::element(move |_, _| {
                    v_flex()
                        .text_xs()
                        .children(lines.clone().into_iter().map(|line| div().child(SharedString::from(line))))
                })
                .build(window, cx)
            },
        );
        let Some(meter) = metrics.meter(row, resource, cx) else {
            return frame.child(div().text_color(theme.muted_foreground).child("–")).into_any_element();
        };
        let tone = if meter.tone == Tone::Neutral { Tone::Info } else { meter.tone };
        let bar = div().w_full().h(px(2.)).flex_none();
        let bar = match meter.fraction {
            Some(fraction) => bar.rounded(px(1.)).bg(theme.border).child(
                div().h_full().rounded(px(1.)).bg(tone_color(tone, cx)).w(gpui::relative(fraction.clamp(0., 1.))),
            ),
            None => bar,
        };
        frame
            .child(
                div()
                    .line_height(px(16.))
                    .when(metrics.stale(), |el| el.opacity(0.55))
                    .when(meter.tone != Tone::Neutral, |el| el.text_color(tone_color(meter.tone, cx)))
                    .child(SharedString::from(meter.text)),
            )
            .child(bar)
            .into_any_element()
    }

    fn render_cell(&self, col: &Col, col_ix: usize, row: &Row, cx: &Context<TableState<Self>>) -> AnyElement {
        let cell = match col.source {
            Source::Namespace => row.namespace.clone().map_or(Cell::Empty, Cell::Text),
            Source::RowName => Cell::Text(row.name.clone()),
            Source::Created => row.created.map_or(Cell::Empty, Cell::Time),
            Source::Cell(at) => row.cells.get(at).cloned().unwrap_or(Cell::Empty),
            Source::Metric(resource) => return self.render_metric(resource, col_ix, row, cx),
        };
        let theme = cx.theme();
        let frame = || h_flex().size_full().when(col.right, |el| el.justify_end());
        match (col.style, cell) {
            (_, Cell::Empty) => Empty.into_any_element(),
            (_, Cell::Time(time)) => frame()
                .child(age_text(("age", col_ix), Some(time), self.now).text_color(theme.muted_foreground))
                .into_any_element(),
            (_, Cell::Bool(value)) => frame()
                .child(tone_badge(
                    if value { "True" } else { "False" },
                    if value { Tone::Good } else { Tone::Neutral },
                    cx,
                ))
                .into_any_element(),
            (_, Cell::Int(n)) => frame().child(SharedString::from(n.to_string())).into_any_element(),
            (_, Cell::Num(n)) => frame().child(SharedString::from(n.to_string())).into_any_element(),
            (Style::Link, Cell::Text(text)) => {
                let uid = row.uid.clone();
                let link = theme.link;
                frame()
                    .child(
                        self.label(col, col_ix, text.into())
                            .font_family(mono(cx))
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(move |style| style.text_color(link))
                            .on_click(cx.listener(move |table, _: &ClickEvent, _, cx| {
                                table.delegate().open_uid(&uid, cx);
                            })),
                    )
                    .into_any_element()
            }
            (Style::Status, Cell::Text(text)) => {
                let tone = cell_status_tone(&text);
                frame().child(tone_badge(SharedString::from(text), tone, cx)).into_any_element()
            }
            (Style::Ready, Cell::Text(text)) => {
                let color = ready_tone(&text).map(|tone| tone_color(tone, cx));
                frame()
                    .child(self.label(col, col_ix, text.into()).when_some(color, |el, color| el.text_color(color)))
                    .into_any_element()
            }
            (Style::EventType, Cell::Text(text)) if &*text == "Warning" => {
                frame().child(tone_badge(SharedString::from(text), Tone::Bad, cx)).into_any_element()
            }
            (style, Cell::Text(text)) => {
                let muted = matches!(style, Style::Namespace | Style::EventType) || &*text == "<none>";
                frame()
                    .child(self.label(col, col_ix, text.into()).when(muted, |el| el.text_color(theme.muted_foreground)))
                    .into_any_element()
            }
        }
    }

    /// Single-line text that truncates with an ellipsis; the full text is in a tooltip when it
    /// probably does not fit.
    fn label(&self, col: &Col, col_ix: usize, text: SharedString) -> Stateful<Div> {
        let width = f32::from(col.column.width);
        let truncated = match &self.fonts {
            Some(fonts) => fonts.metrics.overflows(col.style.face(), &text, width),
            None => text.len() as f32 * CHAR_WIDTH > width - 16.,
        };
        div()
            .id(("text", col_ix))
            .min_w_0()
            .truncate()
            .child(text.clone())
            .when(truncated, |el| el.tooltip(tooltip(text)))
    }
}

/// Recomputes whatever is stale in `table`'s delegate and re-applies the selection by uid.
/// O(1) when nothing changed. Returns whether the view was recomputed.
pub(super) fn sync(table: &mut TableState<Delegate>, cx: &mut Context<TableState<Delegate>>) -> bool {
    let outcome = table.delegate_mut().recompute(cx);
    // Whether or not the view changed: a list completing or a drag ending can make a fit due.
    let (resized, retry) = table.delegate_mut().autosize(cx);
    if resized || outcome.as_ref().is_some_and(|outcome| outcome.columns) {
        table.refresh(cx);
        cx.notify();
    }
    if let Some(wait) = retry
        && !std::mem::replace(&mut table.delegate_mut().autosize_scheduled, true)
    {
        cx.spawn(async move |table, cx| {
            cx.background_executor().timer(wait).await;
            table
                .update(cx, |table, cx| {
                    table.delegate_mut().autosize_scheduled = false;
                    sync(table, cx);
                })
                .ok();
        })
        .detach();
    }
    let Some(outcome) = outcome else { return false };
    match outcome.selected {
        Some(row_ix) if table.selected_row() != Some(row_ix) => table.set_selected_row(row_ix, cx),
        None if table.selected_row().is_some() => table.clear_selection(cx),
        _ => {}
    }
    cx.notify();
    true
}

impl TableDelegate for Delegate {
    fn columns_count(&self, _: &App) -> usize {
        self.cols.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.view.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.cols.get(col_ix).map(|col| col.column.clone()).unwrap_or_default()
    }

    /// Double-click on a resize handle: the column goes back to sizing itself, starting with an
    /// exact fit to the current view.
    fn fit_column(&mut self, col_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Option<Pixels> {
        let key = self.cols.get(col_ix)?.column.key.clone();
        // A metric column is not fitted to its content: it goes back to its fixed width.
        if let (true, Some(metrics)) = (self.cols[col_ix].is_metric(), &self.metrics) {
            let width = metrics.kind().column_width();
            self.widths.remove(&key);
            self.cols[col_ix].column.width = px(width);
            let pane = self.pane.clone();
            cx.defer(move |cx| {
                pane.update(cx, |pane, cx| pane.save_view(cx)).ok();
            });
            return Some(px(width - self.fonts(cx).metrics.cell_padding));
        }
        // Nothing to fit to (the filter matches nothing, or the list is still loading): the
        // column would collapse to its header and the width the user dragged would be lost.
        if self.view.is_empty() {
            return None;
        }
        let fonts = self.fonts(cx);
        let width = self.fit(&[col_ix], &fonts, cx).first().copied()?;
        self.widths.remove(&key);
        self.auto.insert(key, width);
        self.cols[col_ix].column.width = px(width);
        // The pane reads this table, so it can only save once this update is over. (When the
        // width changes the table also reports it, and the pane saves then as well.)
        let pane = self.pane.clone();
        cx.defer(move |cx| {
            pane.update(cx, |pane, cx| pane.save_view(cx)).ok();
        });
        // The table adds the cell's padding back on.
        Some(px(width - fonts.metrics.cell_padding))
    }

    fn render_th(&mut self, col_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(col) = self.cols.get(col_ix) else { return Empty.into_any_element() };
        let direction = self.sort.as_ref().filter(|(by, _)| *by == col.sort).map(|(_, descending)| *descending);
        let hint = if col.description.is_empty() {
            SharedString::from(format!("Sort by {}", col.column.name.to_lowercase()))
        } else {
            col.description.clone()
        };
        h_flex()
            .id(("th", col_ix))
            .size_full()
            .gap_1()
            .when(col.right, |el| el.justify_end())
            .child(div().min_w_0().truncate().child(col.column.name.clone()))
            .children(direction.map(|descending| {
                Icon::new(if descending { IconName::ArrowDown } else { IconName::ArrowUp })
                    .xsmall()
                    .text_color(cx.theme().muted_foreground)
            }))
            .tooltip(tooltip(hint))
            .on_click(cx.listener(move |table, _: &ClickEvent, _, cx| {
                table.delegate_mut().cycle_sort(col_ix);
                sync(table, cx);
                // The pane reads this table, so it can only save once this update is over.
                let pane = table.delegate().pane.clone();
                cx.defer(move |cx| {
                    pane.update(cx, |pane, cx| pane.save_view(cx)).ok();
                });
            }))
            .into_any_element()
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let deleting = self.row(row_ix, cx).is_some_and(|row| row.deleting);
        // Anywhere in the row, the name cell included (it has no middle-click handler of its
        // own, so the click arrives here exactly once).
        div().id(("row", row_ix)).when(deleting, |el| el.opacity(0.5)).on_middle_click(cx.listener(
            move |table, disposition: &Disposition, _, cx| {
                table.delegate().open_index_in(row_ix, *disposition, cx);
            },
        ))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        match (self.cols.get(col_ix), self.row(row_ix, cx)) {
            (Some(col), Some(row)) => self.render_cell(col, col_ix, row, cx),
            _ => Empty.into_any_element(),
        }
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(row) = self.row(row_ix, cx) else { return menu };
        let own = self.object_ref(row);
        let involved = self.involved(row, cx).filter(|involved| *involved != Involved::Unknown);
        let item = |label: &'static str, run: Box<dyn Fn(&mut App)>| {
            PopupMenuItem::new(label).on_click(move |_, _, cx| run(cx))
        };
        let open = |r: ObjectRef, tab: ObjectTab| -> Box<dyn Fn(&mut App)> {
            let nav = self.nav.clone();
            let here = Disposition::Here;
            Box::new(move |cx| nav.open_in(Route::Object { r: r.clone(), tab }, TableParams::default(), here, cx))
        };
        let open_in = |r: ObjectRef, disposition: Disposition| -> Box<dyn Fn(&mut App)> {
            let nav = self.nav.clone();
            Box::new(move |cx| {
                let route = Route::Object { r: r.clone(), tab: ObjectTab::Overview };
                nav.open_in(route, TableParams::default(), disposition, cx)
            })
        };
        // What "Open" opens, when that is known without asking the server.
        let target = match &involved {
            Some(Involved::Object(involved)) => involved.clone(),
            _ => own.clone(),
        };
        let copy = |text: String| -> Box<dyn Fn(&mut App)> {
            Box::new(move |cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())))
        };

        let mut menu = match involved {
            Some(Involved::Object(involved)) => menu
                .item(item("Open", open(involved, ObjectTab::Overview)))
                .item(item("Open event", open(own.clone(), ObjectTab::Overview))),
            Some(_) => {
                let (nav, event) = (self.nav.clone(), own.clone());
                let here = Some(Disposition::Here);
                menu.item(item("Open", Box::new(move |cx| nav.open_involved(event.clone(), here, cx))))
                    .item(item("Open event", open(own.clone(), ObjectTab::Overview)))
            }
            None => menu.item(item("Open", open(own.clone(), ObjectTab::Overview))),
        };
        menu = menu
            .item(item("Open in New Tab", open_in(target.clone(), Disposition::NewBackgroundTab)))
            .item(item("Open in New Window", open_in(target, Disposition::NewWindow)))
            .item(item("View YAML", open(own, ObjectTab::Yaml)))
            .separator()
            .item(item("Copy name", copy(row.name.to_string())));
        if let Some(namespace) = row.namespace.clone() {
            let session = self.session.clone();
            menu = menu.item(item("Copy namespace/name", copy(format!("{namespace}/{}", row.name)))).separator().item(
                item(
                    "Filter to this namespace",
                    Box::new(move |cx| {
                        let only = HashSet::from([namespace.clone()]);
                        session.update(cx, |session, cx| session.set_selected_namespaces(Some(only), cx));
                    }),
                ),
            );
        }
        if !self.widths.is_empty() {
            let (table, pane) = (cx.weak_entity(), self.pane.clone());
            menu = menu.separator().item(item(
                "Reset column widths",
                Box::new(move |cx| {
                    let (table, pane) = (table.clone(), pane.clone());
                    // Not from inside whatever update the menu is closing in.
                    cx.defer(move |cx| {
                        table
                            .update(cx, |table, cx| {
                                table.delegate_mut().reset_widths();
                                sync(table, cx);
                            })
                            .ok();
                        pane.update(cx, |pane, cx| pane.save_view(cx)).ok();
                    });
                }),
            ));
        }
        menu
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let model = self.store.read(cx).model();
        let plural = &self.ty.key.plural;
        if !model.has_loaded() {
            return loading_state(format!("Loading {plural}…"), cx);
        }
        let title = format!("No {plural} found");
        let query = self.spec.text.trim();
        let filtered = self.spec.namespaces.is_some();
        if model.is_empty() || (query.is_empty() && !filtered) {
            return empty_state(IconName::Inbox, title, "", cx);
        }
        let detail = match (query.is_empty(), filtered) {
            (false, true) => format!("Nothing matching “{query}” in the selected namespaces"),
            (false, false) => format!("Nothing matching “{query}”"),
            _ => "Nothing in the selected namespaces".to_owned(),
        };
        let pane = self.pane.clone();
        empty_state(IconName::Search, title, detail, cx).child(
            Button::new("clear-filters").small().outline().label("Clear filters").on_click(move |_, window, cx| {
                pane.update(cx, |pane, cx| pane.clear_filters(window, cx)).ok();
            }),
        )
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        let (Some(col), Some(row)) = (self.cols.get(col_ix), self.row(row_ix, cx)) else { return String::new() };
        match col.source {
            Source::Namespace => row.namespace.as_deref().unwrap_or_default().to_owned(),
            Source::RowName => row.name.to_string(),
            Source::Created => row.created.map(|time| format_age(self.now, time).to_string()).unwrap_or_default(),
            Source::Cell(at) => row
                .cells
                .get(at)
                .map(|cell| kuboid_core::format::cell_text(cell, self.now).into_owned())
                .unwrap_or_default(),
            // The value as shown (`850m`, `3.1 / 38%`); nothing for a row without a sample.
            Source::Metric(resource) => self
                .metrics
                .as_ref()
                .and_then(|metrics| metrics.meter(row, resource, cx))
                .map(|meter| meter.text)
                .unwrap_or_default(),
        }
    }
}

/// Width of a column before any row has been seen (afterwards it is fitted, see [`sizing`]):
/// what the column usually holds; the header always fits.
fn default_width(name: &str, kind: ColumnKind) -> f32 {
    const BY_NAME: &[(&str, f32)] = &[
        ("name", 300.),
        ("namespace", 170.),
        ("message", 560.),
        ("status", 150.),
        ("phase", 110.),
        ("ready", 80.),
        ("restarts", 120.),
        ("node", 200.),
        ("nominated node", 160.),
        ("readiness gates", 150.),
        ("ip", 130.),
        ("cluster-ip", 130.),
        ("external-ip", 150.),
        ("internal-ip", 130.),
        ("port(s)", 200.),
        ("object", 280.),
        ("reason", 170.),
        ("type", 110.),
        ("containers", 220.),
        ("images", 320.),
        ("selector", 260.),
        ("roles", 150.),
        ("version", 140.),
        ("source", 200.),
    ];
    let width = BY_NAME.iter().find(|(known, _)| name.eq_ignore_ascii_case(known)).map_or(
        match kind {
            ColumnKind::Text => 150.,
            ColumnKind::Integer | ColumnKind::Number | ColumnKind::Boolean | ColumnKind::Age => 90.,
        },
        |(_, width)| *width,
    );
    width.max(name.len() as f32 * 8. + 28.)
}

#[cfg(test)]
mod tests {
    use kuboid_core::types::StoreEvent;

    use super::*;

    #[test]
    fn default_widths_follow_the_content() {
        assert_eq!(default_width("Name", ColumnKind::Text), 300.);
        assert_eq!(default_width("NAME", ColumnKind::Text), 300.);
        assert_eq!(default_width("Message", ColumnKind::Text), 560.);
        assert_eq!(default_width("Ready", ColumnKind::Text), 80.);
        assert_eq!(default_width("Whatever", ColumnKind::Text), 150.);
        assert_eq!(default_width("Count", ColumnKind::Integer), 90.);
        assert_eq!(default_width("Age", ColumnKind::Age), 90.);
        // A header wider than its kind's default is never cut off.
        let long = "A very long custom resource column";
        assert_eq!(default_width(long, ColumnKind::Integer), long.len() as f32 * 8. + 28.);
        assert!(default_width("Readiness Gates", ColumnKind::Text) >= 150.);
    }

    /// The old pod table always showed the node; the server prints it only in wide output.
    #[test]
    fn the_pod_table_shows_the_node_without_wide_mode() {
        let column = |name: &str, priority: i32| ColumnDef {
            name: name.into(),
            kind: ColumnKind::Text,
            format: "".into(),
            description: "".into(),
            priority,
        };
        let pods = TypeKey::new("", "v1", "pods");
        let shown = |ty: &TypeKey| -> Vec<&str> {
            [("Name", 0), ("Status", 0), ("IP", 1), ("Node", 1), ("Nominated Node", 1), ("Readiness Gates", 1)]
                .into_iter()
                .filter(|(name, priority)| shown_by_default(ty, &column(name, *priority)))
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(shown(&pods), ["Name", "Status", "Node"]);
        // Only for core pods: other tables follow the server's priorities.
        assert_eq!(shown(&TypeKey::new("metrics.k8s.io", "v1beta1", "pods")), ["Name", "Status"]);
        assert_eq!(shown(&TypeKey::new("", "v1", "events")), ["Name", "Status"]);
    }

    /// Two tabs showing the same table each keep their own search, sort and selection.
    #[test]
    fn view_cache_is_per_owner() {
        let (pods, nodes) = (TypeKey::new("", "v1", "pods"), TypeKey::new("", "v1", "nodes"));
        let saved = |search: &str| SavedView { search: search.into(), wide: true, ..SavedView::default() };
        let mut cache = ViewCache::<u32>::default();
        assert!(cache.get(&1, &pods).is_none());

        cache.put(1, pods.clone(), saved("api"));
        cache.put(1, nodes.clone(), saved("worker"));
        assert_eq!(cache.get(&1, &pods).map(|view| (&*view.search, view.wide)), Some(("api", true)));
        assert_eq!(cache.get(&1, &nodes).map(|view| &*view.search), Some("worker"));
        assert!(cache.get(&2, &pods).is_none(), "another tab sees nothing");

        cache.put(1, pods.clone(), saved("db"));
        assert_eq!(cache.get(&1, &pods).map(|view| &*view.search), Some("db"));

        // Another tab on the same table does not disturb the first.
        cache.put(2, pods.clone(), saved("web"));
        assert_eq!(cache.get(&2, &pods).map(|view| &*view.search), Some("web"));
        assert_eq!(cache.get(&1, &pods).map(|view| &*view.search), Some("db"));
        assert_eq!(cache.of(&1).count(), 2);
        assert_eq!(cache.of(&3).count(), 0);

        // Closing a tab forgets only what that tab saved.
        cache.forget(&1);
        assert!(cache.get(&1, &pods).is_none() && cache.get(&1, &nodes).is_none());
        assert_eq!(cache.get(&2, &pods).map(|view| &*view.search), Some("web"));
    }

    fn plain(name: &str, sort: SortBy) -> Col {
        Col {
            source: Source::RowName,
            style: Style::Text,
            sort,
            column: Column::new(name.to_owned(), name.to_owned()).width(px(100.)),
            right: false,
            description: SharedString::default(),
        }
    }

    fn named(names: &[&str]) -> Vec<Col> {
        names
            .iter()
            .map(|name| match *name {
                "Name" => plain(name, SortBy::Name),
                "@age" => plain("Age", SortBy::Age),
                name => plain(name, SortBy::Column(name.into())),
            })
            .collect()
    }

    fn headers(cols: &[Col]) -> Vec<String> {
        cols.iter().map(|col| col.column.name.to_string()).collect()
    }

    /// The pods table ends in Age (then the wide columns); a nodes table has Age in the
    /// middle; a table whose server columns have not arrived has only the row's own age.
    #[test]
    fn metric_columns_go_before_the_first_age_column() {
        let widths = HashMap::new();
        let mut pods = named(&["Namespace", "Name", "Ready", "Status", "Restarts", "Age", "IP", "Node"]);
        insert_metric_columns(&mut pods, TableKind::Pods, &widths);
        assert_eq!(
            headers(&pods),
            ["Namespace", "Name", "Ready", "Status", "Restarts", "CPU", "Memory", "Age", "IP", "Node"]
        );
        let cpu = &pods[5];
        assert_eq!((cpu.column.key.as_ref(), cpu.source), ("@cpu", Source::Metric(Resource::Cpu)));
        assert_eq!((cpu.style, &cpu.sort, cpu.right), (Style::Metric, &SortBy::Metric(Resource::Cpu), true));
        assert_eq!(pods[6].column.key.as_ref(), "@memory");
        assert_eq!(f32::from(cpu.column.width), 96., "a fixed width, not a fitted one");

        let mut nodes = named(&["Name", "Status", "Roles", "Age", "Version"]);
        insert_metric_columns(&mut nodes, TableKind::Nodes, &widths);
        assert_eq!(headers(&nodes), ["Name", "Status", "Roles", "CPU", "Memory", "Age", "Version"]);
        assert_eq!(f32::from(nodes[3].column.width), 120.);

        // Before the server's columns arrive, and for a table without an age at all.
        let mut bare = named(&["Name", "@age"]);
        insert_metric_columns(&mut bare, TableKind::Pods, &widths);
        assert_eq!(headers(&bare), ["Name", "CPU", "Memory", "Age"]);
        let mut ageless = named(&["Name", "Status"]);
        insert_metric_columns(&mut ageless, TableKind::Pods, &widths);
        assert_eq!(headers(&ageless), ["Name", "Status", "CPU", "Memory"]);

        // A width the user dragged is kept, like any column's.
        let dragged = HashMap::from([(SharedString::from("@memory"), px(140.))]);
        let mut pods = named(&["Name", "Age"]);
        insert_metric_columns(&mut pods, TableKind::Pods, &dragged);
        assert_eq!((f32::from(pods[1].column.width), f32::from(pods[2].column.width)), (96., 140.));
    }

    /// A poll must never move a column: the metric columns are not among those fitted to
    /// their content, and neither are the ones the user sized.
    #[test]
    fn metric_columns_are_never_fitted() {
        let mut cols = named(&["Name", "Status", "Age"]);
        insert_metric_columns(&mut cols, TableKind::Pods, &HashMap::new());
        assert_eq!(headers(&cols), ["Name", "Status", "CPU", "Memory", "Age"]);
        assert_eq!(autosized(&cols, &HashMap::new()), [0, 1, 4]);
        let dragged = HashMap::from([(SharedString::from("Status"), px(90.))]);
        assert_eq!(autosized(&cols, &dragged), [0, 4]);
        assert!(cols[2].spec().is_none() && cols[3].spec().is_none(), "nothing to fit them to");
        assert!(cols[0].spec().is_some());
    }

    /// New answers recompute the view only while it is sorted by a metric; otherwise they
    /// are a repaint. The columns arriving rebuild the columns, once.
    #[test]
    fn new_metrics_resort_only_a_view_sorted_by_them() {
        let (data, columns) = (Refreshed { columns: false, data: true }, Refreshed { columns: true, data: true });
        let by_cpu = (SortBy::Metric(Resource::Cpu), true);
        let by_name = (SortBy::Name, false);
        assert_eq!(metrics_effect(data, None), (false, false), "default order: a repaint");
        assert_eq!(metrics_effect(data, Some(&by_name)), (false, false));
        assert_eq!(metrics_effect(data, Some(&by_cpu)), (false, true));
        assert_eq!(metrics_effect(Refreshed::default(), Some(&by_cpu)), (false, false), "nothing new");
        assert_eq!(metrics_effect(columns, Some(&by_name)), (true, false));
        assert_eq!(metrics_effect(columns, Some(&by_cpu)), (true, true));
    }

    #[test]
    fn a_sort_by_usage_is_kept_and_is_not_a_key_of_the_model() {
        let by_memory = SortBy::Metric(Resource::Memory);
        // It lives outside the row model: the view is sorted with `compute_view_by`.
        assert_eq!(by_memory.resolve(&TableModel::new()), None);
        // It survives the pane being rebuilt, like any other sort.
        let saved = SavedView { sort: Some((by_memory.clone(), true)), ..SavedView::default() };
        let mut cache = ViewCache::<u32>::default();
        let pods = TypeKey::new("", "v1", "pods");
        cache.put(1, pods.clone(), saved);
        assert_eq!(cache.get(&1, &pods).and_then(|view| view.sort.clone()), Some((by_memory.clone(), true)));

        // A metric header starts with the largest first; any other ascending.
        let first = next_sort(None, &by_memory);
        assert_eq!(first, Some((by_memory.clone(), true)));
        let second = next_sort(first.as_ref(), &by_memory);
        assert_eq!(second, Some((by_memory.clone(), false)));
        assert_eq!(next_sort(second.as_ref(), &by_memory), None);
        let first = next_sort(Some(&(by_memory.clone(), true)), &SortBy::Name);
        assert_eq!(first, Some((SortBy::Name, false)));
        let second = next_sort(first.as_ref(), &SortBy::Name);
        assert_eq!(second, Some((SortBy::Name, true)));
        assert_eq!(next_sort(second.as_ref(), &SortBy::Name), None);
    }

    #[test]
    fn sorts_are_named_so_they_survive_column_changes() {
        let column = |name: &str| ColumnDef {
            name: name.into(),
            kind: ColumnKind::Text,
            format: "".into(),
            description: "".into(),
            priority: 0,
        };
        let mut model = TableModel::new();
        model.apply(vec![StoreEvent::Columns(vec![column("Name"), column("Status"), column("Node")].into())]);
        assert_eq!(SortBy::of(SortKey::Name, &model), Some(SortBy::Name));
        assert_eq!(SortBy::of(SortKey::Column(9), &model), None);
        let by_node = SortBy::of(SortKey::Column(2), &model);
        assert_eq!(by_node, Some(SortBy::Column("Node".into())));

        // The server inserts a column: the sort follows the header, not the index.
        model.apply(vec![StoreEvent::Columns(
            vec![column("Name"), column("Ready"), column("Status"), column("Node")].into(),
        )]);
        assert_eq!(by_node.as_ref().and_then(|by| by.resolve(&model)), Some(SortKey::Column(3)));
        assert_eq!(SortBy::Age.resolve(&model), Some(SortKey::Age));
        assert_eq!(SortBy::Column("Gone".into()).resolve(&model), None);
    }
}
