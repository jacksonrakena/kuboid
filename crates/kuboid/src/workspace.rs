//! The connected content of one tab: toolbar, sidebar, the pane of the current route, overlays
//! (palette, namespace picker), the session-loss banner, the status bar and the debug HUD.
//!
//! The toolbar holds the tab's namespace selector. The selection itself is global: it lives on
//! the [`ClusterSession`], which every tab and window on the same cluster shares, applies to
//! every namespaced pane (tables, overview) and is remembered per cluster. Panes do not carry a
//! namespace control of their own.
//!
//! A workspace belongs to a tab, and a tab can be moved to another window while it is live (see
//! `actions.rs`, "Tabs and windows"): the window is always reached through the tab's
//! [`WindowHome`], and [`Workspace::rehome`] renews what is bound to the old window.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::{
    AnyView, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, StyleRefinement, Styled as _, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::resizable::ResizableState;
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, h_resizable, resizable_panel, v_flex,
};
use kuboid_core::types::{ObjectRef, ResourceType};

use crate::actions::{
    AllNamespaces, Cancel, Confirm, ConfirmInNewForegroundTab, ConfirmInNewTab, FocusSearch, GoBack, GoForward,
    GoToOverview, JumpToYaml, ObjectTab1, ObjectTab2, ObjectTab3, OpenPalette, PickNamespaces, RefreshDiscovery,
    ToggleDebugHud, ToggleSidebar, WORKSPACE_CONTEXT, keys,
};
use crate::cluster_identity::{self, ClusterIdentity};
use crate::components::{error_state, error_text, kbd, mono, spinner, status_dot, tooltip, tooltip_with_key};
use crate::debug_hud::DebugHud;
use crate::detail::DetailView;
use crate::namespace_picker::{NamespacePicker, NamespacePickerEvent};
use crate::nav::{
    Disposition, History, NavRequest, Navigator, ObjectTab, PaneStatus, Route, TabId, TableParams, WindowHome,
    open_involved_object,
};
use crate::overview::OverviewView;
use crate::palette::{Palette, PaletteChoice, PaletteCommand, PaletteEvent};
use crate::persist::{SavedRoute, SavedTab};
use crate::session_state::{
    ClusterSession, ConnectTarget, DiscoveryState, ReconnectState, SessionEvent, namespace_names_summary,
};
use crate::sidebar::{Sidebar, SidebarEvent};
use crate::stores::ui_stats;
use crate::tab::TabCommand;
use crate::table_view::{TableView, TableViews};
use crate::theme::{conn_tone, tone_color};

/// Most namespace names the selector's tooltip spells out.
const NAMESPACE_TIP_LIMIT: usize = 12;

/// Height of the toolbar row under the window's tab strip.
const TOOLBAR_HEIGHT: Pixels = px(34.);
const SIDEBAR_WIDTH: Pixels = px(260.);

pub enum WorkspaceEvent {
    /// Let go of the session and show the cluster picker in this tab; with a target, connect
    /// to it at once.
    SwitchCluster(Option<ConnectTarget>),
    CycleTheme,
    /// Show `route` in a new tab or window on the same cluster.
    OpenTab {
        route: Route,
        params: TableParams,
        disposition: Disposition,
    },
    /// The route (and with it the tab's title) changed.
    Changed,
    /// Something for the window's shell: another tab, a new tab on another cluster, the
    /// cluster's settings.
    Command(TabCommand),
}

/// The parts of a workspace's layout a new tab inherits from the tab it was opened from.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Chrome {
    pub sidebar_collapsed: bool,
    pub sidebar_width: Option<Pixels>,
}

/// What a workspace starts out showing.
pub struct Start {
    pub history: History,
    /// For the first pane, when it is a table.
    pub params: TableParams,
    pub chrome: Chrome,
}

impl Start {
    pub fn at(route: Route, params: TableParams, chrome: Chrome) -> Self {
        Self { history: History::new(route), params, chrome }
    }

    /// A tab brought back from its saved state: the same history and position, the same
    /// searches, the same sidebar.
    pub fn restore(tab: TabId, saved: &SavedTab, cx: &mut App) -> Self {
        let (routes, index) = saved.routes();
        TableViews::seed(tab, &saved.views, cx);
        Self {
            history: History::from_parts(routes, index).unwrap_or_else(|| History::new(Route::Overview)),
            params: TableParams::default(),
            chrome: Chrome {
                sidebar_collapsed: saved.sidebar_collapsed,
                sidebar_width: saved.sidebar_width.filter(|width| *width >= 1.).map(px),
            },
        }
    }
}

/// What kind of thing a workspace shows, for its tab's icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteKind {
    Overview,
    Table,
    Object,
}

enum Pane {
    Overview(Entity<OverviewView>),
    Table(Entity<TableView>),
    Detail(Entity<DetailView>, ObjectRef),
    /// The route's resource type is not offered by the server (any more).
    Missing(SharedString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    Palette,
    Namespaces,
}

enum Overlay {
    Palette(Entity<Palette>, #[allow(dead_code)] Subscription),
    Namespaces(Entity<NamespacePicker>, #[allow(dead_code)] Subscription),
}

pub struct Workspace {
    session: Entity<ClusterSession>,
    nav: Navigator,
    history: History,
    pane: Pane,
    sidebar: Entity<Sidebar>,
    overlay: Option<Overlay>,
    hud: Option<Entity<DebugHud>>,
    sidebar_collapsed: bool,
    /// The sidebar's width lives in an entity: a tab that is not the active one is not
    /// rendered, and element state that is not used in a frame is dropped.
    split: Entity<ResizableState>,
    initial_sidebar_width: Pixels,
    /// This is the active tab of its window. A background workspace never takes focus and
    /// never rebuilds its pane; it catches up in [`Workspace::set_active`].
    active: bool,
    /// The session epoch the pane was built for (see [`Workspace::refresh_if_stale`]).
    built_epoch: u64,
    home: WindowHome,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<WorkspaceEvent> for Workspace {}

impl Workspace {
    /// The workspace of tab `tab`, which is in the window `home` names. It starts out as a
    /// background tab: nothing is focused until [`Workspace::set_active`].
    pub fn new(
        session: Entity<ClusterSession>,
        tab: TabId,
        home: WindowHome,
        start: Start,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.weak_entity();
        let nav = Navigator::new(tab, home.clone(), {
            let home = home.clone();
            move |request, cx| {
                let (weak, home) = (weak.clone(), home.clone());
                // Deferred: the caller may be inside a workspace or pane update. The window is
                // the one the tab is in by then, not the one it was created in.
                cx.defer(move |cx| {
                    home.update(cx, |window, cx| {
                        weak.update(cx, |this, cx| this.handle_nav(request, window, cx)).ok();
                    });
                });
            }
        });
        let sidebar = cx.new(|cx| Sidebar::new(session.clone(), nav.clone(), window, cx));
        let subscriptions = vec![
            // Not `subscribe_in`: the event must reach a tab that has moved to another window.
            cx.subscribe(&session, |this: &mut Self, _, event: &SessionEvent, cx| {
                match event {
                    // Every store was replaced: rebuild the pane on the same route. The
                    // namespace selection is the session's and carries over untouched.
                    SessionEvent::Replaced => {
                        // An open picker lists (and watches) the namespaces of the old session.
                        if matches!(this.overlay, Some(Overlay::Namespaces(..))) {
                            this.overlay = None;
                        }
                        this.in_window(cx, |this, window, cx| this.refresh_if_stale(window, cx));
                    }
                    SessionEvent::TypesChanged if matches!(this.pane, Pane::Missing(_)) => {
                        this.in_window(cx, |this, window, cx| this.refresh_if_stale(window, cx));
                    }
                    _ => {}
                }
                cx.notify();
            }),
            cx.subscribe(&sidebar, |this, _, event: &SidebarEvent, cx| match event {
                SidebarEvent::SwitchCluster(target) => cx.emit(WorkspaceEvent::SwitchCluster(target.clone())),
                SidebarEvent::ToggleDebugHud => this.toggle_hud(cx),
            }),
        ];
        let mut this = Self {
            session,
            nav,
            history: start.history,
            pane: Pane::Missing(SharedString::default()),
            sidebar,
            overlay: None,
            hud: None,
            sidebar_collapsed: start.chrome.sidebar_collapsed,
            split: cx.new(|_| ResizableState::default()),
            initial_sidebar_width: start.chrome.sidebar_width.unwrap_or(SIDEBAR_WIDTH).clamp(px(180.), px(520.)),
            active: false,
            built_epoch: 0,
            home,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.show_route(start.params, true, window, cx);
        this
    }

    /// Runs `f` with the window this tab is in once the current update has finished.
    fn in_window(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) {
        let (home, weak) = (self.home.clone(), cx.weak_entity());
        cx.defer(move |cx| {
            home.update(cx, |window, cx| weak.update(cx, |this, cx| f(this, window, cx)).ok());
        });
    }

    // ----- the tab this workspace is the content of -----

    /// Becoming the window's active tab brings a pane that fell behind up to date and (the
    /// tab decides when) takes focus; ceasing to be it closes any overlay.
    pub fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if active {
            self.refresh_if_stale(window, cx);
        } else {
            self.overlay = None;
        }
        if let Pane::Table(pane) = &self.pane {
            pane.update(cx, |pane, cx| pane.set_active(active, cx));
        }
        if let Pane::Detail(pane, _) = &self.pane {
            pane.update(cx, |pane, cx| pane.set_active(active, cx));
        }
        cx.notify();
    }

    /// Rebuilds the pane when the session was replaced (a reconnect, a re-target) since it was
    /// built, or when a resource type that was missing is offered now. A background tab does
    /// neither: it is brought up to date when it is shown.
    pub fn refresh_if_stale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.active {
            return;
        }
        let session = self.session.read(cx);
        let found = match (&self.pane, self.history.current()) {
            (Pane::Missing(_), Route::Table(key)) => session.type_by_key(key).is_some(),
            _ => false,
        };
        if session.epoch() != self.built_epoch || found {
            self.show_route(TableParams::default(), true, window, cx);
        }
    }

    /// The tab was moved to `window`: overlays (their inputs were created in the old window)
    /// are closed, and the sidebar and the pane renew what is bound to a window.
    pub fn rehome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = None;
        self.sidebar.update(cx, |sidebar, cx| sidebar.rehome(window, cx));
        match &self.pane {
            Pane::Table(pane) => pane.update(cx, |pane, cx| pane.rehome(window, cx)),
            Pane::Detail(pane, _) => pane.update(cx, |pane, cx| pane.rehome(window, cx)),
            Pane::Overview(_) | Pane::Missing(_) => {}
        }
        cx.notify();
    }

    /// The layout a tab opened from this one starts with.
    pub fn chrome(&self, cx: &App) -> Chrome {
        let width = self.split.read(cx).sizes().first().copied().filter(|width| *width > px(1.));
        Chrome { sidebar_collapsed: self.sidebar_collapsed, sidebar_width: width.or(Some(self.initial_sidebar_width)) }
    }

    /// Everything needed to bring this tab back (see [`Start::restore`]).
    pub fn to_saved(&self, tab: TabId, cx: &App) -> SavedTab {
        let chrome = self.chrome(cx);
        SavedTab {
            target: Some(self.session.read(cx).target().to_saved()),
            history: self.history.entries().iter().map(SavedRoute::of).collect(),
            index: self.history.index(),
            views: TableViews::export(tab, cx),
            sidebar_collapsed: chrome.sidebar_collapsed,
            sidebar_width: chrome.sidebar_width.map(f32::from),
        }
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn route_kind(&self) -> RouteKind {
        match self.history.current() {
            Route::Overview => RouteKind::Overview,
            Route::Table(_) => RouteKind::Table,
            Route::Object { .. } => RouteKind::Object,
        }
    }

    // ----- accessors (also used by the self-test) -----

    pub fn session(&self) -> &Entity<ClusterSession> {
        &self.session
    }

    pub fn navigator(&self) -> &Navigator {
        &self.nav
    }

    pub fn route(&self) -> &Route {
        self.history.current()
    }

    pub fn overlay_kind(&self) -> Option<OverlayKind> {
        self.overlay.as_ref().map(|overlay| match overlay {
            Overlay::Palette(..) => OverlayKind::Palette,
            Overlay::Namespaces(..) => OverlayKind::Namespaces,
        })
    }

    pub fn palette(&self) -> Option<&Entity<Palette>> {
        match &self.overlay {
            Some(Overlay::Palette(palette, _)) => Some(palette),
            _ => None,
        }
    }

    pub fn namespace_picker(&self) -> Option<&Entity<NamespacePicker>> {
        match &self.overlay {
            Some(Overlay::Namespaces(picker, _)) => Some(picker),
            _ => None,
        }
    }

    pub fn sidebar(&self) -> &Entity<Sidebar> {
        &self.sidebar
    }

    pub fn table_pane(&self) -> Option<&Entity<TableView>> {
        match &self.pane {
            Pane::Table(pane) => Some(pane),
            _ => None,
        }
    }

    pub fn detail_pane(&self) -> Option<&Entity<DetailView>> {
        match &self.pane {
            Pane::Detail(pane, _) => Some(pane),
            _ => None,
        }
    }

    pub fn overview_pane(&self) -> Option<&Entity<OverviewView>> {
        match &self.pane {
            Pane::Overview(pane) => Some(pane),
            _ => None,
        }
    }

    // ----- navigation -----

    fn handle_nav(&mut self, request: NavRequest, window: &mut Window, cx: &mut Context<Self>) {
        // Only navigations to somewhere new can open a tab; back, forward and tab switches of
        // the object pane stay where they are. A click's modifiers decide here; what a key
        // (`cmd-enter`) asked for was put into the request when it was made.
        let request = match request {
            NavRequest::OpenInvolved { event, disposition } => {
                let disposition = disposition.unwrap_or_else(|| Disposition::ambient(window));
                return open_involved_object(&self.session, &self.nav, event, disposition, cx);
            }
            NavRequest::Push(route) => match Disposition::ambient(window) {
                Disposition::Here => NavRequest::Push(route),
                disposition => {
                    return cx.emit(WorkspaceEvent::OpenTab { route, params: TableParams::default(), disposition });
                }
            },
            NavRequest::OpenTable { ty, search, search_cells } => match Disposition::ambient(window) {
                Disposition::Here => NavRequest::OpenTable { ty, search, search_cells },
                disposition => {
                    let params = TableParams { search, search_cells };
                    return cx.emit(WorkspaceEvent::OpenTab { route: Route::Table(ty), params, disposition });
                }
            },
            NavRequest::OpenIn { route, params, disposition: Disposition::Here } => match route {
                Route::Table(ty) if params.search.is_some() => {
                    NavRequest::OpenTable { ty, search: params.search, search_cells: params.search_cells }
                }
                route => NavRequest::Push(route),
            },
            NavRequest::OpenIn { route, params, disposition } => {
                return cx.emit(WorkspaceEvent::OpenTab { route, params, disposition });
            }
            other => other,
        };
        match request {
            // Turned into one of the others, into a new tab or into a fetch, above.
            NavRequest::OpenIn { .. } | NavRequest::OpenInvolved { .. } => {}
            NavRequest::Push(route) => {
                if self.history.push(route) {
                    self.show_route(TableParams::default(), false, window, cx);
                } else {
                    self.focus_pane(window, cx);
                }
            }
            NavRequest::Replace(route) => {
                self.history.replace(route);
                self.show_route(TableParams::default(), false, window, cx);
            }
            NavRequest::OpenTable { ty, search, search_cells } => {
                self.history.push(Route::Table(ty));
                // Rebuild even when already on that table, so the search is applied.
                let force = search.is_some();
                self.show_route(TableParams { search, search_cells }, force, window, cx);
            }
            NavRequest::Back => {
                if self.history.back() {
                    self.show_route(TableParams::default(), false, window, cx);
                }
            }
            NavRequest::Forward => {
                if self.history.forward() {
                    self.show_route(TableParams::default(), false, window, cx);
                }
            }
            NavRequest::PickNamespaces => self.open_namespace_picker(window, cx),
        }
    }

    /// Makes the pane match `history.current()`. An object pane is reused across tab changes.
    fn show_route(&mut self, params: TableParams, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let route = self.history.current().clone();
        let session = self.session.clone();
        let nav = self.nav.clone();
        match (&route, &self.pane) {
            (Route::Object { r, tab }, Pane::Detail(pane, current)) if !force && r == current => {
                let tab = *tab;
                pane.update(cx, |pane, cx| pane.set_tab(tab, window, cx));
            }
            (Route::Overview, Pane::Overview(_)) if !force => {}
            (Route::Table(key), Pane::Table(pane)) if !force && pane_type(pane, cx).key == *key => {}
            (Route::Overview, _) => {
                self.pane = Pane::Overview(cx.new(|cx| OverviewView::new(session, nav, window, cx)));
            }
            (Route::Table(key), _) => {
                self.pane = match self.session.read(cx).type_by_key(key).cloned() {
                    Some(ty) => Pane::Table(cx.new(|cx| TableView::new(session, ty, params, nav, window, cx))),
                    None => Pane::Missing(format!("The server does not offer {key}.").into()),
                };
            }
            (Route::Object { r, tab }, _) => {
                let (r, tab) = (r.clone(), *tab);
                self.pane = Pane::Detail(cx.new(|cx| DetailView::new(session, r.clone(), tab, nav, window, cx)), r);
            }
        }
        self.built_epoch = self.session.read(cx).epoch();
        if let Pane::Table(pane) = &self.pane {
            let active = self.active;
            pane.update(cx, |pane, cx| pane.set_active(active, cx));
        }
        if let Pane::Detail(pane, _) = &self.pane {
            let active = self.active;
            pane.update(cx, |pane, cx| pane.set_active(active, cx));
        }
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_route(route, cx));
        if self.active && self.overlay.is_none() {
            self.focus_pane(window, cx);
        }
        cx.emit(WorkspaceEvent::Changed);
        cx.notify();
    }

    fn pane_focus(&self, cx: &App) -> FocusHandle {
        match &self.pane {
            Pane::Overview(pane) => pane.focus_handle(cx),
            Pane::Table(pane) => pane.focus_handle(cx),
            Pane::Detail(pane, _) => pane.focus_handle(cx),
            Pane::Missing(_) => self.focus_handle.clone(),
        }
    }

    /// Gives keyboard focus to the pane (the tab does this when it becomes the active one).
    pub fn focus_pane(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.pane_focus(cx), cx);
    }

    /// Keyboard focus is inside the current pane (not the sidebar or an overlay).
    pub fn pane_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.pane_focus(cx).contains_focused(window, cx)
    }

    fn pane_status(&self, cx: &App) -> PaneStatus {
        match &self.pane {
            Pane::Overview(pane) => pane.read(cx).pane_status(cx),
            Pane::Table(pane) => pane.read(cx).pane_status(cx),
            Pane::Detail(pane, _) => pane.read(cx).pane_status(cx),
            Pane::Missing(_) => PaneStatus::default(),
        }
    }

    /// What the tab shows, in a few words: the tab's title and the toolbar's.
    pub fn route_title(&self, cx: &App) -> SharedString {
        let session = self.session.read(cx);
        let kind = |key| session.type_by_key(key).map_or_else(|| key.plural.to_string(), |ty| ty.kind.to_string());
        match self.history.current() {
            Route::Overview => "Overview".into(),
            Route::Table(key) => kind(key).into(),
            Route::Object { r, .. } => match &r.namespace {
                Some(ns) => format!("{} · {ns}/{}", kind(&r.ty), r.name).into(),
                None => format!("{} · {}", kind(&r.ty), r.name).into(),
            },
        }
    }

    fn set_object_tab(&mut self, tab: ObjectTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Route::Object { r, tab: current } = self.history.current().clone()
            && current != tab
        {
            self.history.replace(Route::Object { r, tab });
            self.show_route(TableParams::default(), false, window, cx);
        }
    }

    /// Listener for the object-tab shortcuts; does nothing (and lets the key through) on
    /// other routes.
    fn tab_listener<A: gpui::Action>(
        tab: ObjectTab,
        cx: &Context<Self>,
    ) -> impl Fn(&A, &mut Window, &mut App) + 'static {
        cx.listener(move |this, _: &A, window, cx| {
            if matches!(this.history.current(), Route::Object { .. }) && this.overlay.is_none() {
                this.set_object_tab(tab, window, cx);
            } else {
                cx.propagate();
            }
        })
    }

    // ----- overlays -----

    fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.take().is_some() {
            self.focus_pane(window, cx);
            cx.notify();
        }
    }

    pub fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::Palette(..))) {
            return self.close_overlay(window, cx);
        }
        let tab = self.nav.tab_id();
        let palette = cx.new(|cx| Palette::new(self.session.clone(), tab, window, cx));
        let subscription =
            cx.subscribe_in(&palette, window, |this: &mut Self, _, event: &PaletteEvent, window, cx| match event {
                PaletteEvent::Dismissed => this.close_overlay(window, cx),
                PaletteEvent::Chosen(choice) => {
                    let choice = choice.clone();
                    this.close_overlay(window, cx);
                    this.run_choice(choice, window, cx);
                }
                // A middle click on a result: only what navigates can be opened in a new tab.
                PaletteEvent::ChosenIn(choice, disposition) => {
                    if let Some((route, params)) = choice.link() {
                        let disposition = *disposition;
                        this.close_overlay(window, cx);
                        this.nav.open_in(route, params, disposition, cx);
                    }
                }
            });
        palette.update(cx, |palette, cx| palette.focus(window, cx));
        self.overlay = Some(Overlay::Palette(palette, subscription));
        cx.notify();
    }

    pub fn open_namespace_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::Namespaces(..))) {
            return self.close_overlay(window, cx);
        }
        let picker = cx.new(|cx| NamespacePicker::new(self.session.clone(), window, cx));
        let subscription = cx.subscribe_in(
            &picker,
            window,
            |this: &mut Self, _, event: &NamespacePickerEvent, window, cx| match event {
                NamespacePickerEvent::Dismissed => this.close_overlay(window, cx),
                NamespacePickerEvent::Apply(selection) => {
                    let selection = selection.clone();
                    this.close_overlay(window, cx);
                    this.select_namespaces(selection, cx);
                }
            },
        );
        picker.update(cx, |picker, cx| picker.focus(window, cx));
        self.overlay = Some(Overlay::Namespaces(picker, subscription));
        cx.notify();
    }

    fn run_choice(&mut self, choice: PaletteChoice, window: &mut Window, cx: &mut Context<Self>) {
        match choice {
            PaletteChoice::Table { key, search } => self.nav.open_table(key, search, cx),
            PaletteChoice::Namespace(ns) => self.select_namespaces(Some(HashSet::from([ns])), cx),
            PaletteChoice::Tab(id) => cx.emit(WorkspaceEvent::Command(TabCommand::Activate(id))),
            PaletteChoice::NewTabOn(target) => {
                cx.emit(WorkspaceEvent::Command(TabCommand::OpenCluster(Some(target))));
            }
            PaletteChoice::Command(command) => match command {
                PaletteCommand::NewClusterTab => cx.emit(WorkspaceEvent::Command(TabCommand::OpenCluster(None))),
                PaletteCommand::ClusterSettings => cx.emit(WorkspaceEvent::Command(TabCommand::ClusterSettings)),
                PaletteCommand::GroupTabsByCluster => cx.emit(WorkspaceEvent::Command(TabCommand::GroupByCluster)),
                PaletteCommand::GoToOverview => self.nav.navigate(Route::Overview, cx),
                PaletteCommand::PickNamespaces => self.open_namespace_picker(window, cx),
                PaletteCommand::AllNamespaces => self.select_namespaces(None, cx),
                PaletteCommand::SwitchCluster => cx.emit(WorkspaceEvent::SwitchCluster(None)),
                PaletteCommand::RefreshDiscovery => self.session.update(cx, |s, cx| s.refresh_discovery(cx)),
                PaletteCommand::ToggleDebugHud => self.toggle_hud(cx),
                PaletteCommand::ToggleSidebar => self.toggle_sidebar(cx),
                PaletteCommand::CycleTheme => cx.emit(WorkspaceEvent::CycleTheme),
            },
        }
    }

    pub fn toggle_hud(&mut self, cx: &mut Context<Self>) {
        self.hud = match self.hud.take() {
            Some(_) => None,
            None => Some(cx.new(|cx| DebugHud::new(self.session.clone(), cx))),
        };
        cx.notify();
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        cx.emit(WorkspaceEvent::Changed);
        cx.notify();
    }

    /// `cmd-enter`: whatever `enter` opens from where focus is goes to a new tab. The focused
    /// element is sent a plain [`Confirm`]; the navigation that asks for is redirected the
    /// moment it is requested (see [`Navigator::redirect_next`]), whether the element makes
    /// the request itself (a table row, the sidebar) or this workspace does on its behalf once
    /// the key has been dealt with (the palette's choice).
    fn confirm_in(&mut self, disposition: Disposition, window: &mut Window, cx: &mut Context<Self>) {
        let Some(focus) = window.focused(cx) else { return };
        let nav = self.nav.clone();
        window.defer(cx, move |window, cx| {
            nav.redirect_next(Some(disposition));
            focus.dispatch_action(&Confirm, window, cx);
            // After everything the key set in motion: a confirm that opened nothing must not
            // redirect whatever navigation comes next.
            cx.defer(move |cx| cx.defer(move |_| nav.redirect_next(None)));
        });
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.is_some() {
            self.close_overlay(window, cx);
        } else if !self.pane_focus(cx).contains_focused(window, cx) {
            self.focus_pane(window, cx);
        } else {
            self.nav.back(cx);
        }
    }

    /// `/` that the pane did not handle. A pane without a search of its own (the overview)
    /// gets the sidebar's; pressed outside a pane that has one, focus moves into the pane and
    /// the action is sent again.
    fn forward_focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.is_some() {
            return;
        }
        if matches!(self.pane, Pane::Overview(_) | Pane::Missing(_)) {
            return self.sidebar.update(cx, |sidebar, cx| sidebar.focus_search(window, cx));
        }
        let focus = self.pane_focus(cx);
        if !focus.contains_focused(window, cx) {
            window.focus(&focus, cx);
            window.defer(cx, move |window, cx| focus.dispatch_action(&FocusSearch, window, cx));
        }
    }

    // ----- rendering -----

    /// Sets the global namespace selection (`None` = all namespaces).
    fn select_namespaces(&mut self, selection: Option<HashSet<Arc<str>>>, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.set_selected_namespaces(selection, cx));
    }

    /// The window's one namespace selector: the current selection, opening the picker, with a
    /// one-click clear while a selection is active. Always visible, whatever the pane.
    fn render_namespace_selector(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let session = self.session.read(cx);
        let selected = session.selected_namespaces();
        let active = selected.is_some();
        let single = selected.is_some_and(|set| set.len() == 1);
        let label = session.namespace_summary();
        let tip: SharedString = match selected {
            None => "Showing all namespaces, in every view. Click to select namespaces".into(),
            Some(set) => {
                format!("Every namespaced view shows only: {}", namespace_names_summary(set, NAMESPACE_TIP_LIMIT))
                    .into()
            }
        };
        let (border, background, color) = if active {
            (theme.primary.opacity(0.6), theme.primary.opacity(0.12), theme.foreground)
        } else {
            (theme.border, gpui::transparent_black(), theme.muted_foreground)
        };
        let hover = theme.list_hover;
        let family = mono(cx);
        let name = div().min_w_0().truncate().child(label);
        let clear = active.then(|| {
            div()
                .id("namespace-selector-clear")
                .flex_none()
                .px_1()
                .h_full()
                .flex()
                .items_center()
                .rounded_r(theme.radius)
                .border_l_1()
                .border_color(border)
                .hover(move |style| style.bg(hover))
                .child(Icon::new(IconName::Close).xsmall())
                .tooltip(tooltip_with_key("Show all namespaces", keys::ALL_NAMESPACES))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.select_namespaces(None, cx);
                }))
        });
        h_flex()
            .id("namespace-selector")
            .flex_none()
            .max_w(px(300.))
            .h(px(22.))
            .rounded(theme.radius)
            .border_1()
            .border_color(border)
            .bg(background)
            .text_xs()
            .text_color(color)
            .child(
                h_flex()
                    .id("namespace-selector-open")
                    .min_w_0()
                    .h_full()
                    .gap_1p5()
                    .px_2()
                    .rounded_l(theme.radius)
                    .rounded_r(if active { px(0.) } else { theme.radius })
                    .hover(move |style| style.bg(hover))
                    // "payments" alone could be anything; the summaries name themselves.
                    .children(single.then(|| div().flex_none().text_color(theme.muted_foreground).child("Namespace")))
                    // A namespace name reads as one in the monospace face; the summaries do not.
                    .child(if single { name.font_family(family) } else { name })
                    .child(Icon::new(IconName::ChevronDown).xsmall().text_color(theme.muted_foreground))
                    .tooltip(tooltip_with_key(tip, keys::NAMESPACES))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| this.open_namespace_picker(window, cx))),
            )
            .children(clear)
    }

    /// How this tab's cluster is shown: its colour, alias and caution mark.
    pub fn cluster_identity(&self, cx: &App) -> ClusterIdentity {
        let session = self.session.read(cx);
        ClusterIdentity::of(session.prefs_key(), session.session().display_name(), cx)
    }

    /// Which cluster this tab is on, always in view: the cluster's marker (hollow while the
    /// session is lost), its alias or name, and the caution mark with its word. Opens the
    /// cluster's settings.
    fn render_cluster_chip(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let identity = self.cluster_identity(cx);
        let session = self.session.read(cx);
        let lost = session.lost().is_some();
        let state = match (lost, session.reconnect_state()) {
            (false, _) => "live",
            (true, ReconnectState::Running(_)) => "reconnecting",
            (true, _) => "session lost",
        };
        let caution = if identity.caution { " — marked caution" } else { "" };
        let tip = format!(
            "Cluster: {} — {state}{caution}\n{} / {}\n{}\nClick for the cluster's alias, colour and caution mark",
            identity.full_name(),
            session.target().provider_id,
            session.target().cluster_id,
            session.session().detail(),
        );
        let hover = theme.list_hover;
        h_flex()
            .id("cluster-chip")
            .flex_none()
            .max_w(px(260.))
            .h(px(22.))
            .ml_1()
            .px_1p5()
            .rounded(theme.radius)
            .border_1()
            .border_color(if identity.caution { theme.warning.opacity(0.6) } else { theme.border })
            .text_xs()
            .hover(move |style| style.bg(hover))
            .child(cluster_identity::chip(&identity, lost, cx))
            .tooltip(tooltip(tip))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceEvent::Command(TabCommand::ClusterSettings))))
    }

    /// The row under the window's tab strip: this tab's navigation and namespace selection.
    fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let nav_button = |id: &'static str, icon: IconName, enabled: bool| {
            Button::new(id).icon(icon).ghost().xsmall().disabled(!enabled)
        };
        h_flex()
            .id("workspace-toolbar")
            .h(TOOLBAR_HEIGHT)
            .flex_none()
            .w_full()
            .gap_1()
            .px_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        nav_button("toggle-sidebar", IconName::PanelLeft, true)
                            .tooltip_with_action("Toggle sidebar", &ToggleSidebar, Some(WORKSPACE_CONTEXT))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                    )
                    .child(
                        nav_button("back", IconName::ArrowLeft, self.history.can_go_back())
                            .tooltip_with_action("Back", &GoBack, Some(WORKSPACE_CONTEXT))
                            .on_click(cx.listener(|this, _, _, cx| this.nav.back(cx))),
                    )
                    .child(
                        nav_button("forward", IconName::ArrowRight, self.history.can_go_forward())
                            .tooltip_with_action("Forward", &GoForward, Some(WORKSPACE_CONTEXT))
                            .on_click(cx.listener(|this, _, _, cx| this.nav.forward(cx))),
                    )
                    .child(self.render_cluster_chip(cx))
                    .child(
                        div()
                            .pl_1()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.route_title(cx)),
                    )
                    .child(self.render_namespace_selector(cx))
                    .child(
                        h_flex()
                            .id("open-palette")
                            .gap_1p5()
                            .px_2()
                            .h(px(22.))
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Jump to…")
                            .child(kbd(keys::PALETTE))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx))),
                    ),
            )
    }

    fn render_banner(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let theme = cx.theme();
        let session = self.session.read(cx);
        let lost = session.lost()?.message.clone();
        let (running, failure) = match session.reconnect_state() {
            ReconnectState::Idle => (None, None),
            ReconnectState::Running(stage) => (Some(stage.label()), None),
            ReconnectState::Failed(error) => (None, Some(error.clone())),
        };
        Some(
            v_flex()
                .px_3()
                .py_1p5()
                .gap_1()
                .bg(theme.warning.opacity(0.14))
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(status_dot(kuboid_core::dashboard::Tone::Warn, cx))
                        .child(div().font_weight(FontWeight::MEDIUM).flex_none().child("Session lost"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(SharedString::from(lost)),
                        )
                        .children(running.map(|label| {
                            h_flex().gap_1p5().text_xs().child(spinner()).child(SharedString::from(label))
                        }))
                        .child(
                            Button::new("reconnect")
                                .label("Reconnect")
                                .small()
                                .primary()
                                .disabled(running.is_some())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.session.update(cx, |s, cx| s.reconnect(cx));
                                })),
                        ),
                )
                .children(failure.map(|error| error_text(error, cx))),
        )
    }

    fn render_status_bar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let status = self.pane_status(cx);
        let session = self.session.read(cx);
        let rows: Option<SharedString> = status.rows.map(|(visible, total)| {
            if visible == total { format!("{total} rows") } else { format!("{visible} of {total} rows") }.into()
        });
        let discovery: Option<SharedString> = match session.discovery() {
            DiscoveryState::Failed(error) => Some(format!("API discovery failed: {}", error.message).into()),
            DiscoveryState::Refreshing => Some("Refreshing API resources…".into()),
            DiscoveryState::Idle => None,
        };
        let tone = conn_tone(status.state);
        let state_tip: SharedString = status.detail.clone().unwrap_or_else(|| status.state.label().into());
        h_flex()
            .h(px(24.))
            .flex_none()
            .px_2()
            .gap_3()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.status_bar)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .id("connection-state")
                    .gap_1p5()
                    .child(status_dot(tone, cx))
                    .child(div().text_color(tone_color(tone, cx)).child(status.state.label()))
                    .tooltip(tooltip(state_tip)),
            )
            .children(rows)
            .children(discovery)
            .child(div().flex_1())
            .children(crate::debug_hud::summary(self.hud.as_ref(), cx))
    }

    fn render_pane(&self, cx: &Context<Self>) -> gpui::AnyElement {
        match &self.pane {
            Pane::Overview(pane) => pane.clone().into_any_element(),
            Pane::Table(pane) => pane.clone().into_any_element(),
            Pane::Detail(pane, _) => pane.clone().into_any_element(),
            Pane::Missing(message) => {
                error_state(
                    "Unknown resource type",
                    message.clone(),
                    Some("It may have been removed. Refresh API resources or pick another type.".into()),
                    cx,
                )
                .child(
                    Button::new("refresh-missing").label("Refresh API resources").small().outline().on_click(
                        cx.listener(|this, _, _, cx| this.session.update(cx, |s, cx| s.refresh_discovery(cx))),
                    ),
                )
                .into_any_element()
            }
        }
    }

    fn render_overlay(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let theme = cx.theme();
        let content = match self.overlay.as_ref()? {
            Overlay::Palette(palette, _) => palette.clone().into_any_element(),
            Overlay::Namespaces(picker, _) => picker.clone().into_any_element(),
        };
        Some(
            div()
                .id("overlay-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(88.))
                .bg(theme.overlay)
                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.close_overlay(window, cx)))
                .child(
                    div()
                        .id("overlay-panel")
                        .occlude()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.popover)
                        .text_color(theme.popover_foreground)
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(content),
                ),
        )
    }
}

fn pane_type<'a>(pane: &Entity<TableView>, cx: &'a App) -> &'a ResourceType {
    pane.read(cx).resource_type()
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui_stats::count_render();
        // Heals a replaced session whose event this tab missed (it was between two windows).
        self.refresh_if_stale(window, cx);
        if self.active && window.focused(cx).is_none() {
            self.focus_pane(window, cx);
        }
        let theme = cx.theme();
        let content = v_flex()
            .size_full()
            .min_w_0()
            .children(self.render_banner(cx))
            .child(div().flex_1().min_h_0().child(self.render_pane(cx)))
            .child(self.render_status_bar(cx));
        v_flex()
            .id("workspace")
            .key_context(WORKSPACE_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &OpenPalette, window, cx| this.open_palette(window, cx)))
            .on_action(cx.listener(|this, _: &PickNamespaces, window, cx| this.open_namespace_picker(window, cx)))
            .on_action(cx.listener(|this, _: &AllNamespaces, _, cx| this.select_namespaces(None, cx)))
            .on_action(cx.listener(|this, _: &RefreshDiscovery, _, cx| {
                this.session.update(cx, |s, cx| s.refresh_discovery(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleDebugHud, _, cx| this.toggle_hud(cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
            .on_action(cx.listener(|this, _: &GoBack, _, cx| this.nav.back(cx)))
            .on_action(cx.listener(|this, _: &GoForward, _, cx| this.nav.forward(cx)))
            .on_action(cx.listener(|this, _: &GoToOverview, _, cx| this.nav.navigate(Route::Overview, cx)))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| this.cancel(window, cx)))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| this.forward_focus_search(window, cx)))
            .on_action(cx.listener(|this, _: &ConfirmInNewTab, window, cx| {
                this.confirm_in(Disposition::NewBackgroundTab, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ConfirmInNewForegroundTab, window, cx| {
                this.confirm_in(Disposition::NewForegroundTab, window, cx);
            }))
            .on_action(Self::tab_listener::<ObjectTab1>(ObjectTab::Overview, cx))
            .on_action(Self::tab_listener::<ObjectTab2>(ObjectTab::Yaml, cx))
            .on_action(Self::tab_listener::<ObjectTab3>(ObjectTab::Events, cx))
            .on_action(Self::tab_listener::<JumpToYaml>(ObjectTab::Yaml, cx))
            .relative()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_toolbar(cx))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("workspace-split")
                        .with_state(&self.split)
                        .child(
                            resizable_panel()
                                .size(self.initial_sidebar_width)
                                .size_range(px(180.)..px(520.))
                                .visible(!self.sidebar_collapsed)
                                // Drawn from its cache unless the sidebar itself changed:
                                // store updates repaint the pane many times a second.
                                .child(
                                    AnyView::from(self.sidebar.clone()).cached(StyleRefinement::default().size_full()),
                                ),
                        )
                        .child(resizable_panel().child(content)),
                ),
            )
            .children(self.hud.clone().map(|hud| div().absolute().bottom(px(36.)).right(px(12.)).child(hud)))
            .children(self.render_overlay(cx))
    }
}
