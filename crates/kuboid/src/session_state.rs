//! A live connection: [`ClusterSession`] (session, discovered types, stores, namespace
//! selection) and the connect flow shared by the welcome screen, reconnect and cluster switching.
//!
//! Panes receive an `Entity<ClusterSession>` and typically:
//!
//! ```ignore
//! let s = session.read(cx);
//! let pods = s.find_type("po");                       // kind, plural or short name
//! let ty = s.type_by_key(&route_key).cloned();        // None after the CRD was removed
//! cx.subscribe(&session, |this, _, event: &SessionEvent, cx| match event {
//!     // the one, global namespace selection changed (picker, palette, cmd-0, a restored
//!     // selection losing a namespace that no longer exists): re-filter locally
//!     SessionEvent::NamespacesChanged => this.recompute(cx),
//!     SessionEvent::TypesChanged => {}
//!     _ => {}
//! });
//! // engine calls go through the Session; every future is awaitable on GPUI's executor
//! let session = s.session().clone();
//! cx.spawn(async move |this, cx| { let obj = session.get_object(&r).await; .. });
//! ```

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::{Either, select};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, Global, SharedString, Subscription, Task};
use kuboid_core::provider::{ClusterEntry, ConnectRequest, ProviderError, ProviderRegistry};
use kuboid_core::session::Session;
use kuboid_core::types::{ApiError, ResourceType, Scope, TableQuery, TypeKey};
use tokio::runtime::Handle;

use crate::metrics::MetricsHub;
use crate::persist::{AppState, Persist, SavedTarget};
use crate::sessions::Sessions;
use crate::stores::{AuthLost, StoreHandle, StoreRegistry, StoreScope};

/// The process-wide tokio runtime (kube/hyper need it; GPUI keeps the main thread).
pub struct Tokio(pub Handle);
impl Global for Tokio {}

impl Tokio {
    pub fn handle(cx: &App) -> Handle {
        cx.global::<Tokio>().0.clone()
    }
}

/// Teardown that must finish before the process exits: sessions being closed (their provider
/// cleanup hooks remove disposable credentials) and connect flows still in flight, which end by
/// either handing over a session or closing what they opened. Cheap to clone; usable from any
/// thread.
#[derive(Clone, Default)]
pub struct Pending(Arc<PendingInner>);

#[derive(Default)]
struct PendingInner {
    closing: AtomicUsize,
    connecting: AtomicUsize,
    changed: tokio::sync::Notify,
}

/// Counts one unit of pending work until dropped.
pub struct PendingGuard {
    inner: Arc<PendingInner>,
    connecting: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let counter = if self.connecting { &self.inner.connecting } else { &self.inner.closing };
        counter.fetch_sub(1, Ordering::SeqCst);
        self.inner.changed.notify_waiters();
    }
}

impl Pending {
    fn guard(&self, connecting: bool) -> PendingGuard {
        let counter = if connecting { &self.0.connecting } else { &self.0.closing };
        counter.fetch_add(1, Ordering::SeqCst);
        PendingGuard { inner: self.0.clone(), connecting }
    }

    /// Marks a connect flow as in flight until the guard is dropped.
    pub fn connecting(&self) -> PendingGuard {
        self.guard(true)
    }

    /// Closes `session` on `rt` (stops its watches, runs the provider's cleanup hook), counted
    /// as pending until that has finished.
    pub fn close(&self, session: Session, rt: &Handle) -> tokio::task::JoinHandle<()> {
        let guard = self.guard(false);
        rt.spawn(async move {
            session.close().await;
            drop(guard);
        })
    }

    /// Resolves once no session is being closed and, with `connects`, no connect flow is in
    /// flight either.
    pub async fn settled(&self, connects: bool) {
        loop {
            let mut changed = pin!(self.0.changed.notified());
            // Registered before the counters are read, so a change in between is not missed.
            changed.as_mut().enable();
            let busy = self.0.closing.load(Ordering::SeqCst)
                + if connects { self.0.connecting.load(Ordering::SeqCst) } else { 0 };
            if busy == 0 {
                return;
            }
            changed.await;
        }
    }
}

/// The cluster providers enabled for this build, in tab order.
pub struct Providers(pub ProviderRegistry);
impl Global for Providers {}

/// Which cluster to connect to, and with which option choices.
#[derive(Clone, Debug)]
pub struct ConnectTarget {
    pub provider_id: Arc<str>,
    pub cluster_id: Arc<str>,
    pub title: Arc<str>,
    /// The provider's entry when already known; otherwise it is looked up by id.
    pub entry: Option<ClusterEntry>,
    pub choices: Vec<(Arc<str>, Arc<str>)>,
}

impl ConnectTarget {
    pub fn new(provider_id: &str, entry: ClusterEntry, choices: Vec<(Arc<str>, Arc<str>)>) -> Self {
        Self {
            provider_id: provider_id.into(),
            cluster_id: entry.id.clone(),
            title: entry.title.clone(),
            entry: Some(entry),
            choices,
        }
    }

    pub fn by_id(provider_id: &str, cluster_id: &str) -> Self {
        Self {
            provider_id: provider_id.into(),
            cluster_id: cluster_id.into(),
            title: cluster_id.into(),
            entry: None,
            choices: Vec::new(),
        }
    }

    pub fn from_saved(saved: &SavedTarget) -> Self {
        Self {
            provider_id: saved.provider.as_str().into(),
            cluster_id: saved.cluster.as_str().into(),
            title: if saved.title.is_empty() { saved.cluster.as_str().into() } else { saved.title.as_str().into() },
            entry: None,
            choices: saved.choices.iter().map(|(k, v)| (k.as_str().into(), v.as_str().into())).collect(),
        }
    }

    pub fn to_saved(&self) -> SavedTarget {
        SavedTarget {
            provider: self.provider_id.to_string(),
            cluster: self.cluster_id.to_string(),
            title: self.title.to_string(),
            choices: self.choices.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    /// Key of this cluster's preferences in the state file.
    pub fn prefs_key(&self) -> String {
        AppState::cluster_key(&self.provider_id, &self.cluster_id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectStage {
    Credentials,
    Connecting,
    Discovering,
}

impl ConnectStage {
    pub fn label(self) -> &'static str {
        match self {
            ConnectStage::Credentials => "Requesting credentials…",
            ConnectStage::Connecting => "Connecting…",
            ConnectStage::Discovering => "Discovering APIs…",
        }
    }
}

#[derive(Clone, Debug)]
pub enum ConnectError {
    Provider(ProviderError),
    Api(ApiError),
    /// The provider or cluster no longer exists.
    Missing(String),
    /// The app began quitting while the connection was being established.
    Cancelled,
}

impl ConnectError {
    /// The provider action that resolves this error (sign in), if any.
    pub fn auth_action(&self) -> Option<Arc<str>> {
        match self {
            ConnectError::Provider(ProviderError::AuthRequired { action, .. }) => action.clone(),
            _ => None,
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Provider(error) => error.fmt(f),
            ConnectError::Api(error) => error.fmt(f),
            ConnectError::Missing(what) => f.write_str(what),
            ConnectError::Cancelled => f.write_str("Cancelled: Kuboid is quitting."),
        }
    }
}

/// A fully established connection, ready to become a [`ClusterSession`].
pub struct Connected {
    pub session: Session,
    pub types: Vec<ResourceType>,
    pub target: ConnectTarget,
    /// Keeps quitting waiting until the session has been installed or closed.
    _pending: PendingGuard,
}

/// Closes the session if the connect flow is cancelled (dropped) after the session exists.
struct CloseOnDrop(Option<Session>, Handle, Pending);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            self.2.close(session, &self.1);
        }
    }
}

/// Runs provider connect → session connect → discovery, reporting each stage. Dropping the
/// future cancels: disposable credentials and a half-open session are cleaned up. Quitting
/// cancels it the same way (`ConnectError::Cancelled`), and quitting waits for that cleanup.
pub async fn connect(
    target: ConnectTarget,
    cx: &mut AsyncApp,
    on_stage: impl Fn(ConnectStage, &mut AsyncApp),
) -> Result<Connected, ConnectError> {
    let (provider, rt, pending, mut quit) = cx.update(|cx| {
        let sessions = cx.global::<Sessions>();
        (
            cx.global::<Providers>().0.get(&target.provider_id).cloned(),
            Tokio::handle(cx),
            sessions.pending().clone(),
            sessions.quit_signal(),
        )
    });
    // Declared before the flow, so it is released only after the flow's own cleanup started.
    let guard = pending.connecting();
    let Some(provider) = provider else {
        return Err(ConnectError::Missing(format!(
            "The {} provider is not available in this build.",
            target.provider_id
        )));
    };
    let quitting = async move {
        if quit.wait_for(|quitting| *quitting).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let flow = establish(target, provider, rt, pending, cx, on_stage);
    match select(pin!(flow), pin!(quitting)).await {
        Either::Left((result, _)) => {
            result.map(|(session, types, target)| Connected { session, types, target, _pending: guard })
        }
        Either::Right(_) => Err(ConnectError::Cancelled),
    }
}

async fn establish(
    mut target: ConnectTarget,
    provider: Arc<dyn kuboid_core::provider::ClusterProvider>,
    rt: Handle,
    pending: Pending,
    cx: &mut AsyncApp,
    on_stage: impl Fn(ConnectStage, &mut AsyncApp),
) -> Result<(Session, Vec<ResourceType>, ConnectTarget), ConnectError> {
    on_stage(ConnectStage::Credentials, cx);
    let entry = match target.entry.clone() {
        Some(entry) => entry,
        None => {
            let entries = provider.list().await.map_err(ConnectError::Provider)?;
            let Some(entry) = entries.into_iter().find(|e| e.id == target.cluster_id) else {
                return Err(ConnectError::Missing(format!(
                    "{} no longer lists the cluster {}.",
                    provider.name(),
                    target.title
                )));
            };
            target.title = entry.title.clone();
            target.entry = Some(entry.clone());
            entry
        }
    };
    let request = ConnectRequest { choices: target.choices.clone() };
    let connection = provider.connect(&entry, &request).await.map_err(ConnectError::Provider)?;
    on_stage(ConnectStage::Connecting, cx);
    let session = Session::connect(connection, rt.clone()).await.map_err(ConnectError::Api)?;
    let mut guard = CloseOnDrop(Some(session.clone()), rt, pending);
    on_stage(ConnectStage::Discovering, cx);
    let types = session.discover().await.map_err(ConnectError::Api)?;
    guard.0 = None;
    Ok((session, types, target))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum DiscoveryState {
    #[default]
    Idle,
    Refreshing,
    Failed(ApiError),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum ReconnectState {
    #[default]
    Idle,
    Running(ConnectStage),
    Failed(String),
}

/// Events other views subscribe to.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    /// Discovery finished (or failed): `types()` / `discovery()` changed.
    TypesChanged,
    /// The global namespace selection changed.
    NamespacesChanged,
    /// The credentials stopped working; `lost()` is set and a reconnect is offered.
    Lost,
    /// A reconnect made progress or failed (`reconnect_state()`).
    ReconnectProgress,
    /// A reconnect succeeded: the `Session` and every store were replaced. Panes are rebuilt
    /// by the workspace; handles to old stores are dead.
    Replaced,
}

/// The active connection and everything views share about it.
pub struct ClusterSession {
    session: Session,
    /// Bumped whenever `session` is replaced by a reconnect.
    session_epoch: u64,
    target: ConnectTarget,
    prefs_key: String,
    types: Arc<[ResourceType]>,
    index: HashMap<TypeKey, usize>,
    registry: Entity<StoreRegistry>,
    /// CPU and memory usage of this session (see [`crate::metrics`]); replaced with the session.
    metrics: Entity<MetricsHub>,
    /// Keeps the namespaces table live for the picker and the palette.
    namespaces: Option<StoreHandle>,
    /// The global namespace selection: one per cluster, shared by every pane, shown by the
    /// selector in the window's title bar.
    selected: Option<Arc<HashSet<Arc<str>>>>,
    /// Selected names that came from the state file, or that the cluster listed before a
    /// reconnect, and have not been checked against the (new) namespace list yet (see
    /// [`ClusterSession::verify_selection`] and [`to_reverify`]).
    unverified: HashSet<Arc<str>>,
    /// Runs that check when the namespace list has loaded.
    namespaces_loaded: Option<Subscription>,
    discovery: DiscoveryState,
    lost: Option<ApiError>,
    reconnect: ReconnectState,
    discovery_task: Option<Task<()>>,
    reconnect_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SessionEvent> for ClusterSession {}

impl ClusterSession {
    pub fn new(connected: Connected, cx: &mut Context<Self>) -> Self {
        let Connected { session, types, target, _pending } = connected;
        let prefs_key = target.prefs_key();
        // Restored per cluster; whether those namespaces still exist is only known once the
        // namespace list has loaded.
        let selected = Persist::get(cx).namespaces(&prefs_key);
        let unverified = selected.clone().unwrap_or_default();
        let selected = selected.map(Arc::new);
        let registry = cx.new(|cx| StoreRegistry::new(session.clone(), cx));
        let metrics = cx.new(|_| MetricsHub::new(&session));
        let subscription =
            cx.subscribe(&registry, |this, _, event: &AuthLost, cx| this.report_auth_lost(event.0.clone(), cx));
        let mut this = Self {
            session,
            session_epoch: 0,
            target,
            prefs_key,
            types: Arc::from(Vec::new()),
            index: HashMap::new(),
            registry,
            metrics,
            namespaces: None,
            selected,
            unverified,
            namespaces_loaded: None,
            discovery: DiscoveryState::Idle,
            lost: None,
            reconnect: ReconnectState::Idle,
            discovery_task: None,
            reconnect_task: None,
            _subscriptions: vec![subscription],
        };
        this.set_types(types);
        this.watch_namespaces(cx);
        this
    }

    fn set_types(&mut self, types: Vec<ResourceType>) {
        self.index = types.iter().enumerate().map(|(i, ty)| (ty.key.clone(), i)).collect();
        self.types = Arc::from(types);
    }

    fn watch_namespaces(&mut self, cx: &mut Context<Self>) {
        self.namespaces = self.namespaces_type().cloned().map(|ty| self.acquire(&ty, Scope::All, cx));
        self.namespaces_loaded =
            self.namespaces.as_ref().map(|handle| cx.observe(handle.store(), |this, _, cx| this.verify_selection(cx)));
        self.verify_selection(cx);
    }

    /// Once the namespace list has loaded, drops the restored namespaces that no longer exist
    /// from the selection (a selection of nothing but deleted namespaces would empty every
    /// table). Never before: while the list is loading, or when it cannot be listed at all (a
    /// user restricted to their own namespaces), the selection is kept as it is. Namespaces the
    /// user selected in this session are theirs to keep, listed or not.
    fn verify_selection(&mut self, cx: &mut Context<Self>) {
        if self.unverified.is_empty() {
            return;
        }
        let Some(handle) = &self.namespaces else { return };
        let model = handle.read(cx).model();
        if !model.has_loaded() {
            return;
        }
        let unverified = std::mem::take(&mut self.unverified);
        let Some(selected) = &self.selected else { return };
        let listed: HashSet<&str> = model.rows().iter().map(|row| &*row.name).collect();
        if let Some(kept) = without_missing(selected, &unverified, |name| listed.contains(name)) {
            self.apply_selection(Some(kept), cx);
        }
    }

    /// The selected names to check against the namespace list of the session that replaces
    /// this one (read from the old list, so before the stores are reset).
    fn reverify_after_reconnect(&self, cx: &App) -> HashSet<Arc<str>> {
        let Some(selected) = &self.selected else { return HashSet::new() };
        let model = self.namespaces.as_ref().map(|handle| handle.read(cx).model());
        let listed: Option<HashSet<&str>> =
            model.filter(|model| model.has_loaded()).map(|model| model.rows().iter().map(|row| &*row.name).collect());
        to_reverify(selected, &self.unverified, |name| listed.as_ref().is_some_and(|listed| listed.contains(name)))
    }

    // ----- connection -----

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn target(&self) -> &ConnectTarget {
        &self.target
    }

    /// Key of this cluster's preferences in the state file (favourites, namespaces).
    pub fn prefs_key(&self) -> &str {
        &self.prefs_key
    }

    pub fn registry(&self) -> &Entity<StoreRegistry> {
        &self.registry
    }

    /// The session's resource metrics: what panes subscribe to for CPU and memory usage.
    pub fn metrics(&self) -> &Entity<MetricsHub> {
        &self.metrics
    }

    /// Subscribes to a live table. Prefer [`crate::stores::TableSource`] for a pane's main table.
    pub fn acquire(&mut self, ty: &ResourceType, scope: impl Into<StoreScope>, cx: &mut Context<Self>) -> StoreHandle {
        self.acquire_query(ty, scope, TableQuery::default(), cx)
    }

    /// Like [`ClusterSession::acquire`], for a list narrowed on the server by `query`.
    pub fn acquire_query(
        &mut self,
        ty: &ResourceType,
        scope: impl Into<StoreScope>,
        query: TableQuery,
        cx: &mut Context<Self>,
    ) -> StoreHandle {
        self.registry.update(cx, |registry, cx| registry.acquire_query(ty, scope.into(), query, cx))
    }

    /// Closes the session (stops every watch, runs provider cleanup) on the tokio runtime.
    /// The returned task resolves when that is done.
    pub fn close(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self.namespaces = None;
        self.discovery_task = None;
        self.reconnect_task = None;
        close_session(self.session.clone(), cx)
    }

    // ----- resource types -----

    /// Every discovered type: core group first, then groups alphabetically, by kind within.
    pub fn types(&self) -> &Arc<[ResourceType]> {
        &self.types
    }

    pub fn type_by_key(&self, key: &TypeKey) -> Option<&ResourceType> {
        self.index.get(key).map(|&i| &self.types[i])
    }

    /// Resolves a kubectl-style name: plural, kind, short name, `plural.group` or
    /// `group/plural`, case-insensitive. Listable types and earlier groups win ties.
    pub fn find_type(&self, name: &str) -> Option<&ResourceType> {
        find_type(&self.types, name)
    }

    /// The core `namespaces` type, when the server offers it.
    pub fn namespaces_type(&self) -> Option<&ResourceType> {
        self.types.iter().find(|ty| ty.key.group.is_empty() && &*ty.key.plural == "namespaces")
    }

    pub fn discovery(&self) -> &DiscoveryState {
        &self.discovery
    }

    /// Re-runs API discovery. Open panes are not disturbed; `TypesChanged` follows.
    pub fn refresh_discovery(&mut self, cx: &mut Context<Self>) {
        if self.discovery == DiscoveryState::Refreshing {
            return;
        }
        self.discovery = DiscoveryState::Refreshing;
        cx.emit(SessionEvent::TypesChanged);
        cx.notify();
        let session = self.session.clone();
        let epoch = self.session_epoch;
        self.discovery_task = Some(cx.spawn(async move |this, cx| {
            let result = session.discover().await;
            this.update(cx, |this, cx| {
                // A reconnect replaced the session meanwhile (and discovered afresh): this
                // result describes a session that is gone.
                if this.session_epoch != epoch {
                    return;
                }
                match result {
                    Ok(types) => {
                        this.set_types(types);
                        this.discovery = DiscoveryState::Idle;
                        // The metrics API may have appeared, or a role may have changed: what
                        // was refused or not served is asked for again.
                        this.metrics.update(cx, |metrics, _| metrics.refresh());
                        if this.namespaces.is_none() {
                            this.watch_namespaces(cx);
                        }
                    }
                    Err(error) => this.discovery = DiscoveryState::Failed(error),
                }
                cx.emit(SessionEvent::TypesChanged);
                cx.notify();
            })
            .ok();
        }));
    }

    // ----- namespaces -----

    /// The global namespace filter; `None` = all namespaces. Never an empty set.
    pub fn selected_namespaces(&self) -> Option<&Arc<HashSet<Arc<str>>>> {
        self.selected.as_ref()
    }

    /// The selection in a few words, for the selector in the title bar.
    pub fn namespace_summary(&self) -> SharedString {
        namespace_summary(self.selected.as_deref())
    }

    /// The selected namespace when exactly one is selected.
    pub fn single_selected_namespace(&self) -> Option<Arc<str>> {
        let selected = self.selected.as_ref()?;
        if selected.len() == 1 { selected.iter().next().cloned() } else { None }
    }

    /// Sets the global namespace filter (`None` or an empty set = all) and persists it for this
    /// cluster. It applies to every namespaced view at once (`NamespacesChanged`). Purely local:
    /// no store is re-listed.
    pub fn set_selected_namespaces(&mut self, selection: Option<HashSet<Arc<str>>>, cx: &mut Context<Self>) {
        // What the user picks now is theirs to keep; what they merely left selected still has
        // to be checked against the namespace list.
        match &selection {
            Some(selection) => self.unverified.retain(|name| selection.contains(name)),
            None => self.unverified.clear(),
        }
        self.apply_selection(selection, cx);
    }

    fn apply_selection(&mut self, selection: Option<HashSet<Arc<str>>>, cx: &mut Context<Self>) {
        let selection = selection.filter(|set| !set.is_empty()).map(Arc::new);
        if selection == self.selected {
            return;
        }
        self.selected = selection;
        let (key, saved) = (self.prefs_key.clone(), self.selected.clone());
        Persist::update(cx, |state| state.set_namespaces(&key, saved.as_deref()));
        cx.emit(SessionEvent::NamespacesChanged);
        cx.notify();
    }

    /// The live namespaces table, when the type exists.
    pub fn namespaces_store(&self) -> Option<&StoreHandle> {
        self.namespaces.as_ref()
    }

    /// Namespace names: `default` first, then alphabetical. Includes selected namespaces the
    /// list does not (yet) contain, so a restricted user can still see their selection.
    /// O(namespaces · log): call when the picker opens or the store changes, not per frame.
    pub fn namespace_names(&self, cx: &App) -> Vec<Arc<str>> {
        let mut names: HashSet<Arc<str>> =
            self.namespaces.iter().flat_map(|h| h.read(cx).model().rows().iter().map(|row| row.name.clone())).collect();
        names.extend(self.selected.iter().flat_map(|set| set.iter().cloned()));
        names.extend(self.session.default_namespace().cloned());
        let mut names: Vec<Arc<str>> = names.into_iter().collect();
        names.sort_by(|a, b| (&**a != "default", a).cmp(&(&**b != "default", b)));
        names
    }

    // ----- session loss -----

    /// Set when a watch failed because the credentials are no longer accepted.
    pub fn lost(&self) -> Option<&ApiError> {
        self.lost.as_ref()
    }

    /// Marks the session as lost (shows the reconnect banner). Table stores report this by
    /// themselves; call it when an object watch or a one-off request fails with
    /// `ApiErrorKind::Unauthorized` or `ApiErrorKind::Auth`.
    pub fn report_auth_lost(&mut self, error: ApiError, cx: &mut Context<Self>) {
        if self.lost.is_none() {
            self.lost = Some(error);
            cx.emit(SessionEvent::Lost);
            cx.notify();
        }
    }

    pub fn reconnect_state(&self) -> &ReconnectState {
        &self.reconnect
    }

    /// Re-runs the provider's connect for the same cluster and options and swaps the session
    /// in place, keeping the namespace selection. Emits `Replaced` on success.
    ///
    /// The reconnect belongs to the engine session it was started for: when that one is
    /// replaced meanwhile (another tab's picker re-targeted the cluster; every install bumps
    /// the epoch), whatever this reconnect still reports or brings back is dropped.
    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        if matches!(self.reconnect, ReconnectState::Running(_)) {
            return;
        }
        self.reconnect = ReconnectState::Running(ConnectStage::Credentials);
        cx.emit(SessionEvent::ReconnectProgress);
        cx.notify();
        let target = self.target.clone();
        let epoch = self.session_epoch;
        self.reconnect_task = Some(cx.spawn(async move |this, cx| {
            let progress = this.clone();
            let result = connect(target, cx, move |stage, cx| {
                progress
                    .update(cx, |this, cx| {
                        if this.session_epoch == epoch {
                            this.reconnect = ReconnectState::Running(stage);
                            cx.emit(SessionEvent::ReconnectProgress);
                            cx.notify();
                        }
                    })
                    .ok();
            })
            .await;
            let connected = match result {
                Ok(connected) => connected,
                Err(error) => {
                    this.update(cx, |this, cx| {
                        if this.session_epoch != epoch {
                            return;
                        }
                        this.reconnect = match error {
                            ConnectError::Cancelled => ReconnectState::Idle,
                            error => ReconnectState::Failed(error.to_string()),
                        };
                        cx.emit(SessionEvent::ReconnectProgress);
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let session = connected.session.clone();
            let swapped = this.update(cx, |this, cx| {
                if this.session_epoch != epoch {
                    // The session was replaced while this was connecting: installing now
                    // would undo that, and rebuild every tab a second time.
                    close_session(connected.session.clone(), cx).detach();
                    return;
                }
                if Sessions::quitting(cx) {
                    // Quitting has already collected the session to close: installing another
                    // one now would leave it (and its credentials) behind.
                    close_session(connected.session.clone(), cx).detach();
                    this.reconnect = ReconnectState::Idle;
                    return;
                }
                this.install(connected, cx);
            });
            if swapped.is_err() {
                // The view went away while connecting: do not leak the new session.
                cx.update(|cx| close_session(session, cx).detach());
            }
        }));
    }

    /// Bumped whenever the engine session is replaced (a reconnect, a re-target): what was
    /// built from the old one is stale.
    pub fn epoch(&self) -> u64 {
        self.session_epoch
    }

    /// Swaps a newly established connection into this session, for every tab showing it: the
    /// old engine session is closed, every store is replaced and the namespace selection is
    /// kept. Emits `Replaced`, then `TypesChanged`.
    pub(crate) fn install(&mut self, mut connected: Connected, cx: &mut Context<Self>) {
        let old = std::mem::replace(&mut self.session, connected.session.clone());
        self.session_epoch += 1;
        // Neither a discovery of the old session nor a reconnect that lost the race may report
        // into the new one. The reconnect is not dropped here (this may be running inside it):
        // it finds the epoch changed and discards what it brings.
        self.discovery_task = None;
        close_session(old, cx).detach();
        self.target = connected.target.clone();
        self.set_types(std::mem::take(&mut connected.types));
        // The selection is kept; namespaces deleted while the session was lost are dropped
        // when the new namespace list has loaded. Names the old list never had (typed in by
        // the user) stay theirs to keep.
        self.unverified = self.reverify_after_reconnect(cx);
        self.registry.update(cx, |registry, cx| registry.reset(connected.session.clone(), cx));
        // The old session's store died with it; panes are rebuilt and subscribe to this one.
        self.metrics = cx.new(|_| MetricsHub::new(&connected.session));
        self.watch_namespaces(cx);
        self.lost = None;
        self.reconnect = ReconnectState::Idle;
        self.discovery = DiscoveryState::Idle;
        cx.emit(SessionEvent::Replaced);
        cx.emit(SessionEvent::TypesChanged);
        cx.notify();
    }
}

/// The namespace selection in a few words: what the global selector shows.
pub fn namespace_summary(selected: Option<&HashSet<Arc<str>>>) -> SharedString {
    match selected {
        None => "All namespaces".into(),
        Some(set) if set.is_empty() => "All namespaces".into(),
        Some(set) if set.len() == 1 => set.iter().next().map(|ns| ns.to_string()).unwrap_or_default().into(),
        Some(set) => format!("{} namespaces", set.len()).into(),
    }
}

/// The selected namespaces by name, for the selector's tooltip: sorted, at most `limit` of them.
pub fn namespace_names_summary(selected: &HashSet<Arc<str>>, limit: usize) -> String {
    let mut names: Vec<&str> = selected.iter().map(|ns| &**ns).collect();
    names.sort_unstable();
    let more = names.len().saturating_sub(limit);
    names.truncate(limit);
    let mut text = names.join(", ");
    if more > 0 {
        text.push_str(&format!(" and {more} more"));
    }
    text
}

/// `selected` without the `unverified` names that do not exist; `None` when nothing is dropped.
/// An empty result means "all namespaces". Names outside `unverified` are never dropped: a user
/// who may not list namespaces, or who typed one that is yet to be created, keeps their choice.
pub fn without_missing(
    selected: &HashSet<Arc<str>>,
    unverified: &HashSet<Arc<str>>,
    exists: impl Fn(&str) -> bool,
) -> Option<HashSet<Arc<str>>> {
    let gone = |name: &Arc<str>| unverified.contains(name) && !exists(name);
    selected.iter().any(gone).then(|| selected.iter().filter(|name| !gone(name)).cloned().collect())
}

/// The selected names to check again when a session is replaced by a reconnect: those that
/// were still waiting to be checked, and those the old session's namespace list contained
/// (`was_listed`; false for everything when that list never loaded). A namespace that existed
/// may have been deleted while the session was lost. A name the list never had was typed in
/// by the user (a namespace about to be created, or one a restricted user cannot list) and is
/// kept, as [`without_missing`] promises.
pub fn to_reverify(
    selected: &HashSet<Arc<str>>,
    unverified: &HashSet<Arc<str>>,
    was_listed: impl Fn(&str) -> bool,
) -> HashSet<Arc<str>> {
    selected.iter().filter(|name| unverified.contains(*name) || was_listed(name)).cloned().collect()
}

/// Resolves a kubectl-style name among `types` (see [`ClusterSession::find_type`]).
pub fn find_type<'a>(types: &'a [ResourceType], name: &str) -> Option<&'a ResourceType> {
    let name = name.trim().to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    let matches = |ty: &ResourceType| {
        *ty.key.plural == *name
            || ty.kind.eq_ignore_ascii_case(&name)
            || ty.short_names.iter().any(|s| s.eq_ignore_ascii_case(&name))
            || (!ty.key.group.is_empty()
                && (name == format!("{}.{}", ty.key.plural, ty.key.group)
                    || name == format!("{}/{}", ty.key.group, ty.key.plural)))
    };
    types.iter().find(|ty| ty.listable() && matches(ty)).or_else(|| types.iter().find(|ty| matches(ty)))
}

/// Closes `session` on the tokio runtime; the task resolves when cleanup has finished. Quitting
/// waits for it (see [`Pending`]) even when the task is dropped.
pub fn close_session(session: Session, cx: &App) -> Task<()> {
    let rt = Tokio::handle(cx);
    let join = match cx.try_global::<Sessions>() {
        Some(sessions) => sessions.pending().close(session, &rt),
        None => rt.spawn(async move { session.close().await }),
    };
    cx.background_executor().spawn(async move {
        join.await.ok();
    })
}

/// Whether `name` can be a namespace name (an RFC 1123 label): what the pickers accept as a
/// typed name that the namespace list does not contain.
pub fn is_namespace_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let alnum = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    (1..=63).contains(&bytes.len())
        && bytes.first().is_some_and(alnum)
        && bytes.last().is_some_and(alnum)
        && bytes.iter().all(|byte| alnum(byte) || *byte == b'-')
}

/// The namespace `query` names when it is not among `names`: a user who may not list
/// namespaces can still select theirs by typing it in full.
pub fn typed_namespace(query: &str, names: &[Arc<str>]) -> Option<Arc<str>> {
    let query = query.trim();
    (is_namespace_name(query) && !names.iter().any(|name| **name == *query)).then(|| query.into())
}

/// The types an event's bare `kind` may refer to: more than one when several API groups serve
/// a kind of that name. Types that can be read win over those that cannot.
pub fn types_of_kind<'a>(types: &'a [ResourceType], kind: &str) -> Vec<&'a ResourceType> {
    let named: Vec<&ResourceType> = types.iter().filter(|ty| ty.kind.eq_ignore_ascii_case(kind.trim())).collect();
    let mut readable: Vec<&ResourceType> = named.iter().copied().filter(|ty| ty.listable()).collect();
    if readable.is_empty() {
        readable = named;
    }
    // Several served versions of one group are the same objects: keep the first.
    let mut groups: Vec<&str> = Vec::new();
    readable.retain(|ty| {
        let new = !groups.contains(&&*ty.key.group);
        groups.push(&ty.key.group);
        new
    });
    readable
}

/// The type `api_version` + `kind` name (an event's `involvedObject`, an owner reference): the
/// exact version when it is served, else any version of that group.
pub fn resolve_kind<'a>(types: &'a [ResourceType], api_version: &str, kind: &str) -> Option<&'a ResourceType> {
    let group = api_version.rsplit_once('/').map_or("", |(group, _)| group);
    let mut same_group = types.iter().filter(|t| &*t.kind == kind && &*t.key.group == group);
    let first = same_group.next()?;
    Some(std::iter::once(first).chain(same_group).find(|t| t.key.api_version() == api_version).unwrap_or(first))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn ty(group: &str, plural: &str, kind: &str, short: &[&str], verbs: &[&str]) -> ResourceType {
        ResourceType {
            key: TypeKey::new(group, "v1", plural),
            kind: kind.into(),
            namespaced: true,
            verbs: verbs.iter().map(|verb| Arc::from(*verb)).collect(),
            short_names: short.iter().map(|name| Arc::from(*name)).collect(),
            categories: Vec::new(),
        }
    }

    /// A small discovery result in discovery order (core first, then groups alphabetically).
    pub(crate) fn sample_types() -> Vec<ResourceType> {
        let all = &["list", "watch", "get"][..];
        vec![
            ty("", "configmaps", "ConfigMap", &["cm"], all),
            ty("", "events", "Event", &["ev"], all),
            ty("", "namespaces", "Namespace", &["ns"], all),
            ty("", "pods", "Pod", &["po"], all),
            ty("", "bindings", "Binding", &[], &["create"]),
            ty("apps", "deployments", "Deployment", &["deploy"], all),
            ty("events.k8s.io", "events", "Event", &["ev"], all),
            ty("policy", "poddisruptionbudgets", "PodDisruptionBudget", &["pdb"], all),
            ty("metrics.k8s.io", "pods", "PodMetrics", &[], &["get"]),
        ]
    }

    #[test]
    fn find_type_resolves_kubectl_names() {
        let types = sample_types();
        let find = |name: &str| find_type(&types, name).map(|ty| ty.key.to_string());
        assert_eq!(find("po").as_deref(), Some("v1/pods"));
        assert_eq!(find("pods").as_deref(), Some("v1/pods"));
        assert_eq!(find("Pod").as_deref(), Some("v1/pods"));
        assert_eq!(find("  POD ").as_deref(), Some("v1/pods"));
        assert_eq!(find("deploy").as_deref(), Some("apps/v1/deployments"));
        assert_eq!(find("deployments.apps").as_deref(), Some("apps/v1/deployments"));
        assert_eq!(find("apps/deployments").as_deref(), Some("apps/v1/deployments"));
        // The core group wins a tie; the other is reachable by its qualified name.
        assert_eq!(find("events").as_deref(), Some("v1/events"));
        assert_eq!(find("events.events.k8s.io").as_deref(), Some("events.k8s.io/v1/events"));
        // A type that cannot be listed is only found when nothing listable matches.
        assert_eq!(find("binding").as_deref(), Some("v1/bindings"));
        assert_eq!(find("pods.metrics.k8s.io").as_deref(), Some("metrics.k8s.io/v1/pods"));
        assert_eq!(find(""), None);
        assert_eq!(find("p"), None);
        assert_eq!(find("widgets"), None);
    }

    #[test]
    fn typed_namespaces_must_be_valid_and_unlisted() {
        let names: Vec<Arc<str>> = vec!["default".into(), "team-a".into()];
        assert_eq!(typed_namespace(" team-payments ", &names).as_deref(), Some("team-payments"));
        assert_eq!(typed_namespace("team", &names).as_deref(), Some("team"), "a prefix of a listed name is new");
        assert_eq!(typed_namespace("team-a", &names), None, "already listed");
        for bad in ["", "Team", "-a", "a-", "a b", "a.b", "a_b", &"x".repeat(64)] {
            assert_eq!(typed_namespace(bad, &names), None, "{bad:?}");
        }
        assert!(is_namespace_name(&"x".repeat(63)) && is_namespace_name("0"));
    }

    fn names(names: &[&str]) -> HashSet<Arc<str>> {
        names.iter().map(|name| Arc::from(*name)).collect()
    }

    /// The regression: a selection restored from the state file kept namespaces that had been
    /// deleted since, so every table of the cluster came up empty (or short) with no way to
    /// tell why. They are dropped, but only against a namespace list that has actually loaded.
    #[test]
    fn restored_namespaces_that_no_longer_exist_are_dropped() {
        let listed = ["default", "payments", "team-a"];
        let exists = |name: &str| listed.contains(&name);
        let restored = names(&["payments", "old-team"]);

        assert_eq!(without_missing(&restored, &restored, exists), Some(names(&["payments"])));
        assert_eq!(without_missing(&names(&["payments", "team-a"]), &restored, exists), None, "all still exist");
        // Nothing left: an empty selection, which the session treats as "all namespaces".
        assert_eq!(without_missing(&names(&["old-team"]), &names(&["old-team"]), exists), Some(HashSet::new()));
        // A namespace picked in this session (typed by a user who may not list namespaces, or
        // not created yet) is not second-guessed, and neither is anything once verified.
        assert_eq!(without_missing(&names(&["payments", "typed-in"]), &names(&["payments"]), exists), None);
        assert_eq!(without_missing(&names(&["typed-in"]), &HashSet::new(), exists), None);
        // Only the unverified part of a mixed selection is checked.
        assert_eq!(
            without_missing(&names(&["old-team", "typed-in", "default"]), &names(&["old-team", "default"]), exists),
            Some(names(&["typed-in", "default"]))
        );
    }

    /// The regression: a reconnect put every selected name back under verification, so a
    /// namespace the user had typed in (not created yet) was dropped when the new list loaded
    /// and the selection silently became "all namespaces".
    #[test]
    fn a_reconnect_rechecks_only_what_the_cluster_had() {
        let old_list = ["default", "payments", "team-a"];
        let was_listed = |name: &str| old_list.contains(&name);
        let selected = names(&["payments", "not-created-yet"]);
        // The typed name is not re-checked; the listed one is (it may be gone by now).
        let recheck = to_reverify(&selected, &HashSet::new(), was_listed);
        assert_eq!(recheck, names(&["payments"]));
        // The new list no longer has `payments`: it is dropped, the typed name stays.
        let new_list = ["default", "team-a"];
        assert_eq!(
            without_missing(&selected, &recheck, |name| new_list.contains(&name)),
            Some(names(&["not-created-yet"]))
        );
        // Everything still there: nothing changes.
        assert_eq!(without_missing(&selected, &recheck, was_listed), None);
        // What was still waiting to be checked keeps waiting, listed or not.
        let restored = names(&["old-team"]);
        assert_eq!(to_reverify(&names(&["old-team", "typed"]), &restored, was_listed), restored);
        // The old list never loaded (a restricted user): nothing they picked is second-guessed.
        assert_eq!(to_reverify(&selected, &HashSet::new(), |_| false), HashSet::new());
    }

    #[test]
    fn the_selector_summarises_the_selection() {
        assert_eq!(&*namespace_summary(None), "All namespaces");
        assert_eq!(&*namespace_summary(Some(&HashSet::new())), "All namespaces");
        assert_eq!(&*namespace_summary(Some(&names(&["payments"]))), "payments");
        assert_eq!(&*namespace_summary(Some(&names(&["a", "b", "c"]))), "3 namespaces");

        assert_eq!(namespace_names_summary(&names(&["b", "c", "a"]), 12), "a, b, c");
        assert_eq!(namespace_names_summary(&names(&["b", "c", "a", "d"]), 2), "a, b and 2 more");
    }

    #[test]
    fn a_kind_served_by_several_groups_is_ambiguous() {
        let all = &["list", "watch", "get"][..];
        let mut types = sample_types();
        types.push(ty("cluster.x-k8s.io", "clusters", "Cluster", &[], all));
        types.push(ty("postgresql.cnpg.io", "clusters", "Cluster", &[], all));
        let keys = |kind: &str| types_of_kind(&types, kind).iter().map(|ty| ty.key.to_string()).collect::<Vec<_>>();
        assert_eq!(keys("pod"), ["v1/pods"], "the events table prints kinds in lower case");
        assert_eq!(keys("Cluster"), ["cluster.x-k8s.io/v1/clusters", "postgresql.cnpg.io/v1/clusters"]);
        assert_eq!(keys("Event"), ["v1/events", "events.k8s.io/v1/events"]);
        assert_eq!(keys("Binding"), ["v1/bindings"], "an unlistable type is still found");
        assert!(keys("Widget").is_empty());
        // Short names and plurals are not kinds: `po/x` in an Object cell never means pods.
        assert!(keys("po").is_empty() && keys("pods").is_empty());

        let resolve =
            |api_version: &str, kind: &str| resolve_kind(&types, api_version, kind).map(|ty| ty.key.to_string());
        assert_eq!(resolve("postgresql.cnpg.io/v1", "Cluster").as_deref(), Some("postgresql.cnpg.io/v1/clusters"));
        assert_eq!(resolve("cluster.x-k8s.io/v1beta1", "Cluster").as_deref(), Some("cluster.x-k8s.io/v1/clusters"));
        assert_eq!(resolve("v1", "Pod").as_deref(), Some("v1/pods"));
        assert_eq!(resolve("example.com/v1", "Cluster"), None);
    }

    #[test]
    fn quitting_waits_for_closes_and_connects_in_flight() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        rt.block_on(async {
            let pending = Pending::default();
            let brief = std::time::Duration::from_millis(30);
            // Nothing pending: resolves at once.
            assert!(tokio::time::timeout(brief, pending.settled(true)).await.is_ok());

            let connect = pending.connecting();
            assert!(tokio::time::timeout(brief, pending.settled(true)).await.is_err(), "a connect is in flight");
            assert!(tokio::time::timeout(brief, pending.settled(false)).await.is_ok(), "but nothing is closing");

            let close = pending.guard(false);
            let waiter = tokio::spawn({
                let pending = pending.clone();
                async move { pending.settled(true).await }
            });
            tokio::time::sleep(brief).await;
            assert!(!waiter.is_finished());
            drop(connect);
            tokio::time::sleep(brief).await;
            assert!(!waiter.is_finished(), "the close is still running");
            drop(close);
            assert!(tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await.is_ok());
        });
    }

    #[test]
    fn connect_targets_round_trip_through_the_state_file() {
        let saved = SavedTarget {
            provider: "kubeconfig".into(),
            cluster: "prod".into(),
            title: String::new(),
            choices: vec![("role".into(), "viewer".into())],
        };
        let target = ConnectTarget::from_saved(&saved);
        assert_eq!(&*target.title, "prod", "an empty title falls back to the cluster id");
        assert_eq!(target.prefs_key(), "kubeconfig/prod");
        assert!(target.entry.is_none());
        let back = target.to_saved();
        assert_eq!(back, SavedTarget { title: "prod".into(), ..saved });

        let by_id = ConnectTarget::by_id("demo", "demo-small");
        assert_eq!((&*by_id.provider_id, &*by_id.cluster_id, by_id.choices.len()), ("demo", "demo-small", 0));
    }
}
