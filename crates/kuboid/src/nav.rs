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

use std::rc::Rc;
use std::sync::Arc;

use gpui::{App, Entity, SharedString};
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
}

impl ObjectTab {
    pub const ALL: [ObjectTab; 3] = [ObjectTab::Overview, ObjectTab::Yaml, ObjectTab::Events];

    pub fn label(self) -> &'static str {
        match self {
            ObjectTab::Overview => "Overview",
            ObjectTab::Yaml => "YAML",
            ObjectTab::Events => "Events",
        }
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
        self.index += 1;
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
    OpenTable { ty: TypeKey, search: Option<SharedString>, search_cells: bool },
    Back,
    Forward,
    PickNamespaces,
}

/// Handle through which panes ask the workspace to navigate. See the module docs.
#[derive(Clone)]
pub struct Navigator(Rc<NavSink>);

type NavSink = dyn Fn(NavRequest, &mut App);

impl Navigator {
    pub(crate) fn new(send: impl Fn(NavRequest, &mut App) + 'static) -> Self {
        Self(Rc::new(send))
    }

    pub fn request(&self, request: NavRequest, cx: &mut App) {
        (self.0)(request, cx);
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
/// opened instead when it cannot be fetched or names something discovery does not offer.
pub fn open_involved_object(session: &Entity<ClusterSession>, nav: &Navigator, event: ObjectRef, cx: &mut App) {
    let (session, nav) = (session.downgrade(), nav.clone());
    cx.spawn(async move |cx| {
        let Ok(engine) = session.read_with(cx, |session, _| session.session().clone()) else { return };
        let fetched = engine.get_object(&event).await;
        let target = fetched
            .ok()
            .and_then(|object| session.read_with(cx, |session, _| involved_in_event(session.types(), &object)).ok())
            .flatten()
            .unwrap_or(event);
        cx.update(|cx| nav.open_object(target, cx));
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
