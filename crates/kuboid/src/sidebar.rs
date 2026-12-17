//! Workspace sidebar: cluster header/menu, resource type search and the virtualized type list
//! with favourites and collapsible groups.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, UniformListScrollHandle, Window, div, px, uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use kuboid_core::fuzzy::fuzzy_match;
use kuboid_core::types::{ResourceType, TypeKey};

use crate::actions::{Cancel, Confirm, LIST_NAV_CONTEXT, SelectNext, SelectPrev, keys};
use crate::components::{LinkClick as _, highlighted, list_row, section_label, spinner, tooltip};
use crate::nav::{Disposition, Navigator, Route, TableParams};
use crate::persist::Persist;
use crate::session_state::{ClusterSession, ConnectTarget, DiscoveryState, SessionEvent};

const ROW_HEIGHT: Pixels = px(26.);
const FAVOURITES: &str = "Favourites";
/// Seeded favourites, by plural, for clusters whose favourites were never customised.
const SEED: [&str; 6] = ["pods", "deployments", "services", "nodes", "namespaces", "events"];

pub enum SidebarEvent {
    /// Go back to the welcome screen; with a target, connect to it straight away.
    SwitchCluster(Option<ConnectTarget>),
    ToggleDebugHud,
}

enum Row {
    Overview,
    Group {
        label: SharedString,
        collapsed: bool,
        count: usize,
    },
    /// A resource type, with everything its row shows prepared by `rebuild`.
    Type {
        key: TypeKey,
        kind: SharedString,
        group: SharedString,
        tooltip: SharedString,
        /// Name of the row's hover group (reveals the star).
        hover: SharedString,
        ranges: Vec<Range<usize>>,
        pinned_section: bool,
    },
    NoResults,
}

/// What the cluster menu button shows; prepared when the session (re)connects, not per frame.
struct Header {
    name: SharedString,
    subtitle: SharedString,
    recents: Rc<[ConnectTarget]>,
}

pub struct Sidebar {
    session: Entity<ClusterSession>,
    nav: Navigator,
    search: Entity<InputState>,
    route: Route,
    rows: Vec<Row>,
    /// Keyboard cursor (row index).
    cursor: usize,
    favourites: Vec<TypeKey>,
    /// Saved favourites whose type the server does not offer right now (a CRD or aggregated
    /// API that is temporarily gone). Kept, and written back, so they return with the type.
    unresolved: Vec<String>,
    header: Header,
    collapsed: HashSet<String>,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    /// Focus is inside the sidebar: draw the keyboard cursor. Refreshed by `render`.
    focused: bool,
    /// Replaced together with the search field (see [`Sidebar::rehome`]).
    search_subscriptions: [Subscription; 2],
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

impl Sidebar {
    pub fn new(session: Entity<ClusterSession>, nav: Navigator, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search resource types…"));
        let search_subscriptions = Self::follow_search(&search, cx);
        let subscriptions = vec![cx.subscribe(&session, |this, _, event: &SessionEvent, cx| match event {
            SessionEvent::TypesChanged => {
                this.resolve_favourites(cx);
                this.rebuild(cx);
            }
            SessionEvent::Replaced => {
                this.header = Self::header(&this.session, cx);
                this.resolve_favourites(cx);
                this.rebuild(cx);
            }
            _ => {}
        })];
        let prefs = Persist::get(cx).prefs(session.read(cx).prefs_key());
        let (favourites, unresolved) = {
            let s = session.read(cx);
            match &prefs.favourites {
                Some(saved) => resolve_favourites(saved, s.types()),
                None => (
                    SEED.iter()
                        .filter_map(|plural| s.find_type(plural))
                        .filter(|ty| ty.listable())
                        .map(|ty| ty.key.clone())
                        .collect(),
                    Vec::new(),
                ),
            }
        };
        let header = Self::header(&session, cx);
        let mut this = Self {
            session,
            nav,
            search,
            route: Route::Overview,
            rows: Vec::new(),
            cursor: 0,
            favourites,
            unresolved,
            header,
            collapsed: prefs.collapsed.into_iter().collect(),
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            focused: false,
            search_subscriptions,
            _subscriptions: subscriptions,
        };
        this.rebuild(cx);
        this
    }

    fn follow_search(search: &Entity<InputState>, cx: &mut Context<Self>) -> [Subscription; 2] {
        [
            cx.subscribe(search, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild(cx);
                    this.cursor = this.first_type_row().unwrap_or(0);
                    this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                }
            }),
            // The sidebar is drawn from a cache (see `Workspace::render`): the search field's
            // own repaints (cursor, selection) have to be passed on.
            cx.observe(search, |_, _, cx| cx.notify()),
        ]
    }

    /// The tab was moved to `window`: the search field is bound to the window it was created
    /// in, so it is made anew with the same text.
    pub fn rehome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.search.read(cx).value();
        self.search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search resource types…").default_value(text));
        self.search_subscriptions = Self::follow_search(&self.search, cx);
        cx.notify();
    }

    fn header(session: &Entity<ClusterSession>, cx: &App) -> Header {
        let s = session.read(cx);
        let detail = s.session().detail().to_string();
        let version = s.session().server_version().git_version.to_string();
        let subtitle = match (detail.is_empty(), version.is_empty()) {
            (false, false) => format!("{detail} · {version}"),
            (false, true) => detail,
            (true, _) => version,
        };
        let current = s.target().prefs_key();
        let recents: Vec<ConnectTarget> = Persist::get(cx)
            .recents
            .iter()
            .map(ConnectTarget::from_saved)
            .filter(|target| target.prefs_key() != current)
            .collect();
        Header {
            name: s.session().display_name().to_string().into(),
            subtitle: subtitle.into(),
            recents: recents.into(),
        }
    }

    /// Discovery changed: favourites whose type was missing (or is served under another
    /// version now) are matched against the new type list.
    fn resolve_favourites(&mut self, cx: &App) {
        let mut saved: Vec<String> = self.favourites.iter().map(|key| key.to_string()).collect();
        saved.append(&mut self.unresolved);
        (self.favourites, self.unresolved) = resolve_favourites(&saved, self.session.read(cx).types());
    }

    /// Tells the sidebar which route is shown, for the row highlight.
    pub fn set_route(&mut self, route: Route, cx: &mut Context<Self>) {
        if self.route != route {
            self.route = route;
            cx.notify();
        }
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.focus(window, cx));
    }

    /// Keyboard focus is in the resource type search.
    pub fn search_focused(&self, window: &Window, cx: &App) -> bool {
        self.search.focus_handle(cx).is_focused(window)
    }

    fn first_type_row(&self) -> Option<usize> {
        self.rows.iter().position(|row| matches!(row, Row::Type { .. }))
    }

    /// Recomputes the visible rows from the types, the query, favourites and collapsed groups.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_string();
        let session = self.session.read(cx);
        let types = session.types();
        let mut rows = Vec::with_capacity(types.len() + 16);
        let type_row = |index: usize, ranges: Vec<Range<usize>>, pinned_section: bool, at: usize| {
            let ty = &types[index];
            Row::Type {
                key: ty.key.clone(),
                kind: ty.kind.to_string().into(),
                group: ty.group_label().to_string().into(),
                tooltip: type_tooltip(ty),
                hover: format!("side-row-{at}").into(),
                ranges,
                pinned_section,
            }
        };
        if query.is_empty() {
            rows.push(Row::Overview);
            let pinned: Vec<usize> = self
                .favourites
                .iter()
                .filter_map(|key| types.iter().position(|ty| ty.key == *key && ty.listable()))
                .collect();
            if !pinned.is_empty() {
                let collapsed = self.collapsed.contains(FAVOURITES);
                rows.push(Row::Group { label: FAVOURITES.into(), collapsed, count: pinned.len() });
                if !collapsed {
                    for index in pinned {
                        rows.push(type_row(index, Vec::new(), true, rows.len()));
                    }
                }
            }
            // Discovery order is already "Core first, then groups alphabetically".
            let mut start = 0;
            while start < types.len() {
                let label = types[start].group_label();
                let end = start + types[start..].iter().take_while(|ty| ty.group_label() == label).count();
                let members: Vec<usize> = (start..end).filter(|&i| types[i].listable()).collect();
                if !members.is_empty() {
                    let collapsed = self.collapsed.contains(label);
                    rows.push(Row::Group { label: label.to_string().into(), collapsed, count: members.len() });
                    if !collapsed {
                        for index in members {
                            rows.push(type_row(index, Vec::new(), false, rows.len()));
                        }
                    }
                }
                start = end;
            }
        } else {
            let mut hits: Vec<(i32, usize, Vec<Range<usize>>)> = types
                .iter()
                .enumerate()
                .filter(|(_, ty)| ty.listable())
                .filter_map(|(index, ty)| {
                    let (score, ranges) = match_type(&query, ty)?;
                    Some((score, index, ranges))
                })
                .collect();
            hits.sort_by_key(|(score, index, _)| (std::cmp::Reverse(*score), *index));
            if hits.is_empty() {
                rows.push(Row::NoResults);
            }
            for (_, index, ranges) in hits {
                rows.push(type_row(index, ranges, false, rows.len()));
            }
        }
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        cx.notify();
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() as isize - 1;
        let mut next = (self.cursor as isize + delta).clamp(0, last);
        // Skip the "no results" row.
        while matches!(self.rows.get(next as usize), Some(Row::NoResults)) && next + delta >= 0 && next + delta <= last
        {
            next += delta;
        }
        self.cursor = next as usize;
        self.scroll.scroll_to_item(self.cursor, ScrollStrategy::Top);
        cx.notify();
    }

    fn activate(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.cursor = row;
        match self.rows.get(row) {
            Some(Row::Overview) => self.nav.navigate(Route::Overview, cx),
            Some(Row::Group { label, .. }) => self.toggle_group(label.to_string(), cx),
            Some(Row::Type { key, .. }) => {
                let key = key.clone();
                if !self.search.read(cx).value().is_empty() {
                    self.search.update(cx, |search, cx| search.set_value("", window, cx));
                    self.rebuild(cx);
                }
                self.nav.navigate(Route::Table(key), cx);
            }
            Some(Row::NoResults) | None => {}
        }
        cx.notify();
    }

    /// A middle click on a row: what the row leads to, in a new tab. Unlike a plain click it
    /// leaves the cursor and the search where they are; a group header leads nowhere.
    fn open_row_in(&self, row: usize, disposition: Disposition, cx: &mut App) {
        let route = match self.rows.get(row) {
            Some(Row::Overview) => Route::Overview,
            Some(Row::Type { key, .. }) => Route::Table(key.clone()),
            Some(Row::Group { .. } | Row::NoResults) | None => return,
        };
        self.nav.open_in(route, TableParams::default(), disposition, cx);
    }

    fn toggle_group(&mut self, label: String, cx: &mut Context<Self>) {
        if !self.collapsed.remove(&label) {
            self.collapsed.insert(label);
        }
        let mut collapsed: Vec<String> = self.collapsed.iter().cloned().collect();
        collapsed.sort();
        let key = self.session.read(cx).prefs_key().to_string();
        Persist::update(cx, |state| state.prefs_mut(&key).collapsed = collapsed);
        self.rebuild(cx);
    }

    fn toggle_favourite(&mut self, key: TypeKey, cx: &mut Context<Self>) {
        match self.favourites.iter().position(|k| *k == key) {
            Some(at) => {
                self.favourites.remove(at);
            }
            None => self.favourites.push(key),
        }
        // Favourites that are not on offer right now stay saved.
        let saved: Vec<String> =
            self.favourites.iter().map(|k| k.to_string()).chain(self.unresolved.iter().cloned()).collect();
        let prefs_key = self.session.read(cx).prefs_key().to_string();
        Persist::update(cx, |state| state.prefs_mut(&prefs_key).favourites = Some(saved));
        self.rebuild(cx);
    }

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (name, subtitle) = (self.header.name.clone(), self.header.subtitle.clone());
        let refreshing = *self.session.read(cx).discovery() == DiscoveryState::Refreshing;
        let recents = self.header.recents.clone();
        let this = cx.entity().downgrade();
        let session = self.session.downgrade();
        let menu_button = Button::new("cluster-menu")
            .ghost()
            .small()
            .w_full()
            .h(px(40.))
            .justify_start()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .child(div().w_full().truncate().text_sm().font_weight(FontWeight::SEMIBOLD).child(name))
                            .child(
                                div().w_full().truncate().text_xs().text_color(theme.muted_foreground).child(subtitle),
                            ),
                    )
                    .child(Icon::new(IconName::ChevronsUpDown).xsmall().text_color(theme.muted_foreground)),
            )
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu
                    .item(PopupMenuItem::new("Switch cluster…").on_click({
                        let this = this.clone();
                        move |_, _, cx| {
                            this.update(cx, |_, cx| cx.emit(SidebarEvent::SwitchCluster(None))).ok();
                        }
                    }))
                    .item(PopupMenuItem::new("Refresh API resources").on_click({
                        let session = session.clone();
                        move |_, _, cx| {
                            session.update(cx, |s, cx| s.refresh_discovery(cx)).ok();
                        }
                    }))
                    .item(PopupMenuItem::new("Toggle debug HUD").on_click({
                        let this = this.clone();
                        move |_, _, cx| {
                            this.update(cx, |_, cx| cx.emit(SidebarEvent::ToggleDebugHud)).ok();
                        }
                    }));
                if !recents.is_empty() {
                    menu = menu.separator().label("Recent clusters");
                    for target in recents.iter() {
                        let this = this.clone();
                        let target = target.clone();
                        menu = menu.item(PopupMenuItem::new(SharedString::from(target.title.to_string())).on_click(
                            move |_, _, cx| {
                                let target = target.clone();
                                this.update(cx, |_, cx| cx.emit(SidebarEvent::SwitchCluster(Some(target)))).ok();
                            },
                        ));
                    }
                }
                menu
            });
        h_flex().px_2().gap_1().child(div().flex_1().min_w_0().child(menu_button)).children(refreshing.then(spinner))
    }

    fn render_row(&self, row: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme();
        let cursor = self.focused && row == self.cursor;
        let outline = theme.ring;
        let base = |selected: bool| {
            let el = list_row(("side-row", row), selected, cx).h(ROW_HEIGHT).px_2().text_sm();
            if cursor {
                el.border_1().border_color(outline)
            } else {
                el.border_1().border_color(gpui::transparent_black())
            }
        };
        match self.rows.get(row) {
            None => div().into_any_element(),
            Some(Row::NoResults) => h_flex()
                .h(ROW_HEIGHT)
                .px_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No matching resource types")
                .into_any_element(),
            Some(Row::Overview) => base(self.route == Route::Overview)
                .gap_2()
                .child(Icon::new(IconName::LayoutDashboard).small().text_color(theme.muted_foreground))
                .child("Overview")
                .on_click(cx.listener(move |this, _, window, cx| this.activate(row, window, cx)))
                .on_middle_click(cx.listener(move |this, disposition, _, cx| this.open_row_in(row, *disposition, cx)))
                .into_any_element(),
            Some(Row::Group { label, collapsed, count }) => {
                let icon = if *collapsed { IconName::ChevronRight } else { IconName::ChevronDown };
                base(false)
                    .gap_1()
                    .child(Icon::new(icon).xsmall().text_color(theme.muted_foreground))
                    .child(section_label(label.clone(), cx))
                    .when_collapsed(*collapsed, *count, cx)
                    .on_click(cx.listener(move |this, _, window, cx| this.activate(row, window, cx)))
                    .into_any_element()
            }
            Some(Row::Type { key, kind, group, tooltip: tip, hover, ranges, pinned_section }) => {
                let selected = matches!(&self.route, Route::Table(shown) if shown == key)
                    || matches!(&self.route, Route::Object { r, .. } if r.ty == *key);
                let pinned = self.favourites.contains(key);
                let star_key = key.clone();
                let key = key.clone();
                let this = cx.entity().downgrade();
                let group_name = hover.clone();
                let star = div()
                    .id(("star", row))
                    .flex_none()
                    .invisible()
                    .group_hover(group_name.clone(), |style| style.visible())
                    .child(
                        Icon::new(if pinned { IconName::StarOff } else { IconName::Star })
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .tooltip(tooltip(if pinned { "Remove from favourites" } else { "Add to favourites" }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_favourite(star_key.clone(), cx);
                    }));
                base(selected)
                    .group(group_name)
                    .pl(if *pinned_section || !ranges.is_empty() { px(8.) } else { px(22.) })
                    .gap_1()
                    .child(div().flex_1().min_w_0().truncate().child(highlighted(kind.clone(), ranges)))
                    .children((!ranges.is_empty() || *pinned_section).then(|| {
                        div()
                            .flex_none()
                            .max_w(px(90.))
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(group.clone())
                    }))
                    .child(star)
                    .tooltip(tooltip(tip.clone()))
                    .on_click(cx.listener(move |this, _, window, cx| this.activate(row, window, cx)))
                    .on_middle_click(
                        cx.listener(move |this, disposition, _, cx| this.open_row_in(row, *disposition, cx)),
                    )
                    .context_menu(move |menu, _, _| {
                        let this = this.clone();
                        let open_in = |label: &'static str, disposition: Disposition| {
                            let (this, key) = (this.clone(), key.clone());
                            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                                let Some(nav) = this.read_with(cx, |this, _| this.nav.clone()).ok() else { return };
                                nav.open_in(Route::Table(key.clone()), TableParams::default(), disposition, cx);
                            })
                        };
                        let key = key.clone();
                        menu.item(open_in("Open in New Tab", Disposition::NewBackgroundTab))
                            .item(open_in("Open in New Window", Disposition::NewWindow))
                            .separator()
                            .item(
                                PopupMenuItem::new(if pinned { "Remove from favourites" } else { "Add to favourites" })
                                    .on_click(move |_, _, cx| {
                                        this.update(cx, |this, cx| this.toggle_favourite(key.clone(), cx)).ok();
                                    }),
                            )
                    })
                    .into_any_element()
            }
        }
    }
}

/// Fuzzy score of a type against the sidebar/palette query, with the ranges to bold in its
/// kind. Kind matches rank above plural, short-name and group matches.
pub fn match_type(query: &str, ty: &ResourceType) -> Option<(i32, Vec<Range<usize>>)> {
    let kind = fuzzy_match(query, &ty.kind);
    let other = std::iter::once(&ty.key.plural)
        .chain(ty.short_names.iter())
        .filter_map(|text| fuzzy_match(query, text))
        .map(|m| m.score - 2)
        .chain(fuzzy_match(query, &ty.key.group).map(|m| m.score - 12))
        .max();
    let score = kind.as_ref().map(|m| m.score).into_iter().chain(other).max()?;
    Some((score, kind.map(|m| m.ranges.to_vec()).unwrap_or_default()))
}

/// Matches saved favourites (`TypeKey` display strings, in saved order) against the discovered
/// types. A favourite saved under another version of the same group and plural follows the
/// version now served; one whose type is not offered at all is returned as unresolved, to be
/// kept and tried again after the next discovery.
fn resolve_favourites(saved: &[String], types: &[ResourceType]) -> (Vec<TypeKey>, Vec<String>) {
    let (mut resolved, mut unresolved) = (Vec::new(), Vec::new());
    for name in saved {
        let exact = types.iter().find(|ty| ty.key.to_string() == *name);
        let any_version = || {
            let mut parts = name.rsplitn(3, '/');
            let (plural, _version, group) = (parts.next()?, parts.next()?, parts.next().unwrap_or(""));
            types.iter().find(|ty| *ty.key.group == *group && *ty.key.plural == *plural)
        };
        match exact.or_else(any_version) {
            Some(ty) if !resolved.contains(&ty.key) => resolved.push(ty.key.clone()),
            Some(_) => {}
            None if !unresolved.contains(name) => unresolved.push(name.clone()),
            None => {}
        }
    }
    (resolved, unresolved)
}

fn type_tooltip(ty: &ResourceType) -> SharedString {
    let scope = if ty.namespaced { "namespaced" } else { "cluster-scoped" };
    let mut text = format!("{} · {} · {scope}", ty.key.plural, ty.key.api_version());
    if !ty.short_names.is_empty() {
        let names: Vec<&str> = ty.short_names.iter().map(|s| &**s).collect();
        text.push_str(&format!(" · {}", names.join(", ")));
    }
    text.into()
}

trait WhenCollapsed {
    fn when_collapsed(self, collapsed: bool, count: usize, cx: &App) -> Self;
}

impl WhenCollapsed for gpui::Stateful<gpui::Div> {
    fn when_collapsed(self, collapsed: bool, count: usize, cx: &App) -> Self {
        if collapsed {
            self.child(div().flex_1()).child(
                div().text_xs().text_color(cx.theme().muted_foreground).child(SharedString::from(count.to_string())),
            )
        } else {
            self
        }
    }
}

impl Focusable for Sidebar {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.focused = self.focus_handle.contains_focused(window, cx);
        let theme = cx.theme();
        let count = self.rows.len();
        v_flex()
            .id("sidebar")
            .key_context(LIST_NAV_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.activate(this.cursor, window, cx)))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                if this.search.read(cx).value().is_empty() {
                    cx.propagate();
                } else {
                    this.search.update(cx, |search, cx| search.set_value("", window, cx));
                    this.rebuild(cx);
                }
            }))
            .size_full()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .gap_2()
            .pt_2()
            .child(self.render_header(cx))
            .child(
                div().px_2().child(
                    Input::new(&self.search).cleanable(true).small().prefix(Icon::new(IconName::Search).small()),
                ),
            )
            .child(
                uniform_list(
                    "resource-types",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.map(|row| this.render_row(row, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .flex_1()
                .px_2(),
            )
            .child(
                h_flex()
                    .px_3()
                    .pb_2()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(crate::components::kbd(keys::PALETTE))
                    .child("to jump anywhere"),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_state::tests::{sample_types, ty};

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn keys(keys: &[TypeKey]) -> Vec<String> {
        keys.iter().map(TypeKey::to_string).collect()
    }

    /// A favourite whose type discovery does not offer right now (its operator is being
    /// reinstalled, the aggregated API is down) must survive: it used to be dropped from disk
    /// by the next star click.
    #[test]
    fn favourites_of_missing_types_are_kept_and_come_back() {
        let saved = strings(&["widgets.example.com/v1/widgets", "v1/pods", "apps/v1/deployments", "v1/pods"]);
        let mut types = sample_types();
        let (resolved, unresolved) = resolve_favourites(&saved, &types);
        assert_eq!(keys(&resolved), ["v1/pods", "apps/v1/deployments"], "saved order, no duplicates");
        assert_eq!(unresolved, ["widgets.example.com/v1/widgets"]);

        // What is written back after a toggle still contains the missing type...
        let written: Vec<String> = keys(&resolved).into_iter().chain(unresolved).collect();
        assert!(written.contains(&"widgets.example.com/v1/widgets".to_string()));

        // ...so it is pinned again once discovery offers the type.
        types.push(ty("widgets.example.com", "widgets", "Widget", &[], &["list", "watch", "get"]));
        let (resolved, unresolved) = resolve_favourites(&written, &types);
        assert_eq!(keys(&resolved), ["v1/pods", "apps/v1/deployments", "widgets.example.com/v1/widgets"]);
        assert!(unresolved.is_empty());
    }

    #[test]
    fn a_favourite_follows_the_served_version() {
        let types = sample_types();
        let saved = strings(&["policy/v1beta1/poddisruptionbudgets", "v1beta1/events", "nonsense"]);
        let (resolved, unresolved) = resolve_favourites(&saved, &types);
        assert_eq!(keys(&resolved), ["policy/v1/poddisruptionbudgets", "v1/events"]);
        assert_eq!(unresolved, ["nonsense"]);
        // The core `pods` is not the metrics API's `pods`.
        let (resolved, _) = resolve_favourites(&strings(&["metrics.k8s.io/v1beta1/pods"]), &types);
        assert_eq!(keys(&resolved), ["metrics.k8s.io/v1/pods"]);
    }
}
