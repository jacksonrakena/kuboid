//! The resource table pane: toolbar (search, namespace filter, wide toggle, status) over a
//! virtualised `DataTable` whose delegate reads the shared `ResourceStore`'s `TableModel`.
//!
//! Recompute discipline: the view (`Vec<u32>` of row indices) is recomputed only when the
//! store's rows or columns, the `ViewSpec`, the shown columns or the namespace selection
//! changed, and at most once per frame. Row changes are applied immediately (stale indices must
//! never be painted); the store notifies at most once per 16 ms, and less often the longer this
//! pane reports its recompute to take (`ResourceStore::report_view_cost`). Search, sort and filter
//! changes that arrive within the same frame are coalesced. Age cells tick by repainting the
//! visible rows on a coarse timer, never by recomputing.
//!
//! Keys: the `DataTable` owns `up`/`down`/`home`/`end`/`pageup`/`pagedown` while it has focus;
//! `j`/`k`/`enter`/`/`/`escape` arrive here as workspace actions. The search field sits in a
//! `ListNav` context, so the arrows move the row selection while typing.

#[path = "table_view_delegate.rs"]
mod delegate;

use std::time::{Duration, Instant, UNIX_EPOCH};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Div, Entity, EntityId, FocusHandle, Focusable, Global, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::table::{DataTable, TableEvent, TableState};
use gpui_component::tooltip::Tooltip;
use gpui_component::{
    ActiveTheme as _, FocusableExt as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use kuboid_core::format::{format_duration, timestamp_tooltip};
use kuboid_core::model::SortKey;
use kuboid_core::types::{ApiError, ResourceType, WatchStatus};

use self::delegate::{Delegate, SavedView, SortBy, ViewCache, sync};
use crate::actions::{
    Cancel, Confirm, FocusSearch, LIST_NAV_CONTEXT, PickNamespaces, SelectNext, SelectPrev, WORKSPACE_CONTEXT, keys,
};
use crate::components::{error_state, group_digits as grouped, kbd, now_unix, spinner, status_dot};
use crate::nav::{Navigator, PaneStatus, TableParams};
use crate::selftest::{PaneFocus, TableSelfTest, TableSnapshot};
use crate::session_state::{ClusterSession, SessionEvent};
use crate::stores::{StoreScope, TableSource, ui_stats};
use crate::theme::status_tone;

/// View changes that do not involve new rows are coalesced to one recompute per frame.
const FRAME: Duration = Duration::from_millis(16);

/// Per-type view state (search, sort, selection, scroll, widths) of the current session, so
/// that going back to a table finds it as it was left.
#[derive(Default)]
struct SessionViews(ViewCache<EntityId>);

impl Global for SessionViews {}

pub struct TableView {
    session: Entity<ClusterSession>,
    nav: Navigator,
    source: TableSource,
    table: Entity<TableState<Delegate>>,
    search: Entity<InputState>,
    focus_handle: FocusHandle,
    /// Attempt number of the retry being counted down, and when it was first seen.
    retry_seen: Option<(u32, Instant)>,
    last_sync: Instant,
    sync_scheduled: bool,
    store_subscription: Subscription,
    _subscriptions: Vec<Subscription>,
    _age_timer: Task<()>,
}

impl TableView {
    /// `ty` is the discovered type of the route's `TypeKey`; `params.search` pre-fills the
    /// search field (otherwise the search this table was left with comes back).
    pub fn new(
        session: Entity<ClusterSession>,
        ty: ResourceType,
        params: TableParams,
        nav: Navigator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let source = TableSource::new(&session, &ty, cx);
        let mut saved = cx
            .try_global::<SessionViews>()
            .and_then(|views| views.0.get(&session.entity_id(), &ty.key))
            .cloned()
            .unwrap_or_else(|| SavedView::initial(&ty));
        let scroll = saved.scroll;
        // A search handed in replaces the remembered one and decides how it is matched.
        if let Some(search) = params.search {
            saved.search = search.to_string();
            saved.search_cells = params.search_cells;
        }

        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search…").default_value(saved.search.clone()));
        let delegate = Delegate::new(session.clone(), nav.clone(), cx.weak_entity(), source.store().clone(), ty, saved);
        let table = cx.new(|cx| {
            TableState::new(delegate, window, cx)
                .sortable(false) // headers sort through the delegate (typed, three-state)
                .row_selectable(true)
                .col_selectable(false)
                .col_movable(false)
                .col_resizable(true)
                .loop_selection(false)
        });

        let store_subscription = cx.observe(source.store(), |this, _, cx| this.store_changed(cx));
        let subscriptions = vec![
            cx.subscribe(&session, |this, _, event: &SessionEvent, cx| {
                if matches!(event, SessionEvent::NamespacesChanged) {
                    this.reconcile(cx);
                    this.request_sync(cx);
                }
            }),
            cx.subscribe_in(&search, window, |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = input.read(cx).value();
                    this.table.update(cx, |table, _| table.delegate_mut().set_text(&text));
                    this.request_sync(cx);
                    this.save_view(cx);
                }
            }),
            cx.subscribe(&table, |this, table, event: &TableEvent, cx| this.table_event(&table, event, cx)),
            cx.on_release(|this, cx| {
                ui_stats::table_pane_released();
                this.save_view(cx);
            }),
        ];
        ui_stats::table_pane_opened();
        let age_timer = cx.spawn(async move |this, cx| {
            let mut wait = Duration::from_secs(1);
            loop {
                cx.background_executor().timer(wait).await;
                let Ok(next) = this.update(cx, |this, cx| this.tick(cx)) else { break };
                wait = next;
            }
        });

        let mut this = Self {
            session,
            nav,
            source,
            table,
            search,
            focus_handle: cx.focus_handle(),
            retry_seen: None,
            last_sync: Instant::now(),
            sync_scheduled: false,
            store_subscription,
            _subscriptions: subscriptions,
            _age_timer: age_timer,
        };
        this.sync_now(cx);
        // A warm store has its rows already: put the viewport back where it was.
        if let Some(offset) = scroll
            && this.table.read(cx).delegate().visible() > 0
        {
            this.table.read(cx).vertical_scroll_handle.0.borrow().base_handle.set_offset(offset);
        }
        this
    }

    /// The type this table shows (the workspace compares it with the route).
    pub fn resource_type(&self) -> &ResourceType {
        self.source.resource_type()
    }

    /// Read by the workspace's status bar on every render: O(1).
    pub fn pane_status(&self, cx: &App) -> PaneStatus {
        let store = self.source.store().read(cx);
        PaneStatus::of_status(store.status()).with_rows(self.table.read(cx).delegate().visible(), store.model().len())
    }

    // ----- data flow -----

    fn store_changed(&mut self, cx: &mut Context<Self>) {
        self.reconcile(cx);
        self.retry_seen = match self.source.store().read(cx).status() {
            WatchStatus::Retrying { attempt, .. } => {
                Some(self.retry_seen.filter(|(seen, _)| seen == attempt).unwrap_or((*attempt, Instant::now())))
            }
            _ => None,
        };
        self.request_sync(cx);
        cx.notify();
    }

    /// Follows the namespace-scope fallback: the source may swap to another store.
    fn reconcile(&mut self, cx: &mut Context<Self>) {
        if self.source.reconcile(cx) {
            let store = self.source.store().clone();
            self.store_subscription = cx.observe(&store, |this, _, cx| this.store_changed(cx));
            self.table.update(cx, |table, _| table.delegate_mut().set_store(store));
        }
    }

    /// Brings the view up to date: now if rows changed or nothing was computed this frame,
    /// otherwise once at the end of the frame.
    fn request_sync(&mut self, cx: &mut Context<Self>) {
        let elapsed = self.last_sync.elapsed();
        if elapsed >= FRAME || self.table.read(cx).delegate().model_changed(cx) {
            self.sync_now(cx);
        } else if !self.sync_scheduled {
            self.sync_scheduled = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(FRAME - elapsed).await;
                this.update(cx, |this, cx| this.sync_now(cx)).ok();
            })
            .detach();
        }
    }

    fn sync_now(&mut self, cx: &mut Context<Self>) {
        self.last_sync = Instant::now();
        self.sync_scheduled = false;
        let namespaces = self.source.namespace_filter(cx);
        let one_namespace = self.session.read(cx).single_selected_namespace().is_some()
            || matches!(self.source.store().read(cx).scope(), StoreScope::Namespace(_));
        let cost = self.table.update(cx, |table, cx| {
            table.delegate_mut().set_namespaces(namespaces, one_namespace);
            sync(table, cx).then(|| table.delegate().last_recompute()).flatten()
        });
        // The store paces its updates by what a recompute of this view costs, so an expensive
        // sort on a busy table cannot take over the UI thread.
        if let Some(cost) = cost {
            self.source.store().update(cx, |store, _| store.report_view_cost(cost));
        }
        cx.notify();
    }

    fn table_event(&mut self, table: &Entity<TableState<Delegate>>, event: &TableEvent, cx: &mut Context<Self>) {
        match event {
            // Ignore a selection the view has moved on from since the event was emitted.
            TableEvent::SelectRow(row_ix) => table.update(cx, |table, cx| {
                if table.selected_row() == Some(*row_ix) {
                    table.delegate_mut().select_index(*row_ix, cx);
                }
            }),
            TableEvent::DoubleClickedRow(row_ix) => {
                table.update(cx, |table, cx| table.delegate().open_index(*row_ix, cx));
            }
            TableEvent::ColumnWidthsChanged(widths) => {
                table.update(cx, |table, _| table.delegate_mut().set_widths(widths));
            }
            _ => return,
        }
        self.save_view(cx);
    }

    /// Repaints the table when a visible age (or the retry countdown) changed its text.
    /// Returns how long to wait before checking again.
    fn tick(&mut self, cx: &mut Context<Self>) -> Duration {
        let now = now_unix();
        let next = self.table.update(cx, |table, cx| {
            let rows = table.visible_range().rows().clone();
            let (changed, next) = table.delegate_mut().tick(now, rows, cx);
            if changed {
                cx.notify();
            }
            next
        });
        if self.retry_seen.is_some() {
            cx.notify();
            return Duration::from_secs(1);
        }
        next
    }

    /// Remembers search, sort, selection, scroll and widths for the next pane of this type.
    /// Called on every user change (not only on release): a rebuilt pane is constructed before
    /// its predecessor is dropped.
    pub(crate) fn save_view(&self, cx: &mut App) {
        let table = self.table.read(cx);
        let scroll = table.vertical_scroll_handle.0.borrow().base_handle.offset();
        let view = table.delegate().saved(Some(scroll));
        let (owner, ty) = (self.session.entity_id(), self.resource_type().key.clone());
        cx.default_global::<SessionViews>().0.put(owner, ty, view);
    }

    // ----- commands -----

    fn set_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        // `set_value` emits no change event, so the delegate is told directly.
        self.search.update(cx, |search, cx| search.set_value(text.to_owned(), window, cx));
        self.table.update(cx, |table, _| table.delegate_mut().set_text(text));
        self.request_sync(cx);
        self.save_view(cx);
    }

    /// Clears the search and the namespace filter (the "no matches" state's button).
    pub(crate) fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_search("", window, cx);
        self.session.update(cx, |session, cx| session.set_selected_namespaces(None, cx));
    }

    fn toggle_search_cells(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |table, _| {
            let delegate = table.delegate_mut();
            delegate.set_search_cells(!delegate.search_cells());
        });
        self.request_sync(cx);
        self.save_view(cx);
    }

    fn toggle_wide(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |table, _| {
            let delegate = table.delegate_mut();
            delegate.set_wide(!delegate.wide());
        });
        self.request_sync(cx);
        self.save_view(cx);
    }

    fn move_selection(&mut self, down: bool, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            let Some(last) = table.delegate().visible().checked_sub(1) else { return };
            let row_ix = match (table.selected_row(), down) {
                (Some(row_ix), true) => (row_ix + 1).min(last),
                (Some(row_ix), false) => row_ix.saturating_sub(1),
                (None, true) => 0,
                (None, false) => last,
            };
            table.set_selected_row(row_ix, cx);
            table.vertical_scroll_handle.scroll_to_item(row_ix, ScrollStrategy::Nearest);
        });
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) -> bool {
        self.table
            .update(cx, |table, cx| table.selected_row().is_some_and(|row_ix| table.delegate().open_index(row_ix, cx)))
    }

    fn focus_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.table.focus_handle(cx), cx);
    }

    fn search_focused(&self, window: &Window, cx: &App) -> bool {
        self.search.focus_handle(cx).is_focused(window)
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.focus(window, cx));
    }

    /// `enter`: from the search field, move on to the rows; on the rows, open the selection.
    fn on_confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_focused(window, cx) {
            self.focus_table(window, cx);
            if self.table.read(cx).selected_row().is_none() {
                self.move_selection(true, cx);
            }
        } else {
            self.open_selected(cx);
        }
    }

    /// `escape`: clear the search, else leave the search field, else let the workspace go back.
    fn on_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if !self.table.read(cx).delegate().text().is_empty() {
            self.set_search("", window, cx);
        } else if self.search_focused(window, cx) {
            self.focus_table(window, cx);
        } else {
            cx.propagate();
        }
    }

    /// The focused `DataTable` binds `escape` to its own cancel (clear the selection), which
    /// would swallow the key. Take it over before the table sees it and run ours instead.
    fn on_table_cancel(&mut self, _: &gpui_component::dialog::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.focus_handle(cx).is_focused(window) {
            cx.stop_propagation();
            window.dispatch_action(Box::new(Cancel), cx);
        }
    }

    /// Starts the failed watch again; the store (and everyone showing it) stays.
    fn retry(&mut self, cx: &mut Context<Self>) {
        self.source.retry(cx);
        self.store_changed(cx);
    }

    // ----- rendering -----

    fn render_toolbar(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let store = self.source.store().read(cx);
        let model = store.model();
        let delegate = self.table.read(cx).delegate();
        let ty = self.source.resource_type();
        let (visible, total) = (delegate.visible(), model.len());

        let namespaces = ty.namespaced.then(|| {
            let label: SharedString = match self.session.read(cx).selected_namespaces() {
                None => "All namespaces".into(),
                Some(selected) if selected.len() == 1 => {
                    selected.iter().next().map_or_else(SharedString::default, |ns| SharedString::from(ns.clone()))
                }
                Some(selected) => format!("{} namespaces", selected.len()).into(),
            };
            let nav = self.nav.clone();
            Button::new("namespaces")
                .small()
                .outline()
                .label(label)
                .dropdown_caret(true)
                .tooltip_with_action("Filter by namespace", &PickNamespaces, Some(WORKSPACE_CONTEXT))
                .on_click(move |_, _, cx| nav.pick_namespaces(cx))
        });
        let wide = model.wide_columns().next().is_some().then(|| {
            Button::new("wide")
                .small()
                .ghost()
                .label("Wide")
                .selected(delegate.wide())
                .tooltip("Show every column, like kubectl -o wide")
                .on_click(cx.listener(|this, _, _, cx| this.toggle_wide(cx)))
        });

        let plural = &ty.key.plural;
        let listing = !model.has_loaded() && store.failure().is_none();
        let summary = if listing {
            format!("Loading… {} {plural}", grouped(total))
        } else if visible == total {
            format!("{} {plural}", grouped(total))
        } else {
            format!("{} of {} {plural}", grouped(visible), grouped(total))
        };
        let status = h_flex()
            .id("table-status")
            .flex_none()
            .gap_1p5()
            .text_xs()
            .text_color(theme.muted_foreground)
            .map(|el| if listing { el.child(spinner()) } else { el.child(status_dot(status_tone(store.status()), cx)) })
            .child(SharedString::from(summary))
            .tooltip({
                let store = self.source.store().clone();
                move |window, cx| {
                    let lines = status_lines(store.read(cx));
                    Tooltip::element(move |_, _| {
                        v_flex().text_xs().children(lines.clone().map(|line| div().child(line)))
                    })
                    .build(window, cx)
                }
            });

        h_flex()
            .flex_none()
            .h(px(40.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div().w(px(260.)).key_context(LIST_NAV_CONTEXT).child(
                    Input::new(&self.search)
                        .small()
                        .cleanable(true)
                        .prefix(Icon::new(IconName::Search).small())
                        .when(delegate.text().is_empty(), |input| input.suffix(kbd(keys::SEARCH))),
                ),
            )
            .child(
                Button::new("search-cells")
                    .small()
                    .ghost()
                    .label("All columns")
                    .selected(delegate.search_cells())
                    .tooltip("Search every column, not only name and namespace")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_search_cells(cx))),
            )
            .children(namespaces)
            .children(wide)
            .child(div().flex_1())
            .child(status)
    }

    /// Inline banner while the watch is retrying after a transient failure.
    fn render_retry_banner(&self, cx: &App) -> Option<Div> {
        let WatchStatus::Retrying { error, attempt, retry_in } = self.source.store().read(cx).status() else {
            return None;
        };
        let waited = self.retry_seen.filter(|(seen, _)| seen == attempt).map_or(Duration::ZERO, |(_, at)| at.elapsed());
        let countdown = match retry_in.saturating_sub(waited).as_secs_f32().ceil() as u64 {
            0 => format!("Retrying… (attempt {attempt})"),
            secs => format!("Retrying in {secs}s (attempt {attempt})"),
        };
        let theme = cx.theme();
        Some(
            h_flex()
                .flex_none()
                .px_3()
                .py_1()
                .gap_2()
                .text_xs()
                .bg(theme.warning.opacity(0.12))
                .border_b_1()
                .border_color(theme.border)
                .child(Icon::new(IconName::TriangleAlert).small().text_color(theme.warning))
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(error.message.clone())))
                .child(div().flex_none().text_color(theme.muted_foreground).child(SharedString::from(countdown))),
        )
    }

    /// The watch stopped for good: the error, what to do about it, and a way to try again.
    fn render_failure(&self, error: &ApiError, cx: &Context<Self>) -> Div {
        let plural = &self.source.resource_type().key.plural;
        let title = match error.status {
            Some(code) => format!("Could not load {plural} (HTTP {code})"),
            None => format!("Could not load {plural}"),
        };
        let hint = self.source.scope_hint(cx);
        let pick = hint.is_some().then(|| {
            let nav = self.nav.clone();
            Button::new("pick-namespace")
                .small()
                .primary()
                .label("Select a namespace…")
                .on_click(move |_, _, cx| nav.pick_namespaces(cx))
        });
        error_state(title, error.message.clone(), hint, cx).child(
            h_flex().pt_2().gap_2().children(pick).child(
                Button::new("retry")
                    .small()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label("Retry")
                    .tooltip("Load this table again")
                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
            ),
        )
    }
}

/// The status tooltip: when rows last changed, and the state of the watch.
fn status_lines(store: &crate::stores::ResourceStore) -> [SharedString; 2] {
    let changed = store
        .model()
        .last_change()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map(|at| at.as_secs() as i64)
        .map_or_else(
            || "unknown".to_owned(),
            |at| {
                let [_, local, _] = timestamp_tooltip(at);
                format!("{local}, {} ago", format_duration(now_unix().saturating_sub(at)))
            },
        );
    let status = match store.status() {
        WatchStatus::Listing => "Loading".to_owned(),
        WatchStatus::Live => "Live: changes appear as they happen".to_owned(),
        WatchStatus::Retrying { error, .. } => format!("Reconnecting: {}", error.message),
        WatchStatus::Failed(error) => format!("Failed: {}", error.message),
    };
    [format!("Last change: {changed}").into(), status.into()]
}

impl TableSelfTest for TableView {
    fn selftest_snapshot(&self, cx: &App) -> Option<TableSnapshot> {
        let table = self.table.read(cx);
        let delegate = table.delegate();
        Some(TableSnapshot {
            total_rows: self.source.store().read(cx).model().len(),
            visible_rows: delegate.visible(),
            search: delegate.text().to_owned(),
            search_cells: delegate.search_cells(),
            last_recompute: delegate.last_recompute(),
            recomputes: delegate.recomputes(),
            first_names: (0..20).map_while(|row_ix| delegate.row_name(row_ix, cx)).collect(),
            selected: table.selected_row().and_then(|row_ix| Some((row_ix, delegate.row_name(row_ix, cx)?))),
        })
    }

    fn selftest_focus(&self, window: &Window, cx: &App) -> PaneFocus {
        if self.search_focused(window, cx) {
            PaneFocus::Search
        } else if self.table.focus_handle(cx).is_focused(window) {
            PaneFocus::Rows
        } else {
            PaneFocus::Elsewhere
        }
    }

    fn selftest_set_search(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.set_search(text, window, cx);
        self.sync_now(cx);
    }

    fn selftest_set_sort(&mut self, key: SortKey, descending: bool, _: &mut Window, cx: &mut Context<Self>) {
        let sort = SortBy::of(key, self.source.store().read(cx).model()).map(|by| (by, descending));
        self.table.update(cx, |table, _| table.delegate_mut().set_sort(sort));
        self.sync_now(cx);
    }

    fn selftest_open_first_row(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        self.table.update(cx, |table, cx| table.delegate().open_index(0, cx))
    }
}

impl Focusable for TableView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TableView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui_stats::count_render();
        let failure = self.source.store().read(cx).failure().cloned();

        // Keyboard focus belongs on the table whenever it is shown (its own bindings need it),
        // and must not stay on it when it is not (an unrendered handle receives no keys).
        let table_focus = self.table.focus_handle(cx);
        match &failure {
            Some(_) if table_focus.is_focused(window) => window.focus(&self.focus_handle, cx),
            None if self.focus_handle.is_focused(window) => window.focus(&table_focus, cx),
            _ => {}
        }

        let body = match &failure {
            Some(error) => self.render_failure(error, cx).into_any_element(),
            None => DataTable::new(&self.table).bordered(false).small().focus_ring(false).into_any_element(),
        };
        v_flex()
            .id("table-pane")
            .track_focus(&self.focus_handle)
            .capture_action(cx.listener(Self::on_table_cancel))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_confirm))
            .on_action(cx.listener(Self::on_cancel))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(true, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(false, cx)))
            .size_full()
            .child(self.render_toolbar(cx))
            .children(self.render_retry_banner(cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}
