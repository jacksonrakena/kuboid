//! A tab: the unit a window shows one of and that can be moved between windows. Its content is
//! the cluster picker, a connected [`Workspace`] (with the tab's share in that cluster's
//! session), or, for a tab restored from the state file, a placeholder that connects when the
//! tab is first shown.
//!
//! Only the owning [`crate::window_shell::WindowShell`] calls `activate`, `deactivate` and
//! `rehome`, always with its own window.

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    WeakFocusHandle, Window, div,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, v_flex};

use crate::actions::{Confirm, Disconnect, LIST_NAV_CONTEXT};
use crate::cluster_identity::{self, ClusterIdentity};
use crate::nav::{Disposition, Route, TabId, TableParams, WindowHome};
use crate::persist::{AppState, SavedTab, SavedTarget};
use crate::session_state::{ConnectTarget, ReconnectState, SessionEvent};
use crate::sessions::{ClusterKey, SessionLease, Sessions};
use crate::table_view::TableViews;
use crate::welcome::{Welcome, WelcomeConnected};
use crate::workspace::{Chrome, RouteKind, Start, Workspace, WorkspaceEvent};

/// Whether a tab restored from the state file connects by itself when it is first shown. With
/// `false` it stays a placeholder until the user presses Connect (a provider may issue
/// credentials on connect, which a mere restart then never does unasked).
pub const RESTORE_AUTOCONNECT: bool = true;

/// What the tab strip draws for a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabKind {
    Picker,
    Overview,
    Table,
    Object,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabState {
    /// The cluster picker, waiting for a choice.
    Idle,
    Connecting,
    Live,
    /// The session's credentials stopped working and a reconnect is running.
    Reconnecting,
    /// The session's credentials stopped working.
    Lost,
    /// Restored, not connected yet.
    Dormant,
}

impl TabState {
    /// The state in a word, for tooltips and menus; `None` for a picker waiting for a choice.
    pub fn word(self) -> Option<&'static str> {
        match self {
            TabState::Idle => None,
            TabState::Connecting => Some("connecting"),
            TabState::Live => Some("live"),
            TabState::Reconnecting => Some("reconnecting"),
            TabState::Lost => Some("session lost"),
            TabState::Dormant => Some("not connected"),
        }
    }

    /// The tab has no working connection right now: its cluster marker is drawn hollow.
    pub fn disconnected(self) -> bool {
        matches!(self, TabState::Lost | TabState::Reconnecting | TabState::Dormant)
    }
}

/// A tab as its window's strip shows it. Cached on the tab: the shell reads nothing deeper.
#[derive(Clone, Debug, PartialEq)]
pub struct TabTitle {
    /// The cluster's name as its provider gives it.
    pub cluster: Option<SharedString>,
    /// `provider/cluster`: what the cluster's identity (colour, alias, caution mark) and its
    /// session go by. `None` for a tab on no cluster.
    pub key: Option<SharedString>,
    /// The route: "Overview", "Pod", "Pod · default/api-0"; or what the picker is doing.
    pub what: SharedString,
    pub kind: TabKind,
    pub state: TabState,
    /// Provider, cluster id, option choices and (once connected) the context, for the tooltip.
    pub detail: SharedString,
    /// The namespace filter of the tab's cluster, in a few words; `None` when not connected.
    pub namespaces: Option<SharedString>,
}

impl TabTitle {
    fn picker(connecting: Option<SharedString>) -> Self {
        Self {
            cluster: None,
            key: None,
            what: connecting.clone().unwrap_or_else(|| "Select a cluster".into()),
            kind: TabKind::Picker,
            state: if connecting.is_some() { TabState::Connecting } else { TabState::Idle },
            detail: SharedString::default(),
            namespaces: None,
        }
    }

    /// The title of a tab that has only its saved state: no session to ask for kinds, so
    /// resource types go by their plural.
    pub fn of_saved(saved: &SavedTab) -> Self {
        let Some(target) = &saved.target else { return Self::picker(None) };
        let (what, kind) = match saved.current() {
            None | Some(Route::Overview) => ("Overview".to_string(), TabKind::Overview),
            Some(Route::Table(key)) => (key.plural.to_string(), TabKind::Table),
            Some(Route::Object { r, .. }) => (
                match &r.namespace {
                    Some(ns) => format!("{} · {ns}/{}", r.ty.plural, r.name),
                    None => format!("{} · {}", r.ty.plural, r.name),
                },
                TabKind::Object,
            ),
        };
        let cluster = if target.title.is_empty() { &target.cluster } else { &target.title };
        Self {
            cluster: Some(cluster.clone().into()),
            key: Some(AppState::cluster_key(&target.provider, &target.cluster).into()),
            what: what.into(),
            kind,
            state: TabState::Dormant,
            detail: target_detail(
                &target.provider,
                &target.cluster,
                target.choices.iter().map(|(k, v)| (&**k, &**v)),
                None,
            ),
            namespaces: None,
        }
    }

    /// How the tab's cluster is shown (colour, alias, caution mark); `None` on no cluster.
    pub fn identity(&self, cx: &App) -> Option<ClusterIdentity> {
        let (key, cluster) = (self.key.as_ref()?, self.cluster.as_ref()?);
        Some(ClusterIdentity::of(key, cluster, cx))
    }

    /// The title of a window whose active tab this is; the cluster by its alias when it has one.
    pub fn window_title(&self, identity: Option<&ClusterIdentity>) -> String {
        match (identity, &self.cluster) {
            (Some(identity), _) => format!("{} — {} — Kuboid", self.what, identity.plain_label()),
            (None, Some(cluster)) => format!("{} — {cluster} — Kuboid", self.what),
            (None, None) => "Kuboid".to_string(),
        }
    }

    /// Everything, for the tooltip, one fact per line: the full route; the cluster (alias and
    /// name) with its connection state in words and the caution mark; provider, cluster id,
    /// option choices and context; the namespace filter.
    pub fn tooltip(&self, identity: Option<&ClusterIdentity>) -> String {
        let state = self.state.word();
        let Some(cluster) = &self.cluster else {
            return match state {
                Some(state) => format!("{} ({state})", self.what),
                None => self.what.to_string(),
            };
        };
        let name = identity.map_or_else(|| cluster.to_string(), ClusterIdentity::full_name);
        let mut lines = vec![self.what.to_string()];
        let mut line = format!("Cluster: {name}");
        if let Some(state) = state {
            line.push_str(&format!(" — {state}"));
        }
        if identity.is_some_and(|identity| identity.caution) {
            line.push_str(" — marked caution");
        }
        lines.push(line);
        if !self.detail.is_empty() {
            lines.push(self.detail.to_string());
        }
        if let Some(namespaces) = &self.namespaces {
            lines.push(format!("Namespaces: {namespaces}"));
        }
        lines.join("\n")
    }
}

/// `provider / cluster id`, the option choices and, once connected, what the session says of
/// itself (the context and server).
fn target_detail<'a>(
    provider: &str,
    cluster: &str,
    choices: impl Iterator<Item = (&'a str, &'a str)>,
    context: Option<&str>,
) -> SharedString {
    let mut text = format!("{provider} / {cluster}");
    for (key, value) in choices {
        text.push_str(&format!(" · {key}: {value}"));
    }
    if let Some(context) = context.filter(|context| !context.is_empty()) {
        text.push_str(&format!(" · {context}"));
    }
    text.into()
}

pub enum TabEvent {
    /// The title, route or state changed: repaint the strip, save the layout.
    Changed,
    /// Open a sibling tab or window on the same cluster.
    Open(OpenTab),
    CycleTheme,
    /// Something the tab's content asks of the window it is in.
    Command(TabCommand),
}

/// What a tab's content (the palette, the toolbar) asks of the window's shell.
#[derive(Clone, Debug, PartialEq)]
pub enum TabCommand {
    /// Show the open tab with this id, in whichever window it is (the palette's tab switcher).
    Activate(TabId),
    /// Open a new tab on this cluster, attaching to its live session when it has one (nothing
    /// is authenticated again then); `None`: on the cluster picker.
    OpenCluster(Option<SavedTarget>),
    /// Show the settings (alias, colour, caution mark) of the asking tab's cluster.
    ClusterSettings,
    /// Sort the strip so that each cluster's tabs sit together.
    GroupByCluster,
}

pub struct OpenTab {
    pub lease: SessionLease,
    pub route: Route,
    pub params: TableParams,
    pub disposition: Disposition,
    pub chrome: Chrome,
}

impl OpenTab {
    pub fn into_init(self) -> TabInit {
        TabInit::Connected { lease: self.lease, start: Start::at(self.route, self.params, self.chrome) }
    }
}

/// What a new tab starts as.
pub enum TabInit {
    /// The cluster picker; `autoconnect` (launching with `KUBOID_DEMO`) connects at once.
    Picker { autoconnect: Option<ConnectTarget> },
    /// On a cluster another tab is already connected to, sharing its session.
    Connected { lease: SessionLease, start: Start },
    /// From saved state (restore, reopen closed, duplicate): connects when first shown.
    Saved(SavedTab),
}

enum TabContent {
    Dormant(SavedTab),
    /// `resume`: what to restore once the connect that is running has succeeded.
    Welcome {
        view: Entity<Welcome>,
        resume: Option<SavedTab>,
    },
    Workspace {
        view: Entity<Workspace>,
        lease: SessionLease,
    },
}

pub struct Tab {
    id: TabId,
    home: WindowHome,
    content: TabContent,
    /// This is the active tab of its window.
    active: bool,
    title: TabTitle,
    /// What had focus when the tab was last switched away from.
    last_focus: Option<WeakFocusHandle>,
    focus_handle: FocusHandle,
    /// Subscriptions to the current content.
    _content: Vec<Subscription>,
    _release: Subscription,
}

impl EventEmitter<TabEvent> for Tab {}

impl Tab {
    /// A tab in `window`. It starts out in the background; the shell activates it.
    pub fn new(id: TabId, init: TabInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let release = cx.on_release(|this: &mut Self, cx| {
            // The lease goes first, so that the sweep finds one holder fewer.
            this.forget_views(cx);
            this.content = TabContent::Dormant(SavedTab::default());
            this._content.clear();
            Sessions::sweep(cx);
        });
        let mut this = Self {
            id,
            home: WindowHome::new(window.window_handle()),
            content: TabContent::Dormant(SavedTab::default()),
            active: false,
            title: TabTitle::picker(None),
            last_focus: None,
            focus_handle: cx.focus_handle(),
            _content: Vec::new(),
            _release: release,
        };
        match init {
            TabInit::Picker { autoconnect } => {
                let view = this.show_picker(None, window, cx);
                if let Some(target) = autoconnect {
                    view.update(cx, |welcome, cx| welcome.connect_to(target, cx));
                }
            }
            TabInit::Connected { lease, start } => this.show_workspace(lease, start, window, cx),
            TabInit::Saved(saved) => this.content = TabContent::Dormant(saved),
        }
        this.title = this.compute_title(cx);
        this
    }

    pub fn id(&self) -> TabId {
        self.id
    }

    pub fn title(&self) -> &TabTitle {
        &self.title
    }

    pub fn workspace(&self) -> Option<&Entity<Workspace>> {
        match &self.content {
            TabContent::Workspace { view, .. } => Some(view),
            _ => None,
        }
    }

    pub fn welcome(&self) -> Option<&Entity<Welcome>> {
        match &self.content {
            TabContent::Welcome { view, .. } => Some(view),
            _ => None,
        }
    }

    /// Restored and not connected yet.
    pub fn is_dormant(&self) -> bool {
        matches!(self.content, TabContent::Dormant(_))
    }

    /// Everything needed to bring this tab back: after a restart, or when it is reopened.
    pub fn to_saved(&self, cx: &App) -> SavedTab {
        match &self.content {
            TabContent::Dormant(saved) => saved.clone(),
            TabContent::Welcome { resume, .. } => resume.clone().unwrap_or_default(),
            TabContent::Workspace { view, .. } => view.read(cx).to_saved(self.id, cx),
        }
    }

    /// What a tab opened next to this one starts as: the same cluster at its overview, sharing
    /// the session, or the cluster picker when this tab is not connected.
    pub fn sibling(&self, cx: &App) -> TabInit {
        match &self.content {
            TabContent::Workspace { view, lease } => TabInit::Connected {
                lease: lease.clone(),
                start: Start::at(Route::Overview, TableParams::default(), view.read(cx).chrome(cx)),
            },
            _ => TabInit::Picker { autoconnect: None },
        }
    }

    // ----- content -----

    fn show_picker(
        &mut self,
        resume: Option<SavedTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Welcome> {
        let view = cx.new(|cx| Welcome::new(window, cx));
        self._content = vec![
            // Subscribed before any connect is started: a cluster that is already live answers
            // at once.
            cx.subscribe(&view, |this: &mut Self, welcome, _: &WelcomeConnected, cx| {
                if let Some(lease) = welcome.update(cx, |welcome, _| welcome.take_connected()) {
                    this.in_window(cx, move |this, window, cx| this.connected(lease, window, cx));
                }
            }),
            cx.observe(&view, |this, _, cx| this.refresh_title(cx)),
        ];
        self.content = TabContent::Welcome { view: view.clone(), resume };
        self.last_focus = None;
        view
    }

    fn show_workspace(&mut self, lease: SessionLease, start: Start, window: &mut Window, cx: &mut Context<Self>) {
        let session = lease.session().clone();
        let (id, home) = (self.id, self.home.clone());
        let view = cx.new(|cx| Workspace::new(session.clone(), id, home, start, window, cx));
        self._content = vec![
            cx.subscribe(&view, |this: &mut Self, _, event: &WorkspaceEvent, cx| match event {
                WorkspaceEvent::SwitchCluster(target) => {
                    let target = target.clone();
                    this.in_window(cx, move |this, window, cx| this.disconnect(target, window, cx));
                }
                WorkspaceEvent::CycleTheme => cx.emit(TabEvent::CycleTheme),
                WorkspaceEvent::OpenTab { route, params, disposition } => {
                    if let TabContent::Workspace { view, lease } = &this.content {
                        cx.emit(TabEvent::Open(OpenTab {
                            lease: lease.clone(),
                            route: route.clone(),
                            params: params.clone(),
                            disposition: *disposition,
                            chrome: view.read(cx).chrome(cx),
                        }));
                    }
                }
                WorkspaceEvent::Changed => this.refresh_title(cx),
                WorkspaceEvent::Command(command) => cx.emit(TabEvent::Command(command.clone())),
            }),
            cx.subscribe(&session, |this: &mut Self, _, _: &SessionEvent, cx| this.refresh_title(cx)),
        ];
        self.content = TabContent::Workspace { view, lease };
        self.last_focus = None;
    }

    /// The picker connected (or attached to a live session): this tab becomes a workspace, on
    /// the routes it was restored with when it was waiting for exactly this cluster.
    fn connected(&mut self, lease: SessionLease, window: &mut Window, cx: &mut Context<Self>) {
        let TabContent::Welcome { resume, .. } = &mut self.content else { return };
        let key = lease.session().read(cx).target().prefs_key();
        let resume = resume.take().filter(|saved| {
            saved.target.as_ref().is_some_and(|target| ConnectTarget::from_saved(target).prefs_key() == key)
        });
        let start = match resume {
            Some(saved) => Start::restore(self.id, &saved, cx),
            None => Start::at(Route::Overview, TableParams::default(), Chrome::default()),
        };
        self.show_workspace(lease, start, window, cx);
        self.content_changed(window, cx);
    }

    /// Gives up this tab's share in the session and shows the cluster picker; the session
    /// closes after its grace period unless another tab holds it. With a target, connects to
    /// it at once.
    pub fn disconnect(&mut self, target: Option<ConnectTarget>, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.content, TabContent::Workspace { .. }) {
            return;
        }
        // Replacing the content drops the workspace and the lease.
        self.forget_views(cx);
        let view = self.show_picker(None, window, cx);
        cx.defer(Sessions::sweep);
        if let Some(target) = target {
            view.update(cx, |welcome, cx| welcome.connect_to(target, cx));
        }
        self.content_changed(window, cx);
    }

    /// The tab is closing or leaving its cluster: what its tables remembered (search, sort,
    /// selection, scroll) goes with it. The panes themselves are released only after this, and
    /// save their view once more as they go: the navigator they share is retired first, so
    /// that this last save is dropped instead of outliving the tab or greeting the next
    /// cluster's table of the same type.
    fn forget_views(&mut self, cx: &mut App) {
        if let TabContent::Workspace { view, .. } = &self.content {
            view.read(cx).navigator().retire();
        }
        TableViews::forget(self.id, cx);
        // A pod of the same name on the next cluster is another pod.
        crate::logs_view::forget_tab(self.id, cx);
    }

    /// Connects a restored tab: straight to its workspace when the cluster is live already
    /// (another tab got there first), otherwise through the picker, which shows the progress
    /// and, on failure, the error and a retry. The tab joins whatever session its cluster has
    /// or is getting: the option choices it was saved with count only when there is none, so
    /// showing an old tab never swaps the connection under the cluster's other tabs.
    fn wake(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let TabContent::Dormant(saved) = &self.content else { return };
        let saved = saved.clone();
        let Some(target) = saved.target.as_ref().map(ConnectTarget::from_saved) else {
            self.show_picker(None, window, cx);
            return self.content_changed(window, cx);
        };
        match Sessions::lease(&ClusterKey::of(&target), cx) {
            Some(lease) => {
                let start = Start::restore(self.id, &saved, cx);
                self.show_workspace(lease, start, window, cx);
            }
            None => {
                let view = self.show_picker(Some(saved), window, cx);
                view.update(cx, |welcome, cx| welcome.resume_to(target, cx));
            }
        }
        self.content_changed(window, cx);
    }

    /// The content was replaced while the tab exists: an active tab shows and focuses it.
    fn content_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active {
            if let TabContent::Workspace { view, .. } = &self.content {
                view.update(cx, |workspace, cx| workspace.set_active(true, window, cx));
            }
            self.focus_content(window, cx);
        }
        self.refresh_title(cx);
        cx.notify();
    }

    /// Runs `f` with the window this tab is in once the current update has finished.
    fn in_window(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) {
        let (home, weak) = (self.home.clone(), cx.weak_entity());
        cx.defer(move |cx| {
            home.update(cx, |window, cx| weak.update(cx, |this, cx| f(this, window, cx)).ok());
        });
    }

    fn compute_title(&self, cx: &App) -> TabTitle {
        match &self.content {
            TabContent::Dormant(saved) => TabTitle::of_saved(saved),
            TabContent::Welcome { view, resume } => {
                let connecting = view.read(cx).connecting_to();
                let mut title = TabTitle::picker(connecting);
                // A restored tab that is connecting keeps the name of what it will show.
                if let (Some(saved), TabState::Connecting) = (resume, title.state) {
                    title = TabTitle { state: TabState::Connecting, ..TabTitle::of_saved(saved) };
                }
                title
            }
            TabContent::Workspace { view, lease } => {
                let session = lease.session().read(cx);
                let workspace = view.read(cx);
                let target = session.target();
                let state = match (session.lost(), session.reconnect_state()) {
                    (None, _) => TabState::Live,
                    (Some(_), ReconnectState::Running(_)) => TabState::Reconnecting,
                    (Some(_), _) => TabState::Lost,
                };
                TabTitle {
                    cluster: Some(session.session().display_name().to_string().into()),
                    key: Some(target.prefs_key().into()),
                    what: workspace.route_title(cx),
                    kind: match workspace.route_kind() {
                        RouteKind::Overview => TabKind::Overview,
                        RouteKind::Table => TabKind::Table,
                        RouteKind::Object => TabKind::Object,
                    },
                    state,
                    detail: target_detail(
                        &target.provider_id,
                        &target.cluster_id,
                        target.choices.iter().map(|(k, v)| (&**k, &**v)),
                        Some(session.session().detail()),
                    ),
                    namespaces: Some(session.namespace_summary()),
                }
            }
        }
    }

    fn refresh_title(&mut self, cx: &mut Context<Self>) {
        let title = self.compute_title(cx);
        if title != self.title {
            self.title = title;
            cx.emit(TabEvent::Changed);
            cx.notify();
        }
    }

    // ----- called by the owning shell, with its window -----

    /// The tab became the window's active one: a restored tab connects, a workspace that fell
    /// behind catches up, and focus returns to where it was.
    pub fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active = true;
        if self.is_dormant() && RESTORE_AUTOCONNECT {
            return self.wake(window, cx);
        }
        if let TabContent::Workspace { view, .. } = &self.content {
            view.update(cx, |workspace, cx| workspace.set_active(true, window, cx));
        }
        self.focus_content(window, cx);
        cx.notify();
    }

    /// Another tab took over (or this one is leaving the window): remember where focus was
    /// and close what must not stay open unseen.
    pub fn deactivate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::replace(&mut self.active, false) {
            return;
        }
        self.last_focus = window
            .focused(cx)
            .filter(|focused| self.focus_handle.contains(focused, window))
            .map(|focused| focused.downgrade());
        if let TabContent::Workspace { view, .. } = &self.content {
            view.update(cx, |workspace, cx| workspace.set_active(false, window, cx));
        }
    }

    /// The tab is in `window` from now on. Whatever is bound to the window it came from (text
    /// inputs, above all) is renewed; everything else moves as it is.
    pub fn rehome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.home.set(window.window_handle());
        match &self.content {
            TabContent::Dormant(_) => {}
            TabContent::Welcome { view, .. } => view.update(cx, |welcome, cx| welcome.rehome(window, cx)),
            TabContent::Workspace { view, .. } => view.update(cx, |workspace, cx| workspace.rehome(window, cx)),
        }
        cx.notify();
    }

    /// Puts keyboard focus into the tab: where it was when the tab was last left, if that
    /// still exists, else the content's natural place.
    pub fn focus_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(focus) = self.last_focus.take().and_then(|focus| focus.upgrade()) {
            return window.focus(&focus, cx);
        }
        match &self.content {
            TabContent::Dormant(_) => window.focus(&self.focus_handle, cx),
            TabContent::Welcome { view, .. } => view.update(cx, |welcome, cx| welcome.focus_search(window, cx)),
            TabContent::Workspace { view, .. } => view.update(cx, |workspace, cx| workspace.focus_pane(window, cx)),
        }
    }

    fn render_dormant(&self, saved: &SavedTab, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let title = TabTitle::of_saved(saved);
        let identity = title.identity(cx);
        v_flex()
            .id("dormant-tab")
            .key_context(LIST_NAV_CONTEXT)
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.wake(window, cx)))
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(Icon::new(IconName::LayoutDashboard).large().text_color(theme.muted_foreground))
            .children(identity.map(|identity| {
                div()
                    .text_lg()
                    .font_weight(FontWeight::MEDIUM)
                    .child(cluster_identity::chip(&identity, true, cx))
                    .id("dormant-cluster")
                    .tooltip(crate::components::tooltip(format!("{} — not connected", identity.full_name())))
            }))
            .child(div().text_sm().text_color(theme.muted_foreground).child(title.what.clone()))
            .child(
                Button::new("connect-dormant")
                    .label("Connect")
                    .primary()
                    .tooltip("Connect to this cluster and show the tab as it was (enter)")
                    .on_click(cx.listener(|this, _, window, cx| this.wake(window, cx))),
            )
    }
}

impl Focusable for Tab {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Tab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(("tab-content", self.id.0))
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Disconnect, window, cx| this.disconnect(None, window, cx)))
            .size_full()
            .child(match &self.content {
                TabContent::Dormant(saved) => self.render_dormant(saved, cx).into_any_element(),
                TabContent::Welcome { view, .. } => view.clone().into_any_element(),
                TabContent::Workspace { view, .. } => view.clone().into_any_element(),
            })
    }
}

#[cfg(test)]
mod tests {
    use kuboid_core::types::{ObjectRef, TypeKey};

    use super::*;
    use crate::nav::ObjectTab;
    use crate::persist::{SavedRoute, SavedTarget};

    fn target(cluster: &str, title: &str) -> SavedTarget {
        SavedTarget {
            provider: "kitt".into(),
            cluster: cluster.into(),
            title: title.into(),
            choices: vec![("role".into(), "read".into())],
        }
    }

    fn saved(route: Route) -> SavedTab {
        SavedTab {
            target: Some(target("prod-east", "Prod East")),
            history: vec![SavedRoute::Overview, SavedRoute::of(&route)],
            index: 1,
            ..SavedTab::default()
        }
    }

    #[test]
    fn a_saved_tab_is_titled_by_its_cluster_and_current_route() {
        let picker = TabTitle::of_saved(&SavedTab::default());
        assert_eq!((picker.kind, picker.state, picker.cluster.clone()), (TabKind::Picker, TabState::Idle, None));
        assert_eq!(picker.window_title(None), "Kuboid");
        assert_eq!(picker.tooltip(None), "Select a cluster");
        assert_eq!(picker.key, None, "a picker tab is on no cluster");

        let table = TabTitle::of_saved(&saved(Route::Table(TypeKey::new("apps", "v1", "deployments"))));
        assert_eq!((&*table.what, table.kind, table.state), ("deployments", TabKind::Table, TabState::Dormant));
        assert_eq!(table.cluster.as_deref(), Some("Prod East"));
        assert_eq!(table.key.as_deref(), Some("kitt/prod-east"), "the key its identity and session go by");
        assert_eq!(table.window_title(None), "deployments — Prod East — Kuboid");
        assert_eq!(
            table.tooltip(None),
            "deployments\nCluster: Prod East — not connected\nkitt / prod-east · role: read"
        );

        let pod =
            ObjectRef { ty: TypeKey::new("", "v1", "pods"), namespace: Some("default".into()), name: "api-0".into() };
        let object = TabTitle::of_saved(&saved(Route::Object { r: pod, tab: ObjectTab::Yaml }));
        assert_eq!((&*object.what, object.kind), ("pods · default/api-0", TabKind::Object));
        let node = ObjectRef { ty: TypeKey::new("", "v1", "nodes"), namespace: None, name: "n1".into() };
        let object = TabTitle::of_saved(&saved(Route::Object { r: node, tab: ObjectTab::Overview }));
        assert_eq!(&*object.what, "nodes · n1");

        // The index decides which entry names the tab; no history at all is the overview.
        let back = SavedTab { index: 0, ..saved(Route::Table(TypeKey::new("", "v1", "pods"))) };
        assert_eq!((&*TabTitle::of_saved(&back).what, TabTitle::of_saved(&back).kind), ("Overview", TabKind::Overview));
        let bare = SavedTab { target: Some(target("dev", "")), ..SavedTab::default() };
        let title = TabTitle::of_saved(&bare);
        assert_eq!((&*title.what, title.cluster.as_deref()), ("Overview", Some("dev")), "the id stands in for a title");
    }

    #[test]
    fn a_connecting_picker_says_so() {
        let idle = TabTitle::picker(None);
        assert_eq!((&*idle.what, idle.state), ("Select a cluster", TabState::Idle));
        let busy = TabTitle::picker(Some("Prod East".into()));
        assert_eq!((&*busy.what, busy.state, busy.kind), ("Prod East", TabState::Connecting, TabKind::Picker));
        assert_eq!(busy.tooltip(None), "Prod East (connecting)");
    }

    /// The tooltip spells out what the marker only hints at: which cluster (alias and name),
    /// how it is connected, in words, whether it is marked caution, and the namespace filter.
    #[test]
    fn the_tooltip_names_the_cluster_its_state_and_its_namespaces() {
        use crate::persist::ClusterPrefs;
        let live = TabTitle {
            state: TabState::Live,
            detail: target_detail("kitt", "prod-east", [("role", "read")].into_iter(), Some("context prod-east")),
            namespaces: Some("2 namespaces".into()),
            ..TabTitle::of_saved(&saved(Route::Overview))
        };
        let plain = ClusterIdentity::resolve("kitt/prod-east", "Prod East", None);
        assert_eq!(
            live.tooltip(Some(&plain)),
            "Overview\nCluster: Prod East — live\nkitt / prod-east · role: read · context prod-east\n\
             Namespaces: 2 namespaces"
        );
        let prefs = ClusterPrefs { alias: Some("pe".into()), caution: true, ..ClusterPrefs::default() };
        let marked = ClusterIdentity::resolve("kitt/prod-east", "Prod East", Some(&prefs));
        let lost = TabTitle { state: TabState::Lost, ..live.clone() };
        assert!(lost.tooltip(Some(&marked)).contains("Cluster: pe (Prod East) — session lost — marked caution"));
        assert_eq!(live.window_title(Some(&marked)), "Overview — pe [caution] — Kuboid");
        let words: Vec<_> = [
            TabState::Idle,
            TabState::Connecting,
            TabState::Live,
            TabState::Reconnecting,
            TabState::Lost,
            TabState::Dormant,
        ]
        .map(TabState::word)
        .into_iter()
        .collect();
        assert_eq!(
            words,
            [None, Some("connecting"), Some("live"), Some("reconnecting"), Some("session lost"), Some("not connected")],
            "every state has a word of its own"
        );
        assert!(
            TabState::Dormant.disconnected() && TabState::Lost.disconnected() && TabState::Reconnecting.disconnected()
        );
        assert!(!TabState::Live.disconnected() && !TabState::Connecting.disconnected());
    }
}
