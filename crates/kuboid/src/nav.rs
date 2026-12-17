//! Routes, history and the navigation seam between panes and the workspace.
//!
//! # How panes navigate
//!
//! Every pane is constructed with a [`Navigator`]: a cheap, clonable handle to the workspace.
//! All of its methods take `&mut App`, are safe to call from any listener or entity update
//! (the request is deferred to the end of the current effect cycle, so the workspace is never
//! re-entered), and do nothing once the workspace is gone.
//!
//! ```ignore
//! // open an object from a table row (pushes a history entry)
//! self.nav.open_object(ObjectRef { ty: self.ty.key.clone(), namespace: row.namespace.clone(), name: row.name.clone() }, cx);
//! // jump to another type's table with the search pre-filled
//! self.nav.open_table(pods.key.clone(), Some("api-7c".into()), cx);
//! // switch the tab of the object being shown without adding a history entry
//! self.nav.replace(Route::Object { r: self.r.clone(), tab: ObjectTab::Yaml }, cx);
//! // back to wherever the user came from
//! self.nav.back(cx);
//! // the namespace picker
//! self.nav.pick_namespaces(cx);
//! ```
//!
//! The workspace owns the [`History`], constructs a pane for the new route and focuses it. For
//! `Route::Object` with the same object and a different tab it calls `DetailView::set_tab`
//! instead of rebuilding the pane.
//!
//! # What panes report back
//!
//! Each pane exposes `pub fn pane_status(&self, cx: &App) -> PaneStatus`, read by the workspace
//! while rendering the status bar (connection state, row count).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{AnyWindowHandle, App, ClickEvent, Entity, Modifiers, MouseButton, SharedString, Window};
use kuboid_core::object::KubeObject;
use kuboid_core::types::{ObjectRef, ResourceType, TypeKey, WatchStatus};

use crate::session_state::{ClusterSession, resolve_kind, types_of_kind};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Route {
    Overview,
    Table(TypeKey),
    Object { r: ObjectRef, tab: ObjectTab },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ObjectTab {
    #[default]
    Overview,
    Yaml,
    Events,
    /// A pod's container logs. Offered for pods only: see [`ObjectTab::applies_to`].
    Logs,
}

impl ObjectTab {
    pub const ALL: [ObjectTab; 4] = [ObjectTab::Overview, ObjectTab::Yaml, ObjectTab::Events, ObjectTab::Logs];

    pub fn label(self) -> &'static str {
        match self {
            ObjectTab::Overview => "Overview",
            ObjectTab::Yaml => "YAML",
            ObjectTab::Events => "Events",
            ObjectTab::Logs => "Logs",
        }
    }

    /// Whether objects of type `ty` have this tab: every type has all of them but Logs,
    /// which only pods have.
    pub fn applies_to(self, ty: &TypeKey) -> bool {
        self != ObjectTab::Logs || (ty.group.is_empty() && &*ty.plural == "pods")
    }
}

/// Extra construction parameters of the table pane that are not part of the route.
#[derive(Clone, Debug, Default)]
pub struct TableParams {
    /// Text to put in the search field (e.g. from the palette's `type name` form).
    pub search: Option<SharedString>,
    /// Match `search` against every column instead of name and namespace only (e.g. a status
    /// picked on the overview).
    pub search_cells: bool,
}

/// Identifies a tab for as long as the app runs, whichever window it is in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TabId(pub u64);

/// The window a tab is in right now. The tab's content asks this cell, never GPUI's own idea of
/// which window an entity belongs to: the shell updates it when the tab moves to another window.
#[derive(Clone)]
pub struct WindowHome(Rc<Cell<AnyWindowHandle>>);

impl WindowHome {
    pub fn new(window: AnyWindowHandle) -> Self {
        Self(Rc::new(Cell::new(window)))
    }

    pub fn get(&self) -> AnyWindowHandle {
        self.0.get()
    }

    pub fn set(&self, window: AnyWindowHandle) {
        self.0.set(window);
    }

    /// Runs `f` with the tab's current window. `None` when that window is closed or is being
    /// updated right now (call from `cx.defer` or a task, where it never is).
    pub fn update<R>(&self, cx: &mut App, f: impl FnOnce(&mut Window, &mut App) -> R) -> Option<R> {
        self.get().update(cx, |_, window, cx| f(window, cx)).ok()
    }
}

/// Where a navigation shows its target.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Disposition {
    /// In the tab it was asked in.
    Here,
    NewBackgroundTab,
    NewForegroundTab,
    NewWindow,
}

impl Disposition {
    /// What a click means by the modifiers held: cmd-click opens a background tab,
    /// cmd-shift-click a foreground one. Never for keyboard input, whose shortcuts carry
    /// modifiers of their own.
    pub fn ambient(window: &Window) -> Self {
        Self::of_input(window.last_input_was_keyboard(), window.modifiers())
    }

    pub fn of_input(keyboard: bool, modifiers: Modifiers) -> Self {
        match (keyboard || !modifiers.platform, modifiers.shift) {
            (true, _) => Disposition::Here,
            (false, true) => Disposition::NewForegroundTab,
            (false, false) => Disposition::NewBackgroundTab,
        }
    }

    /// What a click on a link with `button` means, the one place that decides it: the left
    /// button by its modifiers (see [`Disposition::of_input`]); the middle button always opens
    /// a tab, in the background, or in the foreground with shift. `None`: not a click that
    /// follows links (the right button opens a menu).
    pub fn of_click(button: MouseButton, modifiers: Modifiers) -> Option<Self> {
        match button {
            MouseButton::Left => Some(Self::of_input(false, modifiers)),
            MouseButton::Middle if modifiers.shift => Some(Disposition::NewForegroundTab),
            MouseButton::Middle => Some(Disposition::NewBackgroundTab),
            _ => None,
        }
    }

    /// Where a middle click sends its link: `None` for any other click. GPUI reports a middle
    /// click only to `on_aux_click` listeners (never to `on_click`), together with right clicks.
    pub fn of_middle_click(event: &ClickEvent) -> Option<Self> {
        if !event.is_middle_click() {
            return None;
        }
        Self::of_click(MouseButton::Middle, event.modifiers())
    }
}

/// Most history entries a tab keeps (and saves).
pub const MAX_HISTORY: usize = 50;

/// Linear back/forward history, like a browser's.
#[derive(Debug)]
pub struct History {
    entries: Vec<Route>,
    index: usize,
}

impl History {
    pub fn new(initial: Route) -> Self {
        Self { entries: vec![initial], index: 0 }
    }

    /// A history restored from saved parts: `None` when there is no entry; the index is clamped
    /// and only the newest [`MAX_HISTORY`] entries up to it (and what follows them) are kept.
    pub fn from_parts(mut entries: Vec<Route>, index: usize) -> Option<Self> {
        if entries.is_empty() {
            return None;
        }
        let mut index = index.min(entries.len() - 1);
        if entries.len() > MAX_HISTORY {
            let start = (index + 1).saturating_sub(MAX_HISTORY).min(entries.len() - MAX_HISTORY);
            entries.drain(..start);
            entries.truncate(MAX_HISTORY);
            index -= start;
        }
        Some(Self { entries, index })
    }

    pub fn entries(&self) -> &[Route] {
        &self.entries
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn current(&self) -> &Route {
        &self.entries[self.index]
    }

    /// Navigates to `route`, dropping any forward entries. A no-op when already there.
    pub fn push(&mut self, route: Route) -> bool {
        if *self.current() == route {
            return false;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(route);
        if self.entries.len() > MAX_HISTORY {
            self.entries.remove(0);
        }
        self.index = self.entries.len() - 1;
        true
    }

    /// Replaces the current entry in place.
    pub fn replace(&mut self, route: Route) {
        self.entries[self.index] = route;
    }

    pub fn can_go_back(&self) -> bool {
        self.index > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.index + 1 < self.entries.len()
    }

    pub fn back(&mut self) -> bool {
        let ok = self.can_go_back();
        if ok {
            self.index -= 1;
        }
        ok
    }

    pub fn forward(&mut self) -> bool {
        let ok = self.can_go_forward();
        if ok {
            self.index += 1;
        }
        ok
    }
}

/// A navigation request sent to the workspace. Panes use the [`Navigator`] methods instead.
#[derive(Clone, Debug)]
pub enum NavRequest {
    Push(Route),
    Replace(Route),
    OpenTable {
        ty: TypeKey,
        search: Option<SharedString>,
        search_cells: bool,
    },
    Back,
    Forward,
    PickNamespaces,
    /// Show `route` where `disposition` says, whatever modifiers are held.
    OpenIn {
        route: Route,
        params: TableParams,
        disposition: Disposition,
    },
    /// Open the object `event` is about, which only the event itself can tell: the workspace
    /// fetches it first. Without a disposition, the one in force when the request is handled
    /// (a click's modifiers) is used, not the one when the fetch returns.
    OpenInvolved {
        event: ObjectRef,
        disposition: Option<Disposition>,
    },
}

impl NavRequest {
    /// This request sent where `disposition` says instead of where a click's modifiers would
    /// put it. `Err` for requests that never open a tab (back, forward, a tab switch of the
    /// object pane) or that already say where they go.
    fn redirected(self, disposition: Disposition) -> Result<Self, Self> {
        match self {
            NavRequest::Push(route) => Ok(NavRequest::OpenIn { route, params: TableParams::default(), disposition }),
            NavRequest::OpenTable { ty, search, search_cells } => {
                let params = TableParams { search, search_cells };
                Ok(NavRequest::OpenIn { route: Route::Table(ty), params, disposition })
            }
            NavRequest::OpenInvolved { event, disposition: None } => {
                Ok(NavRequest::OpenInvolved { event, disposition: Some(disposition) })
            }
            other => Err(other),
        }
    }
}

/// Handle through which panes ask the workspace to navigate. See the module docs.
#[derive(Clone)]
pub struct Navigator(Rc<NavInner>);

type SendNav = Box<dyn Fn(NavRequest, &mut App)>;

struct NavInner {
    tab: TabId,
    home: WindowHome,
    send: SendNav,
    /// Where the next navigation to somewhere new goes, while a key (`cmd-enter`) says so.
    redirect: Cell<Option<Disposition>>,
    /// The tab closed or left its cluster (see [`Navigator::retire`]).
    retired: Cell<bool>,
}

impl Navigator {
    pub(crate) fn new(tab: TabId, home: WindowHome, send: impl Fn(NavRequest, &mut App) + 'static) -> Self {
        let (redirect, retired) = (Cell::new(None), Cell::new(false));
        Self(Rc::new(NavInner { tab, home, send: Box::new(send), redirect, retired }))
    }

    /// With `Some`, the next navigation to somewhere new goes where it says, whoever asks for
    /// it and however indirectly (a pane, the sidebar, the palette's choice run by the
    /// workspace): the request is redirected the moment it is made, which uses the redirect
    /// up. `None` withdraws one that nothing used.
    pub(crate) fn redirect_next(&self, disposition: Option<Disposition>) {
        self.0.redirect.set(disposition);
    }

    /// Sends whatever `open` navigates to where `disposition` says: a middle click on a link
    /// runs what a plain click runs, in a new tab. `open` must make its request before it
    /// returns or within the effects it sets off (as every click handler does); a click that
    /// opens nothing leaves no redirect behind.
    pub fn redirected(&self, disposition: Disposition, cx: &mut App, open: impl FnOnce(&mut App)) {
        self.redirect_next(Some(disposition));
        open(cx);
        let nav = self.clone();
        cx.defer(move |cx| cx.defer(move |_| nav.redirect_next(None)));
    }

    /// The request as it is sent: redirected when a redirect is waiting for it.
    fn resolve(&self, request: NavRequest) -> NavRequest {
        let Some(disposition) = self.0.redirect.get() else { return request };
        match request.redirected(disposition) {
            Ok(request) => {
                self.0.redirect.set(None);
                request
            }
            Err(request) => request,
        }
    }

    /// The tab closed, or let go of its cluster: its panes are released a little later, and
    /// the view state they save on their way out must not outlive the tab (or be applied to
    /// the next cluster it shows).
    pub(crate) fn retire(&self) {
        self.0.retired.set(true);
    }

    pub fn retired(&self) -> bool {
        self.0.retired.get()
    }

    /// The tab this navigator belongs to: the owner of per-tab view state.
    pub fn tab_id(&self) -> TabId {
        self.0.tab
    }

    /// The window the tab is in right now. Panes use this instead of capturing a window handle,
    /// which goes stale when the tab is moved to another window.
    pub fn home(&self) -> &WindowHome {
        &self.0.home
    }

    pub fn request(&self, request: NavRequest, cx: &mut App) {
        (self.0.send)(self.resolve(request), cx);
    }

    /// Opens the object the event `event` is about, asking the event itself what that is: for
    /// an event whose kind several API groups serve. With `None` it goes where a navigation
    /// made now would go (`cmd-click`, `cmd-enter`), however long the event takes to arrive.
    pub fn open_involved(&self, event: ObjectRef, disposition: Option<Disposition>, cx: &mut App) {
        self.request(NavRequest::OpenInvolved { event, disposition }, cx);
    }

    /// Opens `route` in a new tab or window (context menus, `cmd-enter`).
    pub fn open_in(&self, route: Route, params: TableParams, disposition: Disposition, cx: &mut App) {
        self.request(NavRequest::OpenIn { route, params, disposition }, cx);
    }

    /// Goes to `route`, adding a history entry.
    pub fn navigate(&self, route: Route, cx: &mut App) {
        self.request(NavRequest::Push(route), cx);
    }

    /// Goes to `route`, replacing the current history entry.
    pub fn replace(&self, route: Route, cx: &mut App) {
        self.request(NavRequest::Replace(route), cx);
    }

    pub fn open_table(&self, ty: TypeKey, search: Option<SharedString>, cx: &mut App) {
        self.request(NavRequest::OpenTable { ty, search, search_cells: false }, cx);
    }

    /// Opens a table filtered to the rows with `text` in any column (a status, a node name).
    pub fn open_table_matching(&self, ty: TypeKey, text: SharedString, cx: &mut App) {
        self.request(NavRequest::OpenTable { ty, search: Some(text), search_cells: true }, cx);
    }

    /// Opens an object on its Overview tab.
    pub fn open_object(&self, r: ObjectRef, cx: &mut App) {
        self.navigate(Route::Object { r, tab: ObjectTab::Overview }, cx);
    }

    pub fn back(&self, cx: &mut App) {
        self.request(NavRequest::Back, cx);
    }

    pub fn forward(&self, cx: &mut App) {
        self.request(NavRequest::Forward, cx);
    }

    pub fn pick_namespaces(&self, cx: &mut App) {
        self.request(NavRequest::PickNamespaces, cx);
    }
}

/// Aggregate connection state shown by the status bar. Ordered: a later variant wins a merge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConnState {
    /// Nothing is being watched.
    #[default]
    Idle,
    Live,
    Loading,
    Reconnecting,
    Failed,
}

impl ConnState {
    pub fn of(status: &WatchStatus) -> Self {
        match status {
            WatchStatus::Listing => ConnState::Loading,
            WatchStatus::Live => ConnState::Live,
            WatchStatus::Retrying { .. } => ConnState::Reconnecting,
            WatchStatus::Failed(_) => ConnState::Failed,
        }
    }

    /// The worse of the two.
    pub fn merge(self, other: ConnState) -> ConnState {
        self.max(other)
    }

    pub fn label(self) -> &'static str {
        match self {
            ConnState::Idle => "Idle",
            ConnState::Live => "Live",
            ConnState::Loading => "Loading",
            ConnState::Reconnecting => "Reconnecting",
            ConnState::Failed => "Failed",
        }
    }
}

/// What a pane tells the status bar.
#[derive(Clone, Debug, Default)]
pub struct PaneStatus {
    /// Aggregate over the stores the pane shows: fold their statuses with
    /// [`ConnState::of`] and [`ConnState::merge`].
    pub state: ConnState,
    /// Error or retry text for the status bar tooltip.
    pub detail: Option<SharedString>,
    /// `(visible, total)` rows, when the pane shows a list.
    pub rows: Option<(usize, usize)>,
}

impl PaneStatus {
    /// Status of a pane showing exactly one store.
    pub fn of_status(status: &WatchStatus) -> Self {
        let detail = match status {
            WatchStatus::Retrying { error, .. } | WatchStatus::Failed(error) => Some(error.message.clone().into()),
            _ => None,
        };
        Self { state: ConnState::of(status), detail, rows: None }
    }

    pub fn with_rows(mut self, visible: usize, total: usize) -> Self {
        self.rows = Some((visible, total));
        self
    }
}

/// What an event's `Object` cell (`kind/name`, as the events table prints it) refers to.
#[derive(Clone, Debug, PartialEq)]
pub enum Involved {
    /// Exactly one API group serves that kind.
    Object(ObjectRef),
    /// Several API groups serve a kind of that name (two CRDs both called `Cluster`): the
    /// cell cannot tell which, only the event's `involvedObject.apiVersion` can.
    Ambiguous,
    /// Not a `kind/name` pair, or no discovered type has that kind.
    Unknown,
}

/// Resolves an event's `Object` cell against the discovered types. `namespace` is the event's.
pub fn involved_object(types: &[ResourceType], cell: &str, namespace: Option<&Arc<str>>) -> Involved {
    let Some((kind, name)) = cell.split_once('/').filter(|(_, name)| !name.is_empty()) else {
        return Involved::Unknown;
    };
    match types_of_kind(types, kind)[..] {
        [] => Involved::Unknown,
        [ty] => match (ty.namespaced, namespace) {
            (true, None) => Involved::Unknown,
            (true, Some(namespace)) => Involved::Object(ObjectRef {
                ty: ty.key.clone(),
                namespace: Some(namespace.clone()),
                name: name.into(),
            }),
            (false, _) => Involved::Object(ObjectRef { ty: ty.key.clone(), namespace: None, name: name.into() }),
        },
        _ => Involved::Ambiguous,
    }
}

/// The object a full Event is about, by its `involvedObject` (core/v1) or `regarding`
/// (events.k8s.io/v1) reference: group and kind, so same-named kinds are told apart.
pub fn involved_in_event(types: &[ResourceType], event: &KubeObject) -> Option<ObjectRef> {
    let value = event.value();
    let reference = value.get("involvedObject").or_else(|| value.get("regarding"))?;
    let field = |key: &str| reference.get(key).and_then(|v| v.as_str()).filter(|text| !text.is_empty());
    let ty = resolve_kind(types, field("apiVersion").unwrap_or("v1"), field("kind")?)?;
    let namespace = field("namespace").or_else(|| event.namespace());
    Some(ObjectRef {
        ty: ty.key.clone(),
        namespace: if ty.namespaced { Some(namespace?.into()) } else { None },
        name: field("name")?.into(),
    })
}

/// Opens the object `event` is about after asking the event itself what that is; the event is
/// opened instead when it cannot be fetched or names something discovery does not offer. Where
/// it opens was decided when it was asked for (`disposition`), not when the answer arrives.
/// Called by the workspace for [`NavRequest::OpenInvolved`]; panes use
/// [`Navigator::open_involved`].
pub fn open_involved_object(
    session: &Entity<ClusterSession>,
    nav: &Navigator,
    event: ObjectRef,
    disposition: Disposition,
    cx: &mut App,
) {
    let (session, nav) = (session.downgrade(), nav.clone());
    cx.spawn(async move |cx| {
        let Ok(engine) = session.read_with(cx, |session, _| session.session().clone()) else { return };
        let fetched = engine.get_object(&event).await;
        let target = fetched
            .ok()
            .and_then(|object| session.read_with(cx, |session, _| involved_in_event(session.types(), &object)).ok())
            .flatten()
            .unwrap_or(event);
        let route = Route::Object { r: target, tab: ObjectTab::Overview };
        cx.update(|cx| nav.open_in(route, TableParams::default(), disposition, cx));
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kuboid_core::types::{ApiError, ApiErrorKind};

    use super::*;

    /// Two CRDs with the same kind: the first discovered one used to be opened, whichever the
    /// event was about.
    #[test]
    fn an_event_about_a_kind_served_twice_is_resolved_by_its_api_version() {
        use crate::session_state::tests::{sample_types, ty};
        let all = &["list", "watch", "get"][..];
        let mut types = sample_types();
        types.push(ty("cluster.x-k8s.io", "clusters", "Cluster", &[], all));
        types.push(ty("postgresql.cnpg.io", "clusters", "Cluster", &[], all));
        let ns: Arc<str> = "prod".into();
        let key = |involved: &Involved| match involved {
            Involved::Object(r) => format!("{} {:?} {}", r.ty, r.namespace.as_deref(), r.name),
            other => format!("{other:?}"),
        };

        assert_eq!(key(&involved_object(&types, "pod/api-0", Some(&ns))), "v1/pods Some(\"prod\") api-0");
        assert_eq!(involved_object(&types, "cluster/db", Some(&ns)), Involved::Ambiguous);
        assert_eq!(involved_object(&types, "widget/x", Some(&ns)), Involved::Unknown);
        assert_eq!(involved_object(&types, "pod/", Some(&ns)), Involved::Unknown);
        assert_eq!(involved_object(&types, "no-slash", Some(&ns)), Involved::Unknown);
        assert_eq!(involved_object(&types, "pod/api-0", None), Involved::Unknown, "a pod needs a namespace");

        let event = |reference: serde_json::Value| {
            KubeObject::new(serde_json::json!({
                "apiVersion": "v1", "kind": "Event",
                "metadata": {"name": "db.17a", "namespace": "prod"},
                "involvedObject": reference
            }))
        };
        let about = |reference| {
            involved_in_event(&types, &event(reference))
                .map(|r| format!("{} {:?} {}", r.ty, r.namespace.as_deref(), r.name))
        };
        assert_eq!(
            about(serde_json::json!({"apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster", "name": "db", "namespace": "data"}))
                .as_deref(),
            Some("postgresql.cnpg.io/v1/clusters Some(\"data\") db")
        );
        assert_eq!(
            about(serde_json::json!({"apiVersion": "cluster.x-k8s.io/v1beta1", "kind": "Cluster", "name": "db"}))
                .as_deref(),
            Some("cluster.x-k8s.io/v1/clusters Some(\"prod\") db"),
            "the event's namespace is used when the reference has none"
        );
        assert_eq!(
            about(serde_json::json!({"kind": "Pod", "name": "api-0"})).as_deref(),
            Some("v1/pods Some(\"prod\") api-0")
        );
        assert_eq!(about(serde_json::json!({"apiVersion": "example.com/v1", "kind": "Cluster", "name": "db"})), None);
        assert_eq!(about(serde_json::json!({"apiVersion": "v1", "kind": "Pod"})), None);
    }

    fn table(plural: &str) -> Route {
        Route::Table(TypeKey::new("", "v1", plural))
    }

    fn object(name: &str, tab: ObjectTab) -> Route {
        let r = ObjectRef { ty: TypeKey::new("", "v1", "pods"), namespace: Some("default".into()), name: name.into() };
        Route::Object { r, tab }
    }

    #[test]
    fn history_is_linear_like_a_browser() {
        let mut history = History::new(Route::Overview);
        assert!(!history.can_go_back() && !history.can_go_forward());
        assert!(!history.back() && !history.forward());

        assert!(history.push(table("pods")));
        assert!(!history.push(table("pods")), "pushing the current route is a no-op");
        assert!(history.push(object("a", ObjectTab::Overview)));
        assert!(history.can_go_back() && !history.can_go_forward());

        assert!(history.back());
        assert_eq!(*history.current(), table("pods"));
        assert!(history.can_go_forward());
        assert!(history.forward());
        assert_eq!(*history.current(), object("a", ObjectTab::Overview));

        // Navigating from the middle drops the forward entries.
        assert!(history.back() && history.back());
        assert_eq!(*history.current(), Route::Overview);
        assert!(history.push(table("nodes")));
        assert!(!history.can_go_forward());
        assert!(history.back());
        assert_eq!(*history.current(), Route::Overview);
        assert!(!history.back());
    }

    #[test]
    fn a_history_is_restored_from_saved_parts() {
        assert!(History::from_parts(Vec::new(), 0).is_none(), "nothing saved, nothing restored");
        let entries = vec![Route::Overview, table("pods"), object("a", ObjectTab::Yaml)];
        let history = History::from_parts(entries.clone(), 1).expect("entries");
        assert_eq!((history.entries(), history.index()), (&entries[..], 1));
        assert_eq!(*history.current(), table("pods"));
        assert!(history.can_go_back() && history.can_go_forward());
        let clamped = History::from_parts(entries.clone(), 99).expect("entries");
        assert_eq!((clamped.index(), clamped.current()), (2, &entries[2]), "a bad index is clamped");

        // More than the cap: the current entry survives with the newest entries before it.
        let long: Vec<Route> = (0..MAX_HISTORY + 20).map(|n| table(&format!("t{n}"))).collect();
        let capped = History::from_parts(long.clone(), MAX_HISTORY + 9).expect("entries");
        assert_eq!(capped.entries().len(), MAX_HISTORY);
        assert_eq!(*capped.current(), long[MAX_HISTORY + 9]);
        let early = History::from_parts(long.clone(), 3).expect("entries");
        assert_eq!((early.entries().len(), early.current()), (MAX_HISTORY, &long[3]));

        // Pushing past the cap drops the oldest entry.
        let mut history = History::new(Route::Overview);
        for n in 0..MAX_HISTORY + 5 {
            history.push(table(&format!("t{n}")));
        }
        assert_eq!((history.entries().len(), history.index()), (MAX_HISTORY, MAX_HISTORY - 1));
        assert_eq!(*history.current(), table(&format!("t{}", MAX_HISTORY + 4)));
    }

    /// Only a click with cmd held opens a tab: a shortcut that carries cmd (cmd-shift-o, the
    /// palette's enter after cmd-k) must navigate in place.
    #[test]
    fn only_a_cmd_click_opens_a_new_tab() {
        let held = |platform: bool, shift: bool| Modifiers { platform, shift, ..Modifiers::default() };
        assert_eq!(Disposition::of_input(false, held(false, false)), Disposition::Here);
        assert_eq!(Disposition::of_input(false, held(false, true)), Disposition::Here, "shift-click selects");
        assert_eq!(Disposition::of_input(false, held(true, false)), Disposition::NewBackgroundTab);
        assert_eq!(Disposition::of_input(false, held(true, true)), Disposition::NewForegroundTab);
        for (platform, shift) in [(false, false), (true, false), (true, true), (false, true)] {
            assert_eq!(Disposition::of_input(true, held(platform, shift)), Disposition::Here, "keyboard input");
        }
    }

    /// The middle button opens a tab whatever is held; only shift changes which. Neither the
    /// right button nor anything else follows a link.
    #[test]
    fn a_middle_click_opens_a_background_tab_and_with_shift_a_foreground_one() {
        let held = |platform: bool, shift: bool| Modifiers { platform, shift, ..Modifiers::default() };
        let middle = |platform, shift| Disposition::of_click(MouseButton::Middle, held(platform, shift));
        assert_eq!(middle(false, false), Some(Disposition::NewBackgroundTab));
        assert_eq!(middle(true, false), Some(Disposition::NewBackgroundTab), "cmd changes nothing");
        assert_eq!(middle(false, true), Some(Disposition::NewForegroundTab));
        assert_eq!(middle(true, true), Some(Disposition::NewForegroundTab));
        let alt = Modifiers { alt: true, control: true, ..Modifiers::default() };
        assert_eq!(Disposition::of_click(MouseButton::Middle, alt), Some(Disposition::NewBackgroundTab));
        // The left button is what it always was.
        for (platform, shift) in [(false, false), (true, false), (true, true), (false, true)] {
            let left = Disposition::of_click(MouseButton::Left, held(platform, shift));
            assert_eq!(left, Some(Disposition::of_input(false, held(platform, shift))));
        }
        assert_eq!(Disposition::of_click(MouseButton::Left, held(false, false)), Some(Disposition::Here));
        assert_eq!(Disposition::of_click(MouseButton::Right, held(true, false)), None, "a right click opens a menu");
        let side = MouseButton::Navigate(gpui::NavigationDirection::Back);
        assert_eq!(Disposition::of_click(side, held(false, false)), None);
    }

    /// `on_aux_click` hears right clicks too, and a press of one button released with another:
    /// only a clean middle click follows the link. A keyboard "click" never does.
    #[test]
    fn only_a_clean_middle_click_is_taken_for_one() {
        use gpui::{KeyboardButton, KeyboardClickEvent, MouseClickEvent, MouseDownEvent, MouseUpEvent};
        let click = |down: MouseButton, up: MouseButton, shift: bool| {
            let modifiers = Modifiers { shift, ..Modifiers::default() };
            ClickEvent::Mouse(MouseClickEvent {
                down: MouseDownEvent { button: down, ..MouseDownEvent::default() },
                up: MouseUpEvent { button: up, modifiers, ..MouseUpEvent::default() },
            })
        };
        let (left, middle, right) = (MouseButton::Left, MouseButton::Middle, MouseButton::Right);
        assert_eq!(Disposition::of_middle_click(&click(middle, middle, false)), Some(Disposition::NewBackgroundTab));
        assert_eq!(Disposition::of_middle_click(&click(middle, middle, true)), Some(Disposition::NewForegroundTab));
        assert_eq!(Disposition::of_middle_click(&click(right, right, false)), None);
        assert_eq!(Disposition::of_middle_click(&click(left, left, false)), None);
        assert_eq!(Disposition::of_middle_click(&click(middle, left, false)), None);
        assert_eq!(Disposition::of_middle_click(&click(left, middle, false)), None);
        let key =
            ClickEvent::Keyboard(KeyboardClickEvent { button: KeyboardButton::Enter, bounds: Default::default() });
        assert_eq!(Disposition::of_middle_click(&key), None);
    }

    fn navigator() -> Navigator {
        let window: AnyWindowHandle = gpui::WindowHandle::<gpui::Empty>::new(gpui::WindowId::from(1)).into();
        Navigator::new(TabId(1), WindowHome::new(window), |_, _| {})
    }

    /// `cmd-enter` in the palette: the choice is run by the workspace after the key has been
    /// dealt with, so the redirect has to be taken when the request is made, by whoever makes
    /// it, and only by a request that goes somewhere new.
    #[test]
    fn a_redirect_is_used_up_by_the_first_navigation_to_somewhere_new() {
        let nav = navigator();
        let pods = TypeKey::new("", "v1", "pods");
        let background = Disposition::NewBackgroundTab;

        // Without one, requests pass as they are.
        assert!(matches!(nav.resolve(NavRequest::Push(table("pods"))), NavRequest::Push(_)));

        nav.redirect_next(Some(background));
        // Going back, or switching the object pane's tab, opens nothing and leaves it waiting.
        assert!(matches!(nav.resolve(NavRequest::Back), NavRequest::Back));
        assert!(matches!(nav.resolve(NavRequest::Replace(table("pods"))), NavRequest::Replace(_)));
        assert!(matches!(nav.resolve(NavRequest::PickNamespaces), NavRequest::PickNamespaces));
        // The palette's `pods api`: a table with its search, in a background tab.
        let open = NavRequest::OpenTable { ty: pods.clone(), search: Some("api".into()), search_cells: false };
        match nav.resolve(open) {
            NavRequest::OpenIn { route, params, disposition } => {
                assert_eq!((route, disposition), (table("pods"), background));
                assert_eq!((params.search.as_deref(), params.search_cells), (Some("api"), false));
            }
            other => panic!("not redirected: {other:?}"),
        }
        // It was used up: the next navigation stays in its tab.
        assert!(matches!(nav.resolve(NavRequest::Push(table("nodes"))), NavRequest::Push(_)));

        // A clone (a pane's handle) shares it; a request that says where it goes keeps its say.
        let pane = nav.clone();
        nav.redirect_next(Some(Disposition::NewForegroundTab));
        let explicit =
            NavRequest::OpenIn { route: table("pods"), params: TableParams::default(), disposition: Disposition::Here };
        assert!(matches!(pane.resolve(explicit), NavRequest::OpenIn { disposition: Disposition::Here, .. }));
        match pane.resolve(NavRequest::Push(object("a", ObjectTab::Overview))) {
            NavRequest::OpenIn { disposition, .. } => assert_eq!(disposition, Disposition::NewForegroundTab),
            other => panic!("not redirected: {other:?}"),
        }

        // An event that has to be fetched first: where it opens is settled now, not then.
        let event =
            ObjectRef { ty: TypeKey::new("", "v1", "events"), namespace: Some("prod".into()), name: "e".into() };
        nav.redirect_next(Some(background));
        let asked = NavRequest::OpenInvolved { event: event.clone(), disposition: None };
        assert!(matches!(nav.resolve(asked), NavRequest::OpenInvolved { disposition: Some(d), .. } if d == background));
        nav.redirect_next(Some(background));
        let here = NavRequest::OpenInvolved { event, disposition: Some(Disposition::Here) };
        assert!(matches!(nav.resolve(here), NavRequest::OpenInvolved { disposition: Some(Disposition::Here), .. }));

        // Withdrawn when nothing used it.
        nav.redirect_next(None);
        assert!(matches!(nav.resolve(NavRequest::Push(table("pods"))), NavRequest::Push(_)));
    }

    /// A middle click on a link: the one navigation the link makes goes to a new tab, exactly
    /// once, and a second request made by the same click (there is none today) would stay.
    #[test]
    fn a_middle_click_redirects_exactly_the_navigation_its_link_makes() {
        let nav = navigator();
        let pod = object("api-0", ObjectTab::Overview);
        let middle = Disposition::of_click(MouseButton::Middle, Modifiers::default()).expect("a link click");
        nav.redirect_next(Some(middle));
        match nav.resolve(NavRequest::Push(pod.clone())) {
            NavRequest::OpenIn { route, disposition, .. } => {
                assert_eq!((route, disposition), (pod.clone(), Disposition::NewBackgroundTab));
            }
            other => panic!("not redirected: {other:?}"),
        }
        assert!(matches!(nav.resolve(NavRequest::Push(pod)), NavRequest::Push(_)), "it does not fire twice");
        // An overview card's state: the table with its search, cells included.
        nav.redirect_next(Disposition::of_click(
            MouseButton::Middle,
            Modifiers { shift: true, ..Modifiers::default() },
        ));
        let pods = TypeKey::new("", "v1", "pods");
        match nav.resolve(NavRequest::OpenTable { ty: pods, search: Some("Failed".into()), search_cells: true }) {
            NavRequest::OpenIn { params, disposition, .. } => {
                assert_eq!(disposition, Disposition::NewForegroundTab);
                assert_eq!((params.search.as_deref(), params.search_cells), (Some("Failed"), true));
            }
            other => panic!("not redirected: {other:?}"),
        }
    }

    #[test]
    fn a_retired_navigator_says_so_to_every_pane_holding_it() {
        let nav = navigator();
        let pane = nav.clone();
        assert!(!pane.retired());
        nav.retire();
        assert!(pane.retired(), "the pane released after its tab closed must not save its view");
    }

    #[test]
    fn replace_keeps_the_position() {
        let mut history = History::new(Route::Overview);
        history.push(object("a", ObjectTab::Overview));
        history.push(table("nodes"));
        history.back();
        history.replace(object("a", ObjectTab::Yaml));
        assert_eq!(*history.current(), object("a", ObjectTab::Yaml));
        assert!(history.can_go_back() && history.can_go_forward());
        history.forward();
        assert_eq!(*history.current(), table("nodes"));
        history.back();
        assert_eq!(*history.current(), object("a", ObjectTab::Yaml), "the tab is remembered");
    }

    #[test]
    fn connection_state_merges_to_the_worst() {
        let error = ApiError { kind: ApiErrorKind::Network, status: None, message: "connection reset".into() };
        let retrying = WatchStatus::Retrying { error: error.clone(), attempt: 2, retry_in: Duration::from_secs(4) };
        assert_eq!(ConnState::of(&WatchStatus::Listing), ConnState::Loading);
        assert_eq!(ConnState::of(&WatchStatus::Live), ConnState::Live);
        assert_eq!(ConnState::of(&retrying), ConnState::Reconnecting);
        assert_eq!(ConnState::of(&WatchStatus::Failed(error.clone())), ConnState::Failed);

        assert_eq!(ConnState::Idle.merge(ConnState::Live), ConnState::Live);
        assert_eq!(ConnState::Live.merge(ConnState::Loading), ConnState::Loading);
        assert_eq!(ConnState::Failed.merge(ConnState::Reconnecting), ConnState::Failed);

        let status = PaneStatus::of_status(&retrying).with_rows(3, 10);
        assert_eq!(status.state, ConnState::Reconnecting);
        assert_eq!(status.detail.as_deref(), Some("connection reset"));
        assert_eq!(status.rows, Some((3, 10)));
        assert_eq!(PaneStatus::of_status(&WatchStatus::Live).detail, None);
    }
}
