//! `WindowShell`: the root view of every window. It owns the window's tabs, draws the tab strip
//! in the title bar and shows the active tab; tab, window and app-level commands land here.
//!
//! Anything that involves another window (moving a tab, reopening a closed one, a new window)
//! goes through [`Windows`] from `cx.defer`, when no window is being updated.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, CursorStyle, DispatchPhase, DisplayId,
    DragMoveEvent, Entity, FocusHandle, Focusable, InteractiveElement as _, IntoElement, MouseButton, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Point, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, WindowBounds, WindowId, canvas,
    div, point, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, Theme, TitleBar, h_flex};

use crate::actions::{
    APP_CONTEXT, CloseClusterTabs, CloseOtherTabs, CloseTab, CloseTabsToRight, CloseWindow, ClusterSettings,
    CycleTheme, DuplicateTab, GroupTabsByCluster, MoveTabLeft, MoveTabRight, MoveTabToNewWindow, NewClusterTab, NewTab,
    NewWindow, NextTab, PrevTab, ReopenClosedTab, SelectLastTab, SelectTab1, SelectTab2, SelectTab3, SelectTab4,
    SelectTab5, SelectTab6, SelectTab7, SelectTab8, keys,
};
use crate::cluster_identity::{self, ClusterIdentity, OpenTabs, TabSummary, group_edges, grouped_order};
use crate::cluster_settings::{self, ClusterSettingsEvent};
use crate::components::{spinner, tooltip, tooltip_with_key};
use crate::nav::{Disposition, TabId};
use crate::persist::{Persist, SavedBounds, SavedMode, SavedTab, SavedTarget, SavedWindow};
use crate::session_state::ConnectTarget;
use crate::tab::{OpenTab, Tab, TabCommand, TabEvent, TabInit, TabKind, TabState, TabTitle};
use crate::tab_drag::{
    Displays, DragState, DraggedTab, Drop, Hover, Over, StripGeometry, TabDrag, TabGhost, WindowGeo, autoscroll,
    dragging, drop_outcome, resolve_hover, tear_off_bounds,
};
use crate::tab_list::TabList;
use crate::theme::{ThemePref, apply_theme};
use crate::windows::{CASCADE, Closed, MoveTo, Moving, Placement, Windows};

const TAB_MAX_WIDTH: Pixels = px(220.);
const TAB_MIN_WIDTH: Pixels = px(96.);
const TAB_HEIGHT: Pixels = px(28.);

/// What a new window starts with.
pub enum ShellInit {
    /// The first window: a cluster picker, connecting to `KUBOID_DEMO` at once when that is set.
    Launch,
    /// One new tab.
    Tab(TabInit),
    /// Restored tabs: none connects before it is shown.
    Tabs { saved: Vec<SavedTab>, active: usize },
    /// A live tab moved here from another window (a cluster picker if it vanished on the way).
    Adopt(Option<Entity<Tab>>),
}

/// Where in the strip a new tab goes.
#[derive(Clone, Copy)]
pub enum Place {
    At(usize),
    /// After the tab at this index and the tabs it has opened so far.
    After(usize),
    End,
}

struct TabSlot {
    id: TabId,
    tab: Entity<Tab>,
    _events: Subscription,
}

/// Where the window is, as last reported: read when the layout is saved, which can happen while
/// the window itself cannot be asked.
#[derive(Clone, Default, PartialEq)]
struct Placed {
    bounds: SavedBounds,
    mode: SavedMode,
    display: Option<String>,
    /// The frame and display as the drag needs them: display-local, by id.
    frame: Bounds<Pixels>,
    display_id: Option<DisplayId>,
    /// Some of the window is on screen: not minimized, on another Space or wholly covered.
    visible: bool,
}

impl Placed {
    fn read(window: &Window, cx: &App) -> Self {
        let (bounds, mode) = match window.window_bounds() {
            WindowBounds::Windowed(bounds) => (bounds, SavedMode::Windowed),
            WindowBounds::Maximized(bounds) => (bounds, SavedMode::Maximized),
            WindowBounds::Fullscreen(bounds) => (bounds, SavedMode::Fullscreen),
        };
        Self {
            bounds: SavedBounds {
                x: bounds.origin.x.into(),
                y: bounds.origin.y.into(),
                width: bounds.size.width.into(),
                height: bounds.size.height.into(),
            },
            mode,
            display: window.display(cx).and_then(|display| display.uuid().ok()).map(|uuid| uuid.to_string()),
            frame: window.bounds(),
            display_id: window.display(cx).map(|display| display.id()),
            visible: window.is_visible(),
        }
    }
}

pub struct WindowShell {
    tabs: TabList<TabSlot>,
    strip_scroll: ScrollHandle,
    placed: Placed,
    /// The cluster settings form, shown over the active tab.
    settings: Option<(Entity<cluster_settings::ClusterSettings>, Subscription)>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl WindowShell {
    pub fn new(init: ShellInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.observe_window_appearance(window, |_, window, cx| {
                if Persist::get(cx).theme == ThemePref::System {
                    Theme::sync_system_appearance(Some(window), cx);
                }
            }),
            cx.observe_window_bounds(window, |this, window, cx| {
                // Reported for more than a move or a resize: only a change is worth saving.
                let placed = Placed::read(window, cx);
                if placed != this.placed {
                    this.placed = placed;
                    Windows::schedule_save(cx);
                }
            }),
            cx.observe_window_visibility(window, |this, visibility, _, _| {
                this.placed.visible = visibility.is_visible();
            }),
            // A drag in any window changes what every strip draws.
            cx.observe_global::<TabDrag>(|_, cx| cx.notify()),
            // So does a tab of another cluster opening or closing in any window: from then on
            // (or no longer) every tab names its cluster.
            cx.observe_global::<OpenTabs>(|_, cx| cx.notify()),
        ];
        if Persist::get(cx).theme == ThemePref::System {
            Theme::sync_system_appearance(Some(window), cx);
        }
        let mut this = Self {
            tabs: TabList::default(),
            strip_scroll: ScrollHandle::new(),
            placed: Placed::read(window, cx),
            settings: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        let picker = TabInit::Picker { autoconnect: None };
        match init {
            ShellInit::Launch => {
                // Development and self-test: skip the cluster picker.
                let demo = std::env::var("KUBOID_DEMO").ok().filter(|id| !id.is_empty());
                let autoconnect = demo.map(|id| ConnectTarget::by_id("demo", &id));
                this.open_tab(TabInit::Picker { autoconnect }, Place::End, true, window, cx);
            }
            ShellInit::Tab(init) => {
                this.open_tab(init, Place::End, true, window, cx);
            }
            ShellInit::Tabs { saved, active } if !saved.is_empty() => {
                for tab in saved {
                    this.open_tab(TabInit::Saved(tab), Place::End, false, window, cx);
                }
                this.tabs.activate(active.min(this.tabs.len() - 1));
                this.after_activation(window, cx);
            }
            ShellInit::Tabs { .. } | ShellInit::Adopt(None) => {
                this.open_tab(picker, Place::End, true, window, cx);
            }
            ShellInit::Adopt(Some(tab)) => this.adopt(tab, 0, window, cx),
        }
        this
    }

    // ----- accessors (also used by the self-test and by `Windows`) -----

    pub fn active_tab(&self) -> Option<&Entity<Tab>> {
        self.tabs.active_item().map(|slot| &slot.tab)
    }

    pub fn active_index(&self) -> usize {
        self.tabs.active()
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub fn tabs(&self) -> impl Iterator<Item = &Entity<Tab>> {
        self.tabs.iter().map(|slot| &slot.tab)
    }

    pub fn tab_ids(&self) -> Vec<TabId> {
        self.tabs.iter().map(|slot| slot.id).collect()
    }

    pub fn index_of(&self, id: TabId) -> Option<usize> {
        self.tabs.position(|slot| slot.id == id)
    }

    /// Whether some of this window is on screen, as last reported (see `Placed::visible`).
    pub fn on_screen(&self) -> bool {
        self.placed.visible
    }

    /// The strip as last painted, in this window's coordinates.
    pub fn strip_geometry(&self) -> StripGeometry {
        let bounds = self.strip_scroll.bounds();
        let first = self.strip_scroll.bounds_for_item(0);
        StripGeometry {
            bounds,
            tab_width: first.map_or(px(0.), |first| first.size.width),
            // Item bounds are laid out before the scroll offset is applied.
            scroll_x: first.map_or(px(0.), |first| first.left() - bounds.left() + self.strip_scroll.offset().x),
            tabs: self.tabs.len(),
        }
    }

    /// This window as a drag in another window sees it.
    pub(crate) fn geo(&self, id: WindowId) -> WindowGeo {
        WindowGeo {
            id,
            display: self.placed.display_id,
            frame: self.placed.frame,
            strip: self.strip_geometry(),
            visible: self.placed.visible,
        }
    }

    /// This window and its tabs, for the state file and for "reopen closed window".
    pub fn saved_window(&self, cx: &App) -> SavedWindow {
        SavedWindow {
            bounds: self.placed.bounds,
            mode: self.placed.mode,
            display: self.placed.display.clone(),
            active: self.tabs.active(),
            tabs: self.tabs.iter().map(|slot| slot.tab.read(cx).to_saved(cx)).collect(),
        }
    }

    // ----- tabs -----

    /// Adds a tab. With `activate` it becomes the active one; otherwise it stays in the
    /// background (and a restored tab stays unconnected).
    pub fn open_tab(
        &mut self,
        init: TabInit,
        place: Place,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabId {
        let id = Windows::next_tab_id(cx);
        let tab = cx.new(|cx| Tab::new(id, init, window, cx));
        self.insert(tab, place, activate, window, cx);
        id
    }

    fn insert(&mut self, tab: Entity<Tab>, place: Place, activate: bool, window: &mut Window, cx: &mut Context<Self>) {
        let events = cx.subscribe_in(&tab, window, Self::on_tab_event);
        let previous = self.active_tab().cloned();
        let slot = TabSlot { id: tab.read(cx).id(), tab, _events: events };
        match place {
            Place::At(index) => self.tabs.insert(index, slot, activate),
            Place::After(opener) => self.tabs.insert_after(opener, slot, activate),
            Place::End => self.tabs.insert(usize::MAX, slot, activate),
        };
        if activate {
            if let Some(previous) = previous {
                previous.update(cx, |tab, cx| tab.deactivate(window, cx));
            }
            self.after_activation(window, cx);
        }
        Windows::schedule_save(cx);
        cx.notify();
    }

    /// The active tab changed: wake it, show it, name the window after it.
    fn after_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The settings form belongs to the tab it was opened from.
        self.settings = None;
        if let Some(tab) = self.active_tab().cloned() {
            tab.update(cx, |tab, cx| tab.activate(window, cx));
        }
        self.strip_scroll.scroll_to_item(self.tabs.active());
        self.sync_title(window, cx);
        Windows::schedule_save(cx);
        cx.notify();
    }

    fn sync_title(&self, window: &mut Window, cx: &App) {
        let title = self.active_tab().map(|tab| tab.read(cx).title().clone());
        let title = title.map_or_else(|| "Kuboid".to_string(), |title| title.window_title(title.identity(cx).as_ref()));
        window.set_window_title(&title);
    }

    // ----- clusters -----

    /// The cluster of every tab, left to right, by its key; `None` for a tab on no cluster.
    pub fn cluster_keys(&self, cx: &App) -> Vec<Option<SharedString>> {
        self.tabs.iter().map(|slot| slot.tab.read(cx).title().key.clone()).collect()
    }

    /// Tells the app which tabs this window has (see [`OpenTabs`]); only a change is written.
    fn publish(&self, window: &Window, cx: &mut App) {
        let id = window.window_handle().window_id();
        let active = self.tabs.active();
        let tabs = self.tabs.iter().enumerate().map(|(index, slot)| TabSummary {
            id: slot.id,
            window: id,
            active: index == active,
            title: slot.tab.read(cx).title().clone(),
        });
        let tabs: Vec<TabSummary> = tabs.collect();
        OpenTabs::publish(id, tabs, cx);
    }

    /// Sorts the strip so that each cluster's tabs sit together, clusters in the order of their
    /// first tab. The tab being shown stays the one being shown.
    pub(crate) fn group_by_cluster(&mut self, cx: &mut Context<Self>) {
        let order = grouped_order(&self.cluster_keys(cx));
        if self.tabs.reorder(&order) {
            self.strip_scroll.scroll_to_item(self.tabs.active());
            Windows::schedule_save(cx);
            cx.notify();
        }
    }

    /// Closes every tab of this window that is on the cluster of the tab `id`; when that is
    /// every tab, the window (which can be reopened as a whole).
    pub(crate) fn close_cluster_of(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let keys = self.cluster_keys(cx);
        let Some(key) = self.index_of(id).and_then(|index| keys[index].clone()) else { return };
        let on_it = |index: usize| keys.get(index).is_some_and(|other| other.as_ref() == Some(&key));
        if (0..keys.len()).all(on_it) {
            return self.close_window(window, cx);
        }
        self.close_where(on_it, window, cx);
    }

    /// A new tab on `target`'s cluster, shown at once: attached to the cluster's live session
    /// when it has one (nothing is authenticated again), connected through the picker
    /// otherwise. `None`: a tab on the cluster picker.
    pub(crate) fn open_cluster_tab(
        &mut self,
        target: Option<SavedTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabId {
        let init = match target {
            // A tab "restored" to that cluster at its overview: waking it takes whatever
            // session the cluster has or is getting, and never re-targets one.
            Some(target) => TabInit::Saved(SavedTab { target: Some(target), ..SavedTab::default() }),
            None => TabInit::Picker { autoconnect: None },
        };
        self.open_tab(init, Place::End, true, window, cx)
    }

    /// Shows the settings (alias, colour, caution mark) of the cluster of the tab `id`.
    pub(crate) fn open_cluster_settings(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.index_of(id).and_then(|index| self.tabs.get(index)).map(|slot| slot.tab.read(cx).title());
        let Some((key, name)) = title.and_then(|title| Some((title.key.clone()?, title.cluster.clone()?))) else {
            return;
        };
        let view = cx.new(|cx| cluster_settings::ClusterSettings::new(key, name, window, cx));
        let done = cx.subscribe_in(&view, window, |this: &mut Self, _, _: &ClusterSettingsEvent, window, cx| {
            this.close_cluster_settings(window, cx);
        });
        view.update(cx, |view, cx| view.focus(window, cx));
        self.settings = Some((view, done));
        cx.notify();
    }

    fn close_cluster_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.take().is_some() {
            if let Some(tab) = self.active_tab().cloned() {
                tab.update(cx, |tab, cx| tab.focus_content(window, cx));
            }
            // The window is named after the cluster's alias.
            self.sync_title(window, cx);
            cx.notify();
        }
    }

    /// The cluster settings form, while it is shown (self-test).
    pub fn cluster_settings(&self) -> Option<&Entity<cluster_settings::ClusterSettings>> {
        self.settings.as_ref().map(|(view, _)| view)
    }

    pub fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let previous = self.active_tab().cloned();
        if !self.tabs.activate(index) {
            return;
        }
        if let Some(previous) = previous {
            previous.update(cx, |tab, cx| tab.deactivate(window, cx));
        }
        self.after_activation(window, cx);
    }

    fn activate_id(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.index_of(id) {
            self.activate(index, window, cx);
        }
    }

    /// Closes the tab at `index`, remembering it for "reopen closed tab". Closing the last tab
    /// closes the window.
    pub fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(slot) = self.tabs.get(index) else { return };
        if self.tabs.len() == 1 {
            return self.close_window(window, cx);
        }
        let saved = slot.tab.read(cx).to_saved(cx);
        Windows::push_closed(Closed::Tab { saved, window: window.window_handle().window_id(), index }, cx);
        self.remove(index, window, cx);
    }

    fn close_id(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.index_of(id) {
            self.close_tab(index, window, cx);
        }
    }

    /// Takes the tab at `index` out of the strip and hands it back; a neighbour takes over when
    /// it was the active one. Never closes the window.
    fn remove(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> Entity<Tab> {
        let was_active = index == self.tabs.active();
        let slot = self.tabs.remove(index);
        // The tab was closed or moved away by a key while it was being dragged: the drag is
        // over, there is nothing left to drop.
        if cx.global::<TabDrag>().0.as_ref().is_some_and(|drag| drag.tab == slot.id) {
            cx.global_mut::<TabDrag>().0 = None;
            cx.stop_active_drag(window);
        }
        slot.tab.update(cx, |tab, cx| tab.deactivate(window, cx));
        if was_active && !self.tabs.is_empty() {
            self.after_activation(window, cx);
        }
        Windows::schedule_save(cx);
        cx.notify();
        // Dropping the last handle on a closed tab lets go of its share in the session.
        slot.tab
    }

    /// Closes every tab but the active one.
    pub(crate) fn close_others(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let keep = self.tabs.active();
        self.close_where(|index| index != keep, window, cx);
    }

    /// Closes every tab but `id` (the tab's context menu; `id` need not be the active tab).
    pub(crate) fn close_others_of(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(keep) = self.index_of(id) else { return };
        self.close_where(|index| index != keep, window, cx);
    }

    /// Closes every tab to the right of `id`.
    pub(crate) fn close_right_of(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(keep) = self.index_of(id) else { return };
        self.close_where(|index| index > keep, window, cx);
    }

    /// Closes every tab `close` picks (by its index now); at least one tab stays. The tab that
    /// is active afterwards is shown first: closing the active tab would otherwise show, and
    /// so connect, each neighbour in turn only to close it a moment later.
    fn close_where(&mut self, close: impl Fn(usize) -> bool, window: &mut Window, cx: &mut Context<Self>) {
        let keep = self.tabs.survivor(&close);
        self.activate(keep, window, cx);
        // Right to left, so that the indices below the one being closed still hold.
        for index in (0..self.tabs.len()).rev() {
            if close(index) && index != self.tabs.active() {
                self.close_tab(index, window, cx);
            }
        }
    }

    /// Closes the window with all its tabs, remembering it for "reopen closed tab" (or, when
    /// it is the last window, for the next start).
    pub fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        Windows::window_closing(window.window_handle().window_id(), self.saved_window(cx), cx);
        window.remove_window();
    }

    /// Takes a live tab out of this window, to be adopted by another. The window stays open
    /// even when this was its last tab: the caller closes it once the tab has arrived.
    pub(crate) fn detach(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) -> Option<Entity<Tab>> {
        let index = self.index_of(id)?;
        Some(self.remove(index, window, cx))
    }

    /// Takes in a live tab from another window at `index` and shows it.
    pub(crate) fn adopt(&mut self, tab: Entity<Tab>, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        tab.update(cx, |tab, cx| tab.rehome(window, cx));
        self.insert(tab, Place::At(index), true, window, cx);
    }

    /// Takes in a tab that arrives from another window, or comes back to this one, at `index`
    /// (clamped), and shows it.
    pub(crate) fn receive(&mut self, moving: Moving, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let index = index.min(self.tabs.len());
        match moving {
            Moving::Live(tab) => self.adopt(tab, index, window, cx),
            Moving::Saved(saved) => {
                self.open_tab(TabInit::Saved(saved), Place::At(index), true, window, cx);
            }
        }
    }

    fn move_active(&mut self, right: bool, cx: &mut Context<Self>) {
        let from = self.tabs.active();
        let to = if right { from + 1 } else { from.saturating_sub(1) };
        self.tabs.move_to(from, to);
        self.strip_scroll.scroll_to_item(self.tabs.active());
        Windows::schedule_save(cx);
        cx.notify();
    }

    fn on_tab_event(&mut self, tab: &Entity<Tab>, event: &TabEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            TabEvent::Changed => {
                self.sync_title(window, cx);
                Windows::schedule_save(cx);
                cx.notify();
            }
            TabEvent::CycleTheme => self.cycle_theme(window, cx),
            TabEvent::Open(open) => {
                let open = OpenTab {
                    lease: open.lease.clone(),
                    route: open.route.clone(),
                    params: open.params.clone(),
                    disposition: open.disposition,
                    chrome: open.chrome,
                };
                let opener = self.index_of(tab.read(cx).id()).unwrap_or(self.tabs.active());
                match open.disposition {
                    Disposition::Here => {}
                    Disposition::NewBackgroundTab => {
                        self.open_tab(open.into_init(), Place::After(opener), false, window, cx);
                    }
                    Disposition::NewForegroundTab => {
                        self.open_tab(open.into_init(), Place::After(opener), true, window, cx);
                    }
                    Disposition::NewWindow => self.open_window(open.into_init(), window, cx),
                }
            }
            TabEvent::Command(command) => match command.clone() {
                // The tab may be in another window, which cannot be reached from inside this
                // one's update.
                TabCommand::Activate(id) => cx.defer(move |cx| Windows::activate_tab(id, cx)),
                TabCommand::OpenCluster(target) => {
                    self.open_cluster_tab(target, window, cx);
                }
                TabCommand::ClusterSettings => {
                    let id = tab.read(cx).id();
                    self.open_cluster_settings(id, window, cx);
                }
                TabCommand::GroupByCluster => self.group_by_cluster(cx),
            },
        }
    }

    /// A new window next to this one, with one tab.
    fn open_window(&mut self, init: TabInit, window: &mut Window, cx: &mut Context<Self>) {
        let bounds = match window.window_bounds() {
            WindowBounds::Windowed(bounds) | WindowBounds::Maximized(bounds) | WindowBounds::Fullscreen(bounds) => {
                bounds
            }
        };
        let placement = Placement::At {
            bounds: WindowBounds::Windowed(bounds + point(CASCADE, CASCADE)),
            display: window.display(cx).map(|display| display.id()),
        };
        Windows::open(ShellInit::Tab(init), placement, cx).detach();
    }

    fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pref = Persist::update(cx, |state| {
            state.theme = state.theme.next();
            state.theme
        });
        apply_theme(pref, Some(window), cx);
        cx.refresh_windows();
    }

    // ----- dragging a tab -----

    /// The mouse moved while one of this window's tabs is being dragged (GPUI keeps sending
    /// the moves here wherever the cursor is, sixty times a second while the button is down).
    fn drag_moved(&mut self, event: &DragMoveEvent<DraggedTab>, window: &mut Window, cx: &mut Context<Self>) {
        if event.drag(cx).source != window.window_handle() {
            return;
        }
        let Some(state) = cx.global::<TabDrag>().0.clone() else { return };
        cx.set_active_drag_cursor_style(CursorStyle::ClosedHand, window);
        let Over { hover, in_window } = self.hover_at(event.event.position, &state, window, cx);
        // Only a change of target is worth telling every window about.
        let same = match (state.hover, hover) {
            (Hover::Strip { .. }, Hover::Strip { .. }) => state.hover == hover,
            (Hover::Detached { over_source: before, .. }, Hover::Detached { over_source: now, .. }) => before == now,
            _ => false,
        };
        if !same && let Some(state) = &mut cx.global_mut::<TabDrag>().0 {
            state.hover = hover;
        }
        let Hover::Strip { window: over, index } = hover else { return };
        if over != state.source {
            // Another window's strip: it scrolls when the tab is held near one of its ends.
            if let Some(at) = in_window {
                cx.defer(move |cx| Windows::autoscroll(over, at.x, cx));
            }
            return;
        }
        // Within its own strip the tab moves as it is dragged; near an end of a strip that
        // overflows, the strip scrolls under it, so that every slot can be reached.
        if let Some(from) = self.index_of(state.tab)
            && from != index
        {
            self.tabs.move_to(from, index);
            cx.notify();
        }
        if let Some(at) = in_window {
            self.autoscroll(at.x, cx);
        }
    }

    /// Scrolls an overflowing strip by a step when `x` (in this window) is near one of its ends.
    pub(crate) fn autoscroll(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let (strip, offset) = (self.strip_scroll.bounds(), self.strip_scroll.offset());
        let scrolled = autoscroll(x, strip.left(), strip.right(), offset.x, self.strip_scroll.max_offset().x);
        if scrolled != offset.x {
            self.strip_scroll.set_offset(point(scrolled, offset.y));
            cx.notify();
        }
    }

    /// What the cursor at `position` (in this window) is over, among all windows.
    fn hover_at(&self, position: Point<Pixels>, state: &DragState, window: &Window, cx: &App) -> Over {
        let frame = window.bounds();
        let display = window.display(cx).map(|display| display.id());
        let mine = WindowGeo { id: state.source, display, frame, strip: self.strip_geometry(), visible: true };
        let windows = Windows::geometry(mine, cx);
        let displays = Displays::read(cx);
        resolve_hover(frame.origin + position, display, &displays, &windows, state.source, self.index_of(state.tab))
    }

    /// The button was released while one of this window's tabs was being dragged.
    fn drag_released(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let source = window.window_handle().window_id();
        let Some(state) = cx.global::<TabDrag>().0.clone().filter(|state| state.source == source) else { return };
        let hover = self.hover_at(position, &state, window, cx).hover;
        cx.global_mut::<TabDrag>().0 = None;
        let tab = state.tab;
        match drop_outcome(hover, source, self.tabs.len()) {
            Drop::Stay => {}
            Drop::Merge { window: target, index } => {
                cx.defer(move |cx| Windows::move_tab(tab, MoveTo::Window { window: target, index }, cx));
            }
            Drop::TearOff { cursor, display } => {
                let size = match window.window_bounds() {
                    WindowBounds::Windowed(bounds)
                    | WindowBounds::Maximized(bounds)
                    | WindowBounds::Fullscreen(bounds) => bounds.size,
                };
                let (display, cursor, visible) = landing(cursor, display, cx);
                let bounds = tear_off_bounds(cursor, state.grab, size, visible);
                cx.defer(move |cx| Windows::move_tab(tab, MoveTo::NewWindow { bounds: Some(bounds), display }, cx));
            }
        }
        Windows::schedule_save(cx);
        cx.notify();
    }

    /// Escape, or a release this window never saw: the tab goes back to where it was.
    pub(crate) fn cancel_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = window.window_handle().window_id();
        let Some(state) = cx.global::<TabDrag>().0.clone().filter(|state| state.source == source) else { return };
        cx.global_mut::<TabDrag>().0 = None;
        cx.stop_active_drag(window);
        if let Some(from) = self.index_of(state.tab) {
            self.tabs.move_to(from, state.origin_index);
        }
        cx.notify();
    }

    // ----- rendering -----

    /// One tab of the strip. `with_cluster`: more than one cluster is open in the app, so the
    /// tab names its cluster next to the marker. `joined`: its left and right neighbours are
    /// on the same cluster, and the three read as one group.
    #[allow(clippy::too_many_arguments)]
    fn render_tab(
        &self,
        index: usize,
        slot: &TabSlot,
        with_cluster: bool,
        joined: (bool, bool),
        drag: Option<&DragState>,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let id = slot.id;
        let title = slot.tab.read(cx).title().clone();
        let identity = title.identity(cx);
        let active = index == self.tabs.active();
        let dragged = drag.is_some_and(|drag| drag.tab == id);
        let what = title.what.clone();
        // The connection state has a shape of its own, and a word in the tooltip: a spinner
        // while connecting or reconnecting, a crossed circle when the session is lost, a
        // moon for a restored tab that has not connected yet. A live tab shows what it holds.
        let icon = match (title.state, title.kind) {
            (TabState::Connecting | TabState::Reconnecting, _) => spinner().into_any_element(),
            (TabState::Lost, _) => Icon::new(IconName::CircleX).xsmall().text_color(theme.warning).into_any_element(),
            (TabState::Dormant, _) => {
                Icon::new(IconName::Moon).xsmall().text_color(theme.muted_foreground).into_any_element()
            }
            (_, kind) => Icon::new(match kind {
                TabKind::Picker => IconName::Search,
                TabKind::Overview => IconName::LayoutDashboard,
                TabKind::Table => IconName::Folder,
                TabKind::Object => IconName::Frame,
            })
            .xsmall()
            .text_color(theme.muted_foreground)
            .into_any_element(),
        };
        let hollow = title.state.disconnected();
        // The cluster: its marker always, its name whenever another cluster is open anywhere
        // in the app, and the caution mark. The name gives way first when the tab gets narrow.
        let cluster = identity.as_ref().map(|identity| {
            h_flex()
                .min_w_0()
                .flex_shrink(1.)
                .gap_1()
                .child(cluster_identity::marker(identity.hue, hollow, cx))
                .children(
                    with_cluster
                        .then(|| div().min_w_0().truncate().text_color(theme.muted_foreground).child(identity.label())),
                )
                .children(identity.caution.then(|| cluster_identity::caution_icon(cx)))
        });
        // The group line: in the cluster's colour along the bottom, unbroken between tabs of
        // one cluster and pulled in at the ends of a group.
        let (joined_left, joined_right) = joined;
        let group_line = identity.as_ref().map(|identity| {
            div()
                .absolute()
                .bottom_0()
                .left(if joined_left { px(-1.) } else { px(5.) })
                .right(if joined_right { px(-1.) } else { px(5.) })
                .h(px(2.))
                .bg(identity.hue.themed(cx).opacity(if hollow { 0.45 } else { 1. }))
        });
        let hover = theme.list_hover;
        let group: SharedString = format!("tab-{}", id.0).into();
        let close = div()
            .id(("tab-close", id.0))
            .flex_none()
            .p_0p5()
            .rounded(theme.radius)
            .hover(move |style| style.bg(hover))
            .when(!active, |close| close.invisible().group_hover(group.clone(), |style| style.visible()))
            .child(Icon::new(IconName::Close).xsmall())
            .tooltip(tooltip_with_key("Close tab", keys::CLOSE_TAB))
            // A press on the button neither activates nor drags the tab.
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.close_id(id, window, cx);
            }));
        let payload = DraggedTab {
            tab: id,
            source: window.window_handle(),
            title: title.clone(),
            width: self.strip_geometry().tab_width.max(TAB_MIN_WIDTH),
        };
        let this = cx.entity().downgrade();
        let tip = title.tooltip(identity.as_ref());
        let on_cluster = identity.as_ref().map(ClusterIdentity::label);
        h_flex()
            .id(("tab", id.0))
            .group(group)
            .relative()
            .w(TAB_MAX_WIDTH)
            .min_w(TAB_MIN_WIDTH)
            .flex_shrink(1.)
            .h(TAB_HEIGHT)
            .px_2()
            .gap_1p5()
            .rounded_t(theme.radius)
            .border_1()
            .border_color(if active { theme.border } else { gpui::transparent_black() })
            .text_xs()
            .when(active, |tab| tab.bg(theme.background))
            .when(!active, |tab| tab.text_color(theme.muted_foreground).hover(move |style| style.bg(hover)))
            // The ghost under the cursor stands in for the tab while it is dragged.
            .when(dragged, |tab| tab.opacity(0.))
            // Presses on a tab are the tab's: the title bar behind it must neither move nor
            // zoom the window. Scrolling still reaches the strip.
            .block_mouse_except_scroll()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.activate_id(id, window, cx);
                }),
            )
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_aux_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.is_middle_click() {
                    cx.stop_propagation();
                    this.close_id(id, window, cx);
                }
            }))
            .on_drag(payload, move |dragged: &DraggedTab, grab: Point<Pixels>, window: &mut Window, cx: &mut App| {
                let source = window.window_handle().window_id();
                cx.set_global(TabDrag(Some(DragState {
                    tab: dragged.tab,
                    source,
                    origin_index: index,
                    grab,
                    title: dragged.title.clone(),
                    hover: Hover::Strip { window: source, index },
                })));
                cx.new(|_| TabGhost(dragged.clone()))
            })
            .tooltip(tooltip(tip))
            .child(icon)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(div().min_w_0().flex_shrink(0.5).truncate().child(what))
                    .children(cluster),
            )
            .child(close)
            .children(group_line)
            .context_menu(move |menu, window, cx| {
                let shell = |run: fn(&mut Self, TabId, &mut Window, &mut Context<Self>)| {
                    let this = this.clone();
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        this.update(cx, |this, cx| run(this, id, window, cx)).ok();
                    }
                };
                let others: Vec<(gpui::WindowId, SharedString)> = Windows::others(window.window_handle(), cx);
                let mut menu = menu
                    .item(PopupMenuItem::new("New Tab to the Right").on_click(shell(|this, id, window, cx| {
                        let Some(index) = this.index_of(id) else { return };
                        let init = this.tabs.get(index).map(|slot| slot.tab.read(cx).sibling(cx));
                        if let Some(init) = init {
                            this.open_tab(init, Place::At(index + 1), true, window, cx);
                        }
                    })))
                    .item(PopupMenuItem::new("Duplicate").on_click(shell(Self::duplicate)))
                    .separator()
                    .item(PopupMenuItem::new("Group Tabs by Cluster").on_click(shell(|this, _, _, cx| {
                        this.group_by_cluster(cx);
                    })));
                if let Some(cluster) = &on_cluster {
                    menu = menu
                        .item(
                            PopupMenuItem::new(SharedString::from(format!("Close Tabs on {cluster}")))
                                .on_click(shell(Self::close_cluster_of)),
                        )
                        .item(
                            PopupMenuItem::new("Cluster Settings: Alias, Colour, Caution…")
                                .on_click(shell(Self::open_cluster_settings)),
                        );
                }
                let mut menu = menu.separator().item(PopupMenuItem::new("Move Tab to New Window").on_click(shell(
                    |_, id, _, cx| {
                        cx.defer(move |cx| {
                            Windows::move_tab(id, MoveTo::NewWindow { bounds: None, display: None }, cx)
                        });
                    },
                )));
                if !others.is_empty() {
                    menu = menu.submenu("Move Tab to Window", window, cx, move |mut menu, _, _| {
                        for (target, label) in others.clone() {
                            menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                                let to = MoveTo::Window { window: target, index: usize::MAX };
                                cx.defer(move |cx| Windows::move_tab(id, to, cx));
                            }));
                        }
                        menu
                    });
                }
                menu.separator()
                    .item(PopupMenuItem::new("Close").on_click(shell(Self::close_id)))
                    .item(PopupMenuItem::new("Close Others").on_click(shell(Self::close_others_of)))
                    .item(PopupMenuItem::new("Close Tabs to the Right").on_click(shell(Self::close_right_of)))
            })
            .into_any_element()
    }

    fn duplicate(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.index_of(id) else { return };
        let Some(saved) = self.tabs.get(index).map(|slot| slot.tab.read(cx).to_saved(cx)) else { return };
        self.open_tab(TabInit::Saved(saved), Place::At(index + 1), true, window, cx);
    }

    fn render_strip(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let here = window.window_handle().window_id();
        let drag = cx.try_global::<TabDrag>().and_then(|drag| drag.0.as_ref());
        let titles: Vec<TabTitle> = self.tabs.iter().map(|slot| slot.tab.read(cx).title().clone()).collect();
        // Every tab names its cluster as soon as two clusters are open anywhere in the app:
        // a window whose own tabs are all on one cluster may sit next to one that is not.
        let with_cluster = OpenTabs::mixed(here, &titles, cx);
        let keys: Vec<Option<SharedString>> = titles.iter().map(|title| title.key.clone()).collect();
        let edges = group_edges(&keys);
        let mut tabs: Vec<AnyElement> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, slot)| self.render_tab(index, slot, with_cluster, edges[index], drag, window, cx))
            .collect();
        // A tab dragged over this strip from another window: a gap where it would land.
        if let Some(DragState { hover: Hover::Strip { window: over, index }, source, title, .. }) = drag
            && *over == here
            && *source != here
        {
            let gap = h_flex()
                .w(TAB_MAX_WIDTH)
                .min_w(TAB_MIN_WIDTH)
                .flex_shrink(1.)
                .h(TAB_HEIGHT)
                .px_2()
                .rounded_t(theme.radius)
                .border_l_2()
                .border_color(theme.primary)
                .bg(theme.primary.opacity(0.12))
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().min_w_0().truncate().child(title.what.clone()));
            tabs.insert((*index).min(tabs.len()), gap.into_any_element());
        }
        let overflowing = self.strip_scroll.max_offset().x > px(0.);
        let this = cx.entity().downgrade();
        let all_tabs = overflowing.then(|| {
            Button::new("all-tabs").icon(IconName::Ellipsis).ghost().xsmall().tooltip("All tabs").dropdown_menu(
                move |mut menu, _, _| {
                    for (index, title) in titles.iter().enumerate() {
                        let this = this.clone();
                        let title = title.clone();
                        // The cluster's marker, and everything it stands for in words.
                        let row = PopupMenuItem::element(move |_, cx| {
                            let identity = title.identity(cx);
                            let label = cluster_identity::plain_tab_label(&title, identity.as_ref());
                            let marker = identity
                                .map(|identity| cluster_identity::marker(identity.hue, title.state.disconnected(), cx));
                            h_flex().gap_2().children(marker).child(SharedString::from(label))
                        });
                        menu = menu.item(row.on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| this.activate(index, window, cx)).ok();
                        }));
                    }
                    menu
                },
            )
        });
        let (on_cluster, on_cluster_menu) = (cx.entity().downgrade(), cx.entity().downgrade());
        // Taken out of the flow: the bar the title bar puts this in grows with its content, and
        // any number of tabs must fit the window instead. Inside, the strip gets what the
        // buttons and the stretch that moves the window leave; its tabs narrow, then it scrolls.
        div().relative().flex_1().h_full().child(
            h_flex()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .items_end()
                .child(
                    h_flex()
                        .id("tab-strip")
                        .flex_shrink(1.)
                        .min_w_0()
                        .h_full()
                        .items_end()
                        .overflow_x_scroll()
                        .track_scroll(&self.strip_scroll)
                        .on_drag_move::<DraggedTab>(cx.listener(Self::drag_moved))
                        .children(tabs),
                )
                .child(
                    h_flex()
                        .flex_none()
                        .h_full()
                        .px_1()
                        .gap_0p5()
                        .items_center()
                        .children(all_tabs)
                        .child(
                            div()
                                .child(
                                    Button::new("new-tab")
                                        .icon(IconName::Plus)
                                        .ghost()
                                        .xsmall()
                                        .tooltip_with_action("New tab", &NewTab, Some(APP_CONTEXT))
                                        .on_click(|_, window, cx| window.dispatch_action(Box::new(NewTab), cx)),
                                )
                                // A right-click offers the clusters, like the button next to it.
                                .context_menu(move |menu, _, cx| cluster_menu(menu, on_cluster_menu.clone(), cx)),
                        )
                        .child(
                            Button::new("new-tab-on-cluster")
                                .icon(IconName::ChevronDown)
                                .ghost()
                                .xsmall()
                                .tooltip_with_action("New tab on another cluster", &NewClusterTab, Some(APP_CONTEXT))
                                .dropdown_menu(move |menu, _, cx| cluster_menu(menu, on_cluster.clone(), cx)),
                        ),
                )
                // What is left of the bar moves the window, as a title bar does.
                .child(div().flex_1().min_w(px(60.)).h_full()),
        )
    }

    /// Listens for the end of a drag wherever the cursor is: a window-level listener, since the
    /// release rarely happens over the element the drag started on. Every window listens: the
    /// one the drag began in applies the release; a release or a move without a button seen by
    /// any other means that one never got it (a menu, Mission Control or the app switcher took
    /// it), and the drag is given up wherever the cursor is by then.
    fn render_drag_listener(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let this: WeakEntity<Self> = cx.entity().downgrade();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                let released = this.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                        return;
                    }
                    let here = window.window_handle().window_id();
                    match cx.global::<TabDrag>().0.as_ref().map(|drag| drag.source) {
                        Some(source) if source == here => {
                            let position = event.position;
                            released.update(cx, |this, cx| this.drag_released(position, window, cx)).ok();
                        }
                        Some(_) => cx.defer(Windows::cancel_drag),
                        None => {}
                    }
                });
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    // The button is up although no release arrived: the drag is over.
                    if dragging(cx) && phase == DispatchPhase::Capture && event.pressed_button.is_none() {
                        cx.defer(Windows::cancel_drag);
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }
}

/// The clusters a new tab can be opened on: the connected ones first (a tab attaches to the
/// live session, nothing is authenticated again), then the recently used ones, then the full
/// picker. Every row has the cluster's marker, its name and what choosing it does, in words.
fn cluster_menu(mut menu: PopupMenu, shell: WeakEntity<WindowShell>, cx: &App) -> PopupMenu {
    let choices = cluster_identity::open_choices(cx);
    if !choices.is_empty() {
        menu = menu.label("New tab on");
    }
    for choice in choices {
        let shell = shell.clone();
        let (target, connected) = (choice.target.clone(), choice.connected);
        let row = PopupMenuItem::element(move |_, cx| {
            let identity = ClusterIdentity::of_target(&choice.target, cx);
            let note = if choice.connected { "connected" } else { "recent: connects first" };
            h_flex()
                .gap_2()
                .child(cluster_identity::chip(&identity, !choice.connected, cx))
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child(note))
        });
        menu = menu.item(row.on_click(move |_, window, cx| {
            let target = target.clone();
            tracing::debug!(connected, cluster = %target.cluster, "new tab on a cluster");
            shell.update(cx, |shell, cx| shell.open_cluster_tab(Some(target), window, cx)).ok();
        }));
    }
    menu.separator().item(PopupMenuItem::new("Choose Cluster…").on_click(move |_, window, cx| {
        shell.update(cx, |shell, cx| shell.open_cluster_tab(None, window, cx)).ok();
    }))
}

/// Where a tab released at `cursor` (local to `display`, possibly beyond its edges) lands: the
/// display under the cursor, the cursor local to that one, and the part of it windows can use.
/// Without the last (the cursor is on no display that is known), the window goes where the
/// cursor is, unclamped.
fn landing(
    cursor: Point<Pixels>,
    display: Option<DisplayId>,
    cx: &App,
) -> (Option<DisplayId>, Point<Pixels>, Option<Bounds<Pixels>>) {
    let screens = cx.displays();
    let screen = |id: Option<DisplayId>| screens.iter().find(|screen| Some(screen.id()) == id);
    match Displays::read(cx).locate(display, cursor) {
        Some((on, cursor)) => (Some(on), cursor, screen(Some(on)).map(|screen| screen.visible_bounds())),
        // How the displays lie is not known: the display the drag began on, when the cursor
        // is still on it.
        None => {
            let on_it = |size: gpui::Size<Pixels>| Bounds { origin: Point::default(), size }.contains(&cursor);
            let visible = screen(display).filter(|screen| on_it(screen.bounds().size)).map(|s| s.visible_bounds());
            (display, cursor, visible)
        }
    }
}

impl Focusable for WindowShell {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WindowShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keys go to whatever has focus: without any, no shortcut would reach this window.
        if window.focused(cx).is_none()
            && let Some(tab) = self.active_tab().cloned()
        {
            tab.update(cx, |tab, cx| tab.focus_content(window, cx));
        }
        // Before the strip is drawn: it asks whether another window has a tab on another cluster.
        self.publish(window, cx);
        let theme = cx.theme();
        div()
            .id("kuboid")
            .key_context(APP_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &CycleTheme, window, cx| this.cycle_theme(window, cx)))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| {
                let init = this.active_tab().map(|tab| tab.read(cx).sibling(cx));
                let init = init.unwrap_or(TabInit::Picker { autoconnect: None });
                this.open_tab(init, Place::End, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewClusterTab, window, cx| {
                this.open_tab(TabInit::Picker { autoconnect: None }, Place::End, true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GroupTabsByCluster, _, cx| this.group_by_cluster(cx)))
            .on_action(cx.listener(|this, _: &CloseClusterTabs, window, cx| {
                if let Some(id) = this.tabs.active_item().map(|slot| slot.id) {
                    this.close_cluster_of(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ClusterSettings, window, cx| {
                if let Some(id) = this.tabs.active_item().map(|slot| slot.id) {
                    this.open_cluster_settings(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewWindow, window, cx| {
                let init = this.active_tab().map(|tab| tab.read(cx).sibling(cx));
                this.open_window(init.unwrap_or(TabInit::Picker { autoconnect: None }), window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| this.close_tab(this.tabs.active(), window, cx)))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| this.close_window(window, cx)))
            .on_action(cx.listener(|_, _: &ReopenClosedTab, window, cx| {
                let here = window.window_handle();
                cx.defer(move |cx| Windows::reopen_closed(here, cx));
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.activate(this.tabs.next(), window, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| this.activate(this.tabs.prev(), window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab1, window, cx| this.select_nth(1, window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab2, window, cx| this.select_nth(2, window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab3, window, cx| this.select_nth(3, window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab4, window, cx| this.select_nth(4, window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab5, window, cx| this.select_nth(5, window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab6, window, cx| this.select_nth(6, window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab7, window, cx| this.select_nth(7, window, cx)))
            .on_action(cx.listener(|this, _: &SelectTab8, window, cx| this.select_nth(8, window, cx)))
            .on_action(cx.listener(|this, _: &SelectLastTab, window, cx| this.select_nth(9, window, cx)))
            .on_action(cx.listener(|this, _: &MoveTabLeft, _, cx| this.move_active(false, cx)))
            .on_action(cx.listener(|this, _: &MoveTabRight, _, cx| this.move_active(true, cx)))
            .on_action(cx.listener(|this, _: &MoveTabToNewWindow, _, cx| {
                // A window's only tab already has a window to itself.
                if this.tabs.len() > 1
                    && let Some(id) = this.tabs.active_item().map(|slot| slot.id)
                {
                    cx.defer(move |cx| Windows::move_tab(id, MoveTo::NewWindow { bounds: None, display: None }, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &DuplicateTab, window, cx| {
                if let Some(id) = this.tabs.active_item().map(|slot| slot.id) {
                    this.duplicate(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CloseOtherTabs, window, cx| this.close_others(window, cx)))
            .on_action(cx.listener(|this, _: &CloseTabsToRight, window, cx| {
                let keep = this.tabs.active();
                this.close_where(|index| index > keep, window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .child(TitleBar::new().child(self.render_strip(window, cx)))
            .child(self.render_drag_listener(cx))
            .child(div().flex_1().min_h_0().children(self.active_tab().cloned()))
            .children(self.render_cluster_settings(cx))
    }
}

impl WindowShell {
    /// The cluster settings form over a dimmed window; a click beside it dismisses it.
    fn render_cluster_settings(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let theme = cx.theme();
        let (form, _) = self.settings.as_ref()?;
        Some(
            div()
                .id("cluster-settings-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(96.))
                .bg(theme.overlay)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_cluster_settings(window, cx)),
                )
                .child(
                    div()
                        .id("cluster-settings-panel")
                        .occlude()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.popover)
                        .text_color(theme.popover_foreground)
                        .shadow_lg()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(form.clone()),
                ),
        )
    }

    fn select_nth(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.tabs.nth(n) {
            self.activate(index, window, cx);
        }
    }
}
