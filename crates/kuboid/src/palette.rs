//! Command palette / type switcher (`cmd-k`, `:`): one input over a fuzzy-ranked, virtualized
//! list of resource types, actions and namespaces.
//!
//! Query forms: `po` (short names rank first), `pod api-7c` (type, then a name filter for its
//! table), `ns kube` (set the namespace filter to one namespace). The other open tabs (of every
//! window) and the clusters a new tab can be opened on are listed too, each with its cluster's
//! marker and name: `tab`, a route or a cluster name finds them.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use kuboid_core::fuzzy::fuzzy_match;
use kuboid_core::types::{ResourceType, TypeKey};

use crate::actions::{Cancel, Confirm, LIST_NAV_CONTEXT, SelectNext, SelectPrev, keys};
use crate::cluster_identity::{self, ClusterChoice, ClusterIdentity, Hue, OpenTabs, TabSummary};
use crate::components::{LinkClick as _, highlighted, kbd, list_row};
use crate::nav::{Disposition, Route, TabId, TableParams};
use crate::persist::SavedTarget;
use crate::session_state::{ClusterSession, find_type, namespace_summary, typed_namespace};
use crate::sidebar::match_type;

const ROW_HEIGHT: Pixels = px(32.);
const MAX_ROWS: usize = 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteCommand {
    GoToOverview,
    PickNamespaces,
    AllNamespaces,
    SwitchCluster,
    RefreshDiscovery,
    ToggleDebugHud,
    ToggleSidebar,
    CycleTheme,
    /// A new tab on the cluster picker.
    NewClusterTab,
    /// Alias, colour and caution mark of this tab's cluster.
    ClusterSettings,
    GroupTabsByCluster,
}

impl PaletteCommand {
    const ALL: [PaletteCommand; 11] = [
        PaletteCommand::GoToOverview,
        PaletteCommand::PickNamespaces,
        PaletteCommand::AllNamespaces,
        PaletteCommand::SwitchCluster,
        PaletteCommand::RefreshDiscovery,
        PaletteCommand::ToggleDebugHud,
        PaletteCommand::ToggleSidebar,
        PaletteCommand::CycleTheme,
        PaletteCommand::NewClusterTab,
        PaletteCommand::ClusterSettings,
        PaletteCommand::GroupTabsByCluster,
    ];

    fn label(self) -> &'static str {
        match self {
            PaletteCommand::GoToOverview => "Go to overview",
            PaletteCommand::PickNamespaces => "Pick namespaces…",
            PaletteCommand::AllNamespaces => "All namespaces",
            PaletteCommand::SwitchCluster => "Switch cluster…",
            PaletteCommand::RefreshDiscovery => "Refresh API resources",
            PaletteCommand::ToggleDebugHud => "Toggle debug HUD",
            PaletteCommand::ToggleSidebar => "Toggle sidebar",
            PaletteCommand::CycleTheme => "Toggle theme: system, light, dark",
            PaletteCommand::NewClusterTab => "New tab on another cluster…",
            PaletteCommand::ClusterSettings => "Cluster settings: alias, colour, caution…",
            PaletteCommand::GroupTabsByCluster => "Group tabs by cluster",
        }
    }

    fn keys(self) -> Option<&'static str> {
        match self {
            PaletteCommand::GoToOverview => Some(keys::OVERVIEW),
            PaletteCommand::PickNamespaces => Some(keys::NAMESPACES),
            PaletteCommand::AllNamespaces => Some(keys::ALL_NAMESPACES),
            PaletteCommand::SwitchCluster => Some(keys::DISCONNECT),
            PaletteCommand::RefreshDiscovery => Some(keys::REFRESH),
            PaletteCommand::ToggleDebugHud => Some(keys::DEBUG_HUD),
            PaletteCommand::ToggleSidebar => Some(keys::SIDEBAR),
            PaletteCommand::NewClusterTab => Some(keys::NEW_CLUSTER_TAB),
            PaletteCommand::CycleTheme | PaletteCommand::ClusterSettings | PaletteCommand::GroupTabsByCluster => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaletteChoice {
    /// Open the type's table, optionally with its search pre-filled.
    Table {
        key: TypeKey,
        search: Option<SharedString>,
    },
    Command(PaletteCommand),
    /// Set the namespace filter to exactly this namespace.
    Namespace(Arc<str>),
    /// Switch to this open tab, in whichever window it is.
    Tab(TabId),
    /// A new tab on this cluster: attached to its live session, or connected first.
    NewTabOn(SavedTarget),
}

/// An open tab the palette can switch to.
#[derive(Clone, Debug, PartialEq)]
pub struct TabEntry {
    pub id: TabId,
    /// Route, cluster and state in words (`cluster_identity::plain_tab_label`).
    pub name: String,
    /// The cluster's marker: its colour, hollow while the tab is not connected.
    pub marker: Option<(Hue, bool)>,
}

/// A cluster the palette can open a new tab on.
#[derive(Clone, Debug, PartialEq)]
pub struct ClusterEntry {
    pub choice: ClusterChoice,
    /// The cluster's alias or name, with the caution mark as a word.
    pub name: String,
    pub hue: Hue,
}

/// What the palette lists besides the session's types and namespaces.
#[derive(Clone, Debug, Default)]
pub struct Extras {
    pub tabs: Vec<TabEntry>,
    pub clusters: Vec<ClusterEntry>,
}

impl Extras {
    /// The other open tabs of every window and the clusters a new tab can be opened on.
    fn read(own: TabId, cx: &App) -> Self {
        let tab = |tab: TabSummary| {
            let identity = tab.title.identity(cx);
            TabEntry {
                id: tab.id,
                name: cluster_identity::plain_tab_label(&tab.title, identity.as_ref()),
                marker: identity.map(|identity| (identity.hue, tab.title.state.disconnected())),
            }
        };
        let cluster = |choice: ClusterChoice| {
            let identity = ClusterIdentity::of_target(&choice.target, cx);
            ClusterEntry { choice, name: identity.plain_label(), hue: identity.hue }
        };
        Self {
            tabs: OpenTabs::all(cx).into_iter().filter(|tab| tab.id != own).map(tab).collect(),
            clusters: cluster_identity::open_choices(cx).into_iter().map(cluster).collect(),
        }
    }
}

pub enum PaletteEvent {
    Chosen(PaletteChoice),
    /// A middle click on a result that opens a resource: open it where this says.
    ChosenIn(PaletteChoice, Disposition),
    Dismissed,
}

impl PaletteChoice {
    /// Where the choice navigates to, when that is all it does: a resource list (with its
    /// search) or the overview. This is what a middle click can open in a new tab.
    pub fn link(&self) -> Option<(Route, TableParams)> {
        match self {
            PaletteChoice::Table { key, search } => {
                Some((Route::Table(key.clone()), TableParams { search: search.clone(), search_cells: false }))
            }
            PaletteChoice::Command(PaletteCommand::GoToOverview) => Some((Route::Overview, TableParams::default())),
            _ => None,
        }
    }

    pub fn opens_resource(&self) -> bool {
        self.link().is_some()
    }
}

struct Item {
    choice: PaletteChoice,
    label: SharedString,
    ranges: Vec<Range<usize>>,
    detail: SharedString,
    icon: IconName,
    /// A cluster's marker in place of the icon: its colour, hollow when not connected.
    marker: Option<(Hue, bool)>,
}

pub struct Palette {
    session: Entity<ClusterSession>,
    input: Entity<InputState>,
    namespaces: Vec<Arc<str>>,
    extras: Extras,
    items: Vec<Item>,
    cursor: usize,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscription: Subscription,
}

impl EventEmitter<PaletteEvent> for Palette {}

impl Palette {
    /// The palette of the tab `tab` (which it does not offer to switch to).
    pub fn new(session: Entity<ClusterSession>, tab: TabId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Jump to a resource type, action or “ns name”"));
        let subscription = cx.subscribe_in(&input, window, |this: &mut Self, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.rank(cx);
            }
        });
        let namespaces = session.read(cx).namespace_names(cx);
        let mut this = Self {
            session,
            input,
            namespaces,
            extras: Extras::read(tab, cx),
            items: Vec::new(),
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscription: subscription,
        };
        this.rank(cx);
        this
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// Number of results currently listed (used by the self-test).
    pub fn result_count(&self) -> usize {
        self.items.len()
    }

    /// Replaces the query, as if typed (used by the self-test).
    pub fn set_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_value(query.to_string(), window, cx));
        self.rank(cx);
    }

    /// The label of the top result (used by the self-test).
    pub fn top_label(&self) -> Option<SharedString> {
        self.items.first().map(|item| item.label.clone())
    }

    /// Rebuilds the ranked result list for the current query.
    fn rank(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().to_string();
        let session = self.session.read(cx);
        let mut items = rank_with(&query, session.types(), &self.namespaces, &self.extras);
        // A `type name` search opens a table, which shows the selected namespaces only.
        if let Some(selected) = session.selected_namespaces() {
            let selection = namespace_summary(Some(selected));
            for item in &mut items {
                if let PaletteChoice::Table { key, search: Some(_) } = &item.choice
                    && session.type_by_key(key).is_some_and(|ty| ty.namespaced)
                {
                    item.detail = within_selection(&item.detail, &selection);
                }
            }
        }
        self.items = items;
        self.cursor = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        self.cursor = (self.cursor as isize + delta).clamp(0, self.items.len() as isize - 1) as usize;
        self.scroll.scroll_to_item(self.cursor, ScrollStrategy::Top);
        cx.notify();
    }

    fn confirm(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(item) = self.items.get(index) {
            cx.emit(PaletteEvent::Chosen(item.choice.clone()));
        }
    }

    /// Whether the result at `index` is a link: something a middle click opens in a new tab.
    /// Actions, namespaces and other tabs are not.
    fn is_link(&self, index: usize) -> bool {
        self.items.get(index).is_some_and(|item| item.choice.opens_resource())
    }

    /// Self-test: the labels of the results that switch to an open tab or open one on a cluster.
    pub fn extra_labels(&self) -> Vec<SharedString> {
        let extra = |item: &&Item| matches!(item.choice, PaletteChoice::Tab(_) | PaletteChoice::NewTabOn(_));
        self.items.iter().filter(extra).map(|item| item.label.clone()).collect()
    }

    fn render_row(&self, index: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme();
        let Some(item) = self.items.get(index) else { return div().into_any_element() };
        let shortcut = match &item.choice {
            PaletteChoice::Command(command) => command.keys(),
            _ => None,
        };
        let row = list_row(("palette-row", index), index == self.cursor, cx).h(ROW_HEIGHT).px_2().gap_2();
        let row = match item.marker {
            // The marker sits where the icon would; the cluster's name is in the label.
            Some((hue, hollow)) => {
                row.child(h_flex().w_4().flex_none().justify_center().child(cluster_identity::marker(hue, hollow, cx)))
            }
            None => row.child(Icon::new(item.icon.clone()).small().text_color(theme.muted_foreground)),
        };
        let link = self.is_link(index);
        row.child(div().flex_none().text_sm().child(highlighted(item.label.clone(), &item.ranges)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(item.detail.clone()),
            )
            .children(shortcut.map(kbd))
            .on_click(cx.listener(move |this, _, _, cx| this.confirm(index, cx)))
            // A middle click on a resource type, a `type name` search or "Go to overview" opens
            // it in a new tab; on anything else (an action, a namespace, another tab) it does
            // nothing.
            .when(link, |row| {
                row.on_middle_click(cx.listener(move |this, disposition: &Disposition, _, cx| {
                    if let Some(item) = this.items.get(index) {
                        cx.emit(PaletteEvent::ChosenIn(item.choice.clone(), *disposition));
                    }
                }))
            })
            .into_any_element()
    }
}

/// The detail of a search result that the global namespace selection (`selection`, as the
/// title bar words it) narrows.
fn within_selection(detail: &str, selection: &str) -> SharedString {
    format!("{detail} · in {selection}").into()
}

/// The ranked results for `query`: with no query every action and listable type in order;
/// otherwise fuzzy matches, exact kubectl names first, plus the `type name` and `ns name` forms.
#[cfg(test)]
fn rank_items(query: &str, types: &[ResourceType], namespaces: &[Arc<str>]) -> Vec<Item> {
    rank_with(query, types, namespaces, &Extras::default())
}

/// [`rank_items`] with the open tabs and the clusters of `extras`: after the actions when there
/// is no query, otherwise wherever their name (route, cluster, state) matches.
fn rank_with(query: &str, types: &[ResourceType], namespaces: &[Arc<str>], extras: &Extras) -> Vec<Item> {
    let query = query.trim();
    let mut scored: Vec<(i32, Item)> = Vec::new();
    let tab_item = |tab: &TabEntry, label: String, ranges: Vec<Range<usize>>| Item {
        choice: PaletteChoice::Tab(tab.id),
        label: label.into(),
        ranges,
        detail: "Switch to this tab".into(),
        icon: IconName::Frame,
        marker: tab.marker,
    };
    let tab_label = |tab: &TabEntry| format!("Tab: {}", tab.name);
    let cluster_item = |cluster: &ClusterEntry, label: String, ranges: Vec<Range<usize>>| Item {
        choice: PaletteChoice::NewTabOn(cluster.choice.target.clone()),
        label: label.into(),
        ranges,
        detail: if cluster.choice.connected {
            "Connected: opens at once, without signing in again"
        } else {
            "Recently used: connects first"
        }
        .into(),
        icon: IconName::Plus,
        marker: Some((cluster.hue, !cluster.choice.connected)),
    };
    let cluster_label = |cluster: &ClusterEntry| format!("New tab on {}", cluster.name);

    let type_item = |ty: &ResourceType, ranges: Vec<Range<usize>>| Item {
        choice: PaletteChoice::Table { key: ty.key.clone(), search: None },
        label: ty.kind.to_string().into(),
        ranges,
        detail: if ty.short_names.is_empty() {
            format!("{} · {}", ty.key.plural, ty.group_label())
        } else {
            format!("{} · {} · {}", ty.key.plural, ty.short_names.join(", "), ty.group_label())
        }
        .into(),
        icon: IconName::Frame,
        marker: None,
    };
    let command_item = |command: PaletteCommand, ranges: Vec<Range<usize>>| Item {
        choice: PaletteChoice::Command(command),
        label: command.label().into(),
        ranges,
        detail: "Action".into(),
        icon: IconName::SquareTerminal,
        marker: None,
    };

    if query.is_empty() {
        scored.extend(PaletteCommand::ALL.iter().map(|&command| (0, command_item(command, Vec::new()))));
        scored.extend(extras.tabs.iter().map(|tab| (0, tab_item(tab, tab_label(tab), Vec::new()))));
        scored.extend(extras.clusters.iter().map(|c| (0, cluster_item(c, cluster_label(c), Vec::new()))));
        scored.extend(types.iter().filter(|ty| ty.listable()).map(|ty| (0, type_item(ty, Vec::new()))));
    } else {
        let lower = query.to_ascii_lowercase();
        let ns_query = lower == "ns" || lower.starts_with("ns ");
        // `type name`: the first token names a type exactly, the rest filters its table.
        if let Some((first, rest)) = query.split_once(char::is_whitespace)
            && let rest = rest.trim()
            && !rest.is_empty()
            && let Some(ty) = find_type(types, first).filter(|ty| ty.listable())
        {
            let label: SharedString = format!("{} matching “{rest}”", ty.kind).into();
            // `ns name` is first of all the namespace filter (`ns` is also the short name of
            // the namespaces type, whose filtered table then comes after the namespaces).
            scored.push((
                if ns_query { 400 } else { i32::MAX },
                Item {
                    choice: PaletteChoice::Table { key: ty.key.clone(), search: Some(rest.to_string().into()) },
                    label,
                    ranges: Vec::new(),
                    detail: format!("{} · {}", ty.key.plural, ty.group_label()).into(),
                    icon: IconName::Search,
                    marker: None,
                },
            ));
        }
        for ty in types.iter().filter(|ty| ty.listable()) {
            if let Some((score, ranges)) = match_type(query, ty) {
                // Exact kubectl names always come first: short name, then plural, then kind.
                let exact = if ty.short_names.iter().any(|s| s.eq_ignore_ascii_case(&lower)) {
                    3000
                } else if *ty.key.plural == *lower {
                    2000
                } else if ty.kind.eq_ignore_ascii_case(&lower) {
                    1000
                } else {
                    0
                };
                scored.push((score + exact, type_item(ty, ranges)));
            }
        }
        for &command in &PaletteCommand::ALL {
            if let Some(m) = fuzzy_match(query, command.label()) {
                scored.push((m.score - 6, command_item(command, m.ranges.to_vec())));
            }
        }
        // Below the actions: a type or an action of that name is what was asked for first.
        for tab in &extras.tabs {
            let label = tab_label(tab);
            if let Some(m) = fuzzy_match(query, &label) {
                scored.push((m.score - 8, tab_item(tab, label, m.ranges.to_vec())));
            }
        }
        for cluster in &extras.clusters {
            let label = cluster_label(cluster);
            if let Some(m) = fuzzy_match(query, &label) {
                scored.push((m.score - 8, cluster_item(cluster, label, m.ranges.to_vec())));
            }
        }
        if ns_query {
            let mut listed = false;
            for ns in namespaces {
                let label = format!("ns {ns}");
                if let Some(m) = fuzzy_match(query, &label) {
                    listed = true;
                    scored.push((
                        m.score + 500,
                        Item {
                            choice: PaletteChoice::Namespace(ns.clone()),
                            label: label.into(),
                            ranges: m.ranges.to_vec(),
                            detail: "Show only this namespace, in every view".into(),
                            icon: IconName::Folder,
                            marker: None,
                        },
                    ));
                }
            }
            // A namespace the list does not show (the user may not be allowed to list
            // namespaces at all) can still be selected by typing its full name.
            // It comes after the listed matches, but first when there are none.
            if let Some(ns) = query.get(2..).and_then(|rest| typed_namespace(rest, namespaces)) {
                scored.push((
                    if listed { 350 } else { 450 },
                    Item {
                        choice: PaletteChoice::Namespace(ns.clone()),
                        label: format!("ns {ns}").into(),
                        ranges: Vec::new(),
                        detail: "Use this namespace (not in the list)".into(),
                        icon: IconName::Folder,
                        marker: None,
                    },
                ));
            }
        }
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    }
    scored.into_iter().map(|(_, item)| item).collect()
}

impl Focusable for Palette {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Palette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let count = self.items.len();
        let list_height = ROW_HEIGHT * count.clamp(1, MAX_ROWS) as f32;
        v_flex()
            .id("palette")
            .key_context(LIST_NAV_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| this.confirm(this.cursor, cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(PaletteEvent::Dismissed)))
            .w(px(600.))
            .max_w_full()
            .p_2()
            .gap_2()
            .child(Input::new(&self.input).prefix(Icon::new(IconName::Search).small()))
            .child(if count == 0 {
                h_flex()
                    .h(ROW_HEIGHT)
                    .px_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No results found")
                    .into_any_element()
            } else {
                uniform_list(
                    "palette-results",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.map(|index| this.render_row(index, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .h(list_height)
                .into_any_element()
            })
            .child(
                h_flex()
                    .gap_3()
                    .px_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(h_flex().gap_1().child(kbd("up")).child(kbd("down")).child("navigate"))
                    .child(h_flex().gap_1().child(kbd("enter")).child("open"))
                    .child(h_flex().gap_1().child(kbd("escape")).child("close"))
                    .child(div().flex_1())
                    .child("“po name” filters · “ns name” picks a namespace"),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_state::tests::sample_types;

    fn labels(items: &[Item]) -> Vec<&str> {
        items.iter().map(|item| &*item.label).collect()
    }

    fn namespaces() -> Vec<Arc<str>> {
        ["default", "kube-system", "payments", "payments-staging"].map(Arc::from).to_vec()
    }

    #[test]
    fn an_empty_query_lists_actions_then_listable_types() {
        let types = sample_types();
        let items = rank_items("  ", &types, &namespaces());
        let listable = types.iter().filter(|ty| ty.listable()).count();
        assert_eq!(items.len(), PaletteCommand::ALL.len() + listable);
        assert_eq!(items[0].choice, PaletteChoice::Command(PaletteCommand::GoToOverview));
        assert_eq!(&*items[PaletteCommand::ALL.len()].label, "ConfigMap");
        assert!(!labels(&items).contains(&"Binding"), "types that cannot be listed are left out");
    }

    fn extras() -> Extras {
        let tab = |id: u64, name: &str, marker| TabEntry { id: TabId(id), name: name.into(), marker };
        let cluster = |cluster: &str, name: &str, connected: bool| ClusterEntry {
            choice: ClusterChoice {
                target: SavedTarget {
                    provider: "kitt".into(),
                    cluster: cluster.into(),
                    title: name.into(),
                    choices: Vec::new(),
                },
                connected,
            },
            name: name.into(),
            hue: Hue::of_key(&format!("kitt/{cluster}")),
        };
        Extras {
            tabs: vec![
                tab(7, "Pod · default/api-0 — Prod East [caution]", Some((Hue::Pink, false))),
                tab(9, "Deployment — staging (session lost)", Some((Hue::Teal, true))),
                tab(11, "Select a cluster", None),
            ],
            clusters: vec![cluster("prod-east", "Prod East [caution]", true), cluster("dev", "Dev", false)],
        }
    }

    /// The tab switcher: the other open tabs and the clusters a tab can be opened on are listed
    /// after the actions, each named in words, and found by route, cluster or state.
    #[test]
    fn open_tabs_and_clusters_are_listed_and_found_by_cluster_name() {
        let (types, extras) = (sample_types(), extras());
        let items = rank_with("", &types, &namespaces(), &extras);
        let at = PaletteCommand::ALL.len();
        assert_eq!(
            labels(&items[at..at + 5]),
            [
                "Tab: Pod · default/api-0 — Prod East [caution]",
                "Tab: Deployment — staging (session lost)",
                "Tab: Select a cluster",
                "New tab on Prod East [caution]",
                "New tab on Dev"
            ]
        );
        assert_eq!(items[at].choice, PaletteChoice::Tab(TabId(7)));
        assert_eq!(items[at].marker, Some((Hue::Pink, false)), "the marker is drawn where the icon would be");
        assert_eq!(items[at + 1].marker, Some((Hue::Teal, true)), "hollow: not connected");
        assert_eq!(items[at + 2].marker, None, "a picker tab is on no cluster");
        assert!(matches!(&items[at + 3].choice, PaletteChoice::NewTabOn(target) if target.cluster == "prod-east"));
        assert!(items[at + 3].detail.contains("without signing in again"), "a connected cluster is attached to");
        assert!(items[at + 4].detail.contains("connects first"));
        assert_eq!(items[at + 4].marker.map(|(_, hollow)| hollow), Some(true));

        // By cluster name: both the tab on it and the offer of a new one.
        let found = rank_with("prod east", &types, &namespaces(), &extras);
        let found = labels(&found);
        assert!(
            found.contains(&"Tab: Pod · default/api-0 — Prod East [caution]")
                && found.contains(&"New tab on Prod East [caution]")
        );
        assert!(!found.contains(&"New tab on Dev"));
        // By state, and by the word "tab".
        let lost = rank_with("session lost", &types, &namespaces(), &extras);
        assert_eq!(lost.first().map(|item| &*item.label), Some("Tab: Deployment — staging (session lost)"));
        let tabs = rank_with("tab:", &types, &namespaces(), &extras);
        assert_eq!(tabs.iter().filter(|item| matches!(item.choice, PaletteChoice::Tab(_))).count(), 3);
        // A type of that name still comes first.
        let top = rank_with("deployment", &types, &namespaces(), &extras);
        assert!(matches!(&top[0].choice, PaletteChoice::Table { key, .. } if &*key.plural == "deployments"));
        // Without extras nothing of the kind is listed.
        assert!(rank_items("tab", &types, &namespaces()).iter().all(|item| item.marker.is_none()));
    }

    /// A middle click opens resource lists in a new tab; on an action, a namespace or another
    /// tab it does nothing.
    #[test]
    fn only_results_that_open_a_resource_are_links() {
        let pods = TypeKey::new("", "v1", "pods");
        assert!(PaletteChoice::Table { key: pods.clone(), search: None }.opens_resource());
        let search = PaletteChoice::Table { key: pods.clone(), search: Some("api".into()) }.link();
        let (route, params) = search.expect("a link");
        assert_eq!((route, params.search.as_deref(), params.search_cells), (Route::Table(pods), Some("api"), false));
        let overview = PaletteChoice::Command(PaletteCommand::GoToOverview).link().map(|(route, _)| route);
        assert_eq!(overview, Some(Route::Overview));
        assert!(!PaletteChoice::Command(PaletteCommand::ToggleSidebar).opens_resource());
        assert!(!PaletteChoice::Command(PaletteCommand::NewClusterTab).opens_resource());
        assert!(!PaletteChoice::Namespace("default".into()).opens_resource());
        assert!(!PaletteChoice::Tab(TabId(1)).opens_resource());
        let target =
            SavedTarget { provider: "demo".into(), cluster: "x".into(), title: String::new(), choices: vec![] };
        assert!(!PaletteChoice::NewTabOn(target).opens_resource());
    }

    #[test]
    fn exact_kubectl_names_rank_first() {
        let types = sample_types();
        let top = |query: &str| rank_items(query, &types, &namespaces()).first().map(|item| item.choice.clone());
        let table = |group: &str, plural: &str| {
            Some(PaletteChoice::Table { key: TypeKey::new(group, "v1", plural), search: None })
        };
        // `po` also fuzzy-matches PodDisruptionBudget and "Go to overview"; the short name wins.
        assert_eq!(top("po"), table("", "pods"));
        assert_eq!(top("PO"), table("", "pods"));
        assert_eq!(top("pods"), table("", "pods"));
        assert_eq!(top("pod"), table("", "pods"));
        assert_eq!(top("pdb"), table("policy", "poddisruptionbudgets"));
        assert_eq!(top("deploy"), table("apps", "deployments"));
        assert_eq!(top("cm"), table("", "configmaps"));
        assert_eq!(top("zzzz"), None);
    }

    #[test]
    fn type_then_name_opens_the_table_filtered() {
        let types = sample_types();
        let items = rank_items("po api-7c", &types, &namespaces());
        assert_eq!(
            items[0].choice,
            PaletteChoice::Table { key: TypeKey::new("", "v1", "pods"), search: Some("api-7c".into()) }
        );
        assert_eq!(&*items[0].label, "Pod matching “api-7c”");

        // The rest of the query is kept verbatim, inner spaces included.
        let items = rank_items("deploy  web  frontend ", &types, &namespaces());
        assert_eq!(
            items[0].choice,
            PaletteChoice::Table {
                key: TypeKey::new("apps", "v1", "deployments"),
                search: Some("web  frontend".into())
            }
        );

        // Not a type name, or a type that cannot be listed: no filtered entry.
        for query in ["nothing here", "binding x", "po "] {
            let items = rank_items(query, &types, &namespaces());
            assert!(
                !items.iter().any(|item| matches!(&item.choice, PaletteChoice::Table { search: Some(_), .. })),
                "{query:?}"
            );
        }
    }

    #[test]
    fn a_search_result_says_which_namespaces_it_searches() {
        assert_eq!(&*within_selection("pods · Core", "payments"), "pods · Core · in payments");
        assert_eq!(&*within_selection("pods · Core", "3 namespaces"), "pods · Core · in 3 namespaces");
    }

    #[test]
    fn ns_queries_offer_namespaces() {
        let types = sample_types();
        let picks = |query: &str| -> Vec<Arc<str>> {
            rank_items(query, &types, &namespaces())
                .into_iter()
                .filter_map(|item| match item.choice {
                    PaletteChoice::Namespace(ns) => Some(ns),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(picks("ns").len(), 4, "a bare `ns` lists every namespace");
        // The typed name itself is offered last: it may exist without being listed.
        assert_eq!(picks("ns pay").iter().map(|ns| &**ns).collect::<Vec<_>>(), ["payments", "payments-staging", "pay"]);
        assert_eq!(picks("ns kube").iter().map(|ns| &**ns).collect::<Vec<_>>(), ["kube-system", "kube"]);
        assert_eq!(picks("ns payments").iter().map(|ns| &**ns).collect::<Vec<_>>(), ["payments", "payments-staging"]);
        assert!(picks("pay").is_empty(), "namespaces are only offered after `ns`");
        assert!(picks("nsx").is_empty());

        // The namespace outranks the Namespace type and the namespace actions.
        let items = rank_items("ns kube", &types, &namespaces());
        assert_eq!(items[0].choice, PaletteChoice::Namespace("kube-system".into()));
        assert_eq!(&*items[0].label, "ns kube-system");
        let filtered = PaletteChoice::Table { key: TypeKey::new("", "v1", "namespaces"), search: Some("kube".into()) };
        assert_eq!(items[1].choice, filtered, "the namespaces table filtered by name comes next");
    }

    /// A user who may not list namespaces sees none (or only the kubeconfig default), and must
    /// still be able to select the one they have access to.
    #[test]
    fn an_unlisted_namespace_can_be_typed_in_full() {
        let types = sample_types();
        for listed in [Vec::new(), vec![Arc::<str>::from("default")]] {
            let items = rank_items("ns team-payments", &types, &listed);
            assert_eq!(items[0].choice, PaletteChoice::Namespace("team-payments".into()), "{listed:?}");
            assert_eq!(&*items[0].detail, "Use this namespace (not in the list)");
        }
        // Not a namespace name: nothing to offer.
        for query in ["ns Team_A", "ns -x", "ns a b", "ns"] {
            let items = rank_items(query, &types, &[]);
            assert!(!items.iter().any(|item| matches!(item.choice, PaletteChoice::Namespace(_))), "{query:?}");
        }
    }

    #[test]
    fn actions_are_found_by_name() {
        let types = sample_types();
        let items = rank_items("debug", &types, &namespaces());
        assert_eq!(items[0].choice, PaletteChoice::Command(PaletteCommand::ToggleDebugHud));
        let items = rank_items("switch", &types, &namespaces());
        assert_eq!(items[0].choice, PaletteChoice::Command(PaletteCommand::SwitchCluster));
        for command in PaletteCommand::ALL {
            assert!(!command.label().is_empty());
        }
    }
}
