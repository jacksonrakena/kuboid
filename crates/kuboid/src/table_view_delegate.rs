//! The delegate behind the resource table: which columns are shown, the computed view (row
//! indices into the shared store's `TableModel`), the selection (by uid) and cell rendering.
//!
//! Nothing here is O(rows) except [`Delegate::recompute`], which runs only when the store's
//! rows or columns, the `ViewSpec` or the shown columns changed. Cells are read straight from
//! the model while rendering; the only per-cell cost is an `Arc` bump for the text.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Empty, Entity, EntityId, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use gpui_component::table::{Column, TableDelegate, TableState};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};
use kuboid_core::dashboard::Tone;
use kuboid_core::format::{age_refresh_interval, format_age};
use kuboid_core::model::{SortKey, TableModel, ViewSpec};
use kuboid_core::types::{Cell, ColumnDef, ColumnKind, ObjectRef, ResourceType, Row, TypeKey};

use super::TableView;
use crate::components::{age_text, empty_state, loading_state, mono, now_unix, tone_badge, tooltip};
use crate::nav::{Involved, Navigator, ObjectTab, Route, involved_object, open_involved_object};
use crate::session_state::ClusterSession;
use crate::stores::{ResourceStore, ui_stats};
use crate::theme::{cell_status_tone, ready_tone, tone_color};

/// Longest a visible age may go without being checked for a change of its text.
const MAX_TICK: Duration = Duration::from_secs(15);
const MIN_TICK: Duration = Duration::from_secs(1);
/// Rough advance of one character, to decide whether a cell is likely truncated.
const CHAR_WIDTH: f32 = 6.8;

/// A sort that survives column changes: columns are named, not indexed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SortBy {
    Name,
    Namespace,
    Age,
    Column(Arc<str>),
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
    /// User-resized column widths by column key.
    pub widths: HashMap<SharedString, Pixels>,
}

/// Per-type [`SavedView`]s of one owner (the session): asking on behalf of another owner finds
/// nothing, and storing for another owner forgets everything saved before.
pub(super) struct ViewCache<K> {
    owner: Option<K>,
    views: HashMap<TypeKey, SavedView>,
}

impl<K> Default for ViewCache<K> {
    fn default() -> Self {
        Self { owner: None, views: HashMap::new() }
    }
}

impl<K: PartialEq> ViewCache<K> {
    /// `None` when this table has not been shown by `owner` yet.
    pub(super) fn get(&self, owner: &K, ty: &TypeKey) -> Option<&SavedView> {
        self.views.get(ty).filter(|_| self.owner.as_ref() == Some(owner))
    }

    pub(super) fn put(&mut self, owner: K, ty: TypeKey, view: SavedView) {
        if self.owner.as_ref() != Some(&owner) {
            self.owner = Some(owner);
            self.views.clear();
        }
        self.views.insert(ty, view);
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
}

struct Col {
    source: Source,
    style: Style,
    sort: SortBy,
    column: Column,
    right: bool,
    description: SharedString,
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
    widths: HashMap<SharedString, Pixels>,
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
}

impl Delegate {
    pub(super) fn new(
        session: Entity<ClusterSession>,
        nav: Navigator,
        pane: WeakEntity<TableView>,
        store: Entity<ResourceStore>,
        ty: ResourceType,
        saved: SavedView,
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
            selected: saved.selected,
            seen: None,
            spec_dirty: true,
            cols_dirty: true,
            now: now_unix(),
            last_recompute: None,
            recomputes: (0, ""),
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
        }
    }

    pub(super) fn set_search_cells(&mut self, on: bool) {
        self.spec_dirty |= self.spec.search_cells != on;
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

    /// The table reported new column widths (a drag or a fit).
    pub(super) fn set_widths(&mut self, widths: &[Pixels]) {
        for (col, &width) in self.cols.iter_mut().zip(widths) {
            if col.column.width != width {
                col.column.width = width;
                self.widths.insert(col.column.key.clone(), width);
            }
        }
    }

    /// Header click: ascending, then descending, then back to the default order.
    fn cycle_sort(&mut self, col_ix: usize) {
        let Some(col) = self.cols.get(col_ix) else { return };
        let next = match &self.sort {
            Some((by, false)) if *by == col.sort => Some((col.sort.clone(), true)),
            Some((by, true)) if *by == col.sort => None,
            _ => Some((col.sort.clone(), false)),
        };
        self.set_sort(next);
    }

    // ----- view -----

    /// Brings columns, view and selection up to date. `None` when nothing was stale.
    fn recompute(&mut self, cx: &App) -> Option<Outcome> {
        let model = self.store.read(cx).model();
        let key = (self.store.entity_id(), model.generation(), model.columns_generation());
        let columns = self.cols_dirty || self.seen.is_none_or(|seen| (seen.0, seen.2) != (key.0, key.2));
        if !columns && !self.spec_dirty && self.seen == Some(key) {
            return None;
        }
        if columns {
            self.cols = self.build_columns(model);
        }
        self.spec.sort = self.sort.as_ref().and_then(|(by, descending)| Some((by.resolve(model)?, *descending)));

        let started = Instant::now();
        self.view = model.compute_view(&self.spec);
        self.last_recompute = Some(started.elapsed());
        ui_stats::count_view_recompute();
        let cause = match (columns, self.spec_dirty) {
            (true, _) => "columns",
            (false, true) => "search, sort or namespaces",
            (false, false) => "rows",
        };
        self.recomputes = (self.recomputes.0 + 1, cause);
        (self.seen, self.spec_dirty, self.cols_dirty) = (Some(key), false, false);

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
            return cols;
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
        cols
    }

    fn col(&self, key: &str, name: &str, source: Source, style: Style, sort: SortBy, def: Option<&ColumnDef>) -> Col {
        let key = SharedString::from(key.to_owned());
        let kind = def.map_or(ColumnKind::Text, |def| def.kind);
        let right = matches!(kind, ColumnKind::Integer | ColumnKind::Number);
        let width = self.widths.get(&key).copied().unwrap_or_else(|| px(default_width(name, kind)));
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
            Some(Involved::Ambiguous) => open_involved_object(&self.session, &self.nav, own, cx),
            Some(Involved::Unknown) | None => self.nav.open_object(own, cx),
        }
    }

    pub(super) fn open_index(&self, row_ix: usize, cx: &mut App) -> bool {
        let Some(row) = self.row(row_ix, cx).cloned() else { return false };
        self.open_row(&row, cx);
        true
    }

    fn open_uid(&self, uid: &str, cx: &mut App) {
        if let Some(row) = self.store.read(cx).model().find(uid).cloned() {
            self.open_row(&row, cx);
        }
    }

    // ----- cells -----

    fn render_cell(&self, col: &Col, col_ix: usize, row: &Row, cx: &Context<TableState<Self>>) -> AnyElement {
        let cell = match col.source {
            Source::Namespace => row.namespace.clone().map_or(Cell::Empty, Cell::Text),
            Source::RowName => Cell::Text(row.name.clone()),
            Source::Created => row.created.map_or(Cell::Empty, Cell::Time),
            Source::Cell(at) => row.cells.get(at).cloned().unwrap_or(Cell::Empty),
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
        let truncated = text.len() as f32 * CHAR_WIDTH > f32::from(col.column.width) - 16.;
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
    let Some(outcome) = table.delegate_mut().recompute(cx) else { return false };
    if outcome.columns {
        table.refresh(cx);
    }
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
        div().id(("row", row_ix)).when(deleting, |el| el.opacity(0.5))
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
            Box::new(move |cx| nav.navigate(Route::Object { r: r.clone(), tab }, cx))
        };
        let copy = |text: String| -> Box<dyn Fn(&mut App)> {
            Box::new(move |cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())))
        };

        let mut menu = match involved {
            Some(Involved::Object(involved)) => menu
                .item(item("Open", open(involved, ObjectTab::Overview)))
                .item(item("Open event", open(own.clone(), ObjectTab::Overview))),
            Some(_) => {
                let (session, nav, event) = (self.session.clone(), self.nav.clone(), own.clone());
                menu.item(item("Open", Box::new(move |cx| open_involved_object(&session, &nav, event.clone(), cx))))
                    .item(item("Open event", open(own.clone(), ObjectTab::Overview)))
            }
            None => menu.item(item("Open", open(own.clone(), ObjectTab::Overview))),
        };
        menu = menu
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
        }
    }
}

/// Default width by what the column usually holds; the header always fits.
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
        assert!(cache.get(&2, &pods).is_none(), "another session sees nothing");

        cache.put(1, pods.clone(), saved("db"));
        assert_eq!(cache.get(&1, &pods).map(|view| &*view.search), Some("db"));

        // A new session starts clean.
        cache.put(2, nodes.clone(), saved("control"));
        assert!(cache.get(&2, &pods).is_none() && cache.get(&1, &pods).is_none());
        assert_eq!(cache.get(&2, &nodes).map(|view| &*view.search), Some("control"));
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
