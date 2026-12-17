//! Live table stores shared by every pane.
//!
//! * [`ResourceStore`] owns one [`TableModel`] and the task that pumps its `TableWatch`:
//!   batches are drained, applied and followed by at most one `notify` per ~16 ms, or less
//!   often while a pane reports that recomputing its view of this store is expensive.
//! * [`StoreRegistry`] maps `(TypeKey, StoreScope, TableQuery)` to a store for the current
//!   session. Panes get a [`StoreHandle`] from [`StoreRegistry::acquire_query`]; dropping the last
//!   handle starts a 60 s grace period after which the store (and its watch) is dropped, so
//!   revisiting a table is instant.
//! * [`TableSource`] is what a pane showing one type should hold: it applies the rule
//!   "namespace filtering is local on a cluster-wide store; if that is forbidden, list the
//!   selected namespaces themselves: one namespaced store, or several merged into one".
//!
//! # Usage from a pane
//!
//! ```ignore
//! let mut source = TableSource::new(&session, &ty, cx);
//! let mut store_sub = cx.observe(source.store(), |this, _, cx| this.store_changed(cx));
//! cx.subscribe(&session, |this, _, event: &SessionEvent, cx| {
//!     if matches!(event, SessionEvent::NamespacesChanged) { this.store_changed(cx) }
//! });
//!
//! fn store_changed(&mut self, cx: &mut Context<Self>) {
//!     if self.source.reconcile(cx) {
//!         // the underlying store was swapped: observe the new one
//!         self.store_sub = cx.observe(self.source.store(), |this, _, cx| this.store_changed(cx));
//!     }
//!     let store = self.source.store().read(cx);
//!     if store.model().generation() != self.seen_generation {   // rows changed
//!         self.seen_generation = store.model().generation();
//!         self.view = store.model().compute_view(&spec);     // the only O(rows) work
//!     }
//!     cx.notify();
//! }
//! ```

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, Context, Entity, EventEmitter, SharedString, Task};
use kuboid_core::model::TableModel;
use kuboid_core::session::Session;
use kuboid_core::types::{ApiError, ApiErrorKind, ResourceType, Scope, StoreEvent, TableQuery, TypeKey, WatchStatus};
use kuboid_core::watch::needs_namespace_scope;

use crate::session_state::ClusterSession;

/// Minimum spacing between two apply+notify rounds of one store.
const FRAME: Duration = Duration::from_millis(16);
/// A store leaves this many times a pane's view recompute between two rounds, so recomputing
/// takes at most about a fifth of the UI thread however large the table and costly the sort.
const VIEW_COST_FACTOR: u32 = 4;
/// Upper bound of that spacing: a huge table still moves twice a second.
const MAX_PUMP_DELAY: Duration = Duration::from_millis(500);
/// A reported view cost counts while the pane keeps reporting (it does on every recompute).
const VIEW_COST_TTL: Duration = Duration::from_secs(2);
/// Most namespaces listed side by side when the cluster-wide list is forbidden: each one is a
/// watch of its own.
pub const MAX_MERGED_NAMESPACES: usize = 24;
/// How long a store without subscribers is kept warm.
pub const IDLE_GRACE: Duration = Duration::from_secs(60);
/// How long a store acquired only for an object pane's related resources stays warm: long
/// enough to go back, short enough that clicking through objects does not pile up watches.
pub const RELATED_IDLE_GRACE: Duration = Duration::from_secs(10);
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Process-wide UI counters for the debug HUD and the self-test.
pub mod ui_stats {
    use super::*;

    pub static STORE_APPLIES: AtomicU64 = AtomicU64::new(0);
    pub static STORE_NOTIFIES: AtomicU64 = AtomicU64::new(0);
    pub static STORE_EVENTS: AtomicU64 = AtomicU64::new(0);
    pub static RENDERS: AtomicU64 = AtomicU64::new(0);
    pub static VIEW_RECOMPUTES: AtomicU64 = AtomicU64::new(0);
    /// Table panes currently alive: more than the one on screen means a pane leaked.
    pub static TABLE_PANES: AtomicU64 = AtomicU64::new(0);

    /// Call once per `render` of a top-level view or pane.
    pub fn count_render() {
        RENDERS.fetch_add(1, Ordering::Relaxed);
    }

    /// Call once per O(rows) recompute of a pane's view (table filter/sort, dashboard recount).
    pub fn count_view_recompute() {
        VIEW_RECOMPUTES.fetch_add(1, Ordering::Relaxed);
    }

    pub fn table_pane_opened() {
        TABLE_PANES.fetch_add(1, Ordering::Relaxed);
    }

    pub fn table_pane_released() {
        TABLE_PANES.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn table_panes() -> u64 {
        TABLE_PANES.load(Ordering::Relaxed)
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Snapshot {
        pub store_applies: u64,
        pub store_notifies: u64,
        pub store_events: u64,
        pub renders: u64,
        pub view_recomputes: u64,
    }

    pub fn snapshot() -> Snapshot {
        Snapshot {
            store_applies: STORE_APPLIES.load(Ordering::Relaxed),
            store_notifies: STORE_NOTIFIES.load(Ordering::Relaxed),
            store_events: STORE_EVENTS.load(Ordering::Relaxed),
            renders: RENDERS.load(Ordering::Relaxed),
            view_recomputes: VIEW_RECOMPUTES.load(Ordering::Relaxed),
        }
    }

    impl Snapshot {
        pub fn since(&self, earlier: &Snapshot) -> Snapshot {
            Snapshot {
                store_applies: self.store_applies - earlier.store_applies,
                store_notifies: self.store_notifies - earlier.store_notifies,
                store_events: self.store_events - earlier.store_events,
                renders: self.renders - earlier.renders,
                view_recomputes: self.view_recomputes - earlier.view_recomputes,
            }
        }
    }
}

/// Emitted when a store's watch failed because the credentials are no longer accepted.
#[derive(Clone, Debug)]
pub struct AuthLost(pub ApiError);

/// Timings of a store, relative to its creation.
#[derive(Clone, Copy, Debug, Default)]
pub struct StoreTimings {
    pub first_rows: Option<Duration>,
    pub live: Option<Duration>,
    pub applies: u64,
}

/// Which namespaces a store lists.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum StoreScope {
    /// One cluster-wide list (`Scope::All`).
    All,
    /// One namespaced list (`Scope::Namespace`).
    Namespace(Arc<str>),
    /// Several namespaced lists merged into one model, for users who may list a type in their
    /// namespaces but not across the cluster. Sorted, at least two.
    Namespaces(Arc<[Arc<str>]>),
}

impl StoreScope {
    /// The store for exactly `namespaces`; `None` for an empty selection.
    pub fn of<'a>(namespaces: impl IntoIterator<Item = &'a Arc<str>>) -> Option<Self> {
        let mut names: Vec<Arc<str>> = namespaces.into_iter().cloned().collect();
        names.sort();
        names.dedup();
        match names.len() {
            0 => None,
            1 => names.pop().map(StoreScope::Namespace),
            _ => Some(StoreScope::Namespaces(names.into())),
        }
    }

    /// The store holds only rows of the namespaces it names (no local namespace filter needed).
    pub fn is_namespaced(&self) -> bool {
        !matches!(self, StoreScope::All)
    }

    /// The engine scope of each list this store is made of.
    fn parts(&self) -> Vec<Scope> {
        match self {
            StoreScope::All => vec![Scope::All],
            StoreScope::Namespace(ns) => vec![Scope::Namespace(ns.clone())],
            StoreScope::Namespaces(names) => names.iter().cloned().map(Scope::Namespace).collect(),
        }
    }
}

impl From<Scope> for StoreScope {
    fn from(scope: Scope) -> Self {
        match scope {
            Scope::All => StoreScope::All,
            Scope::Namespace(ns) => StoreScope::Namespace(ns),
        }
    }
}

/// State of one namespaced list of a merged store.
struct Part {
    namespace: Option<Arc<str>>,
    status: WatchStatus,
    /// Between this part's `ListStarted` and `ListDone`.
    listing: bool,
    loaded: bool,
    /// Uids upserted since `ListStarted`.
    listed: HashSet<Arc<str>>,
}

/// Feeds several namespaced watches into one [`TableModel`]. The model's own re-list protocol
/// prunes every row a list did not mention, which would drop the other namespaces' rows, so
/// each part's `ListStarted`/`ListDone` is translated here into removals within its namespace;
/// the model sees one status and becomes "loaded" once every part has listed.
struct Merge {
    parts: Vec<Part>,
}

impl Merge {
    fn new(scopes: &[Scope]) -> Self {
        let parts = scopes
            .iter()
            .map(|scope| Part {
                namespace: match scope {
                    Scope::All => None,
                    Scope::Namespace(ns) => Some(ns.clone()),
                },
                status: WatchStatus::Listing,
                listing: false,
                loaded: false,
                listed: HashSet::new(),
            })
            .collect();
        Self { parts }
    }

    /// One status for all parts: the worst of them.
    fn status(&self) -> WatchStatus {
        let find = |wanted: fn(&WatchStatus) -> bool| self.parts.iter().map(|part| &part.status).find(|s| wanted(s));
        find(|status| matches!(status, WatchStatus::Failed(_)))
            .or_else(|| find(|status| matches!(status, WatchStatus::Retrying { .. })))
            .or_else(|| find(|status| matches!(status, WatchStatus::Listing)))
            .cloned()
            .unwrap_or(WatchStatus::Live)
    }

    /// Rewrites a batch of part `at` into what `model` (the merged model, before this batch)
    /// should apply.
    fn translate(&mut self, at: usize, batch: Vec<StoreEvent>, model: &TableModel) -> Vec<StoreEvent> {
        let mut out = Vec::with_capacity(batch.len());
        for event in batch {
            let Some(part) = self.parts.get_mut(at) else { break };
            match event {
                StoreEvent::ListStarted => {
                    part.listing = true;
                    part.listed.clear();
                }
                StoreEvent::Upsert(rows) => {
                    if part.listing {
                        part.listed.extend(rows.iter().map(|row| row.uid.clone()));
                    }
                    out.push(StoreEvent::Upsert(rows));
                }
                StoreEvent::ListDone => {
                    if std::mem::take(&mut part.listing) {
                        let stale: Vec<Arc<str>> = model
                            .rows()
                            .iter()
                            .filter(|row| row.namespace == part.namespace && !part.listed.contains(&row.uid))
                            .map(|row| row.uid.clone())
                            .collect();
                        part.listed = HashSet::new();
                        if !stale.is_empty() {
                            out.push(StoreEvent::Remove(stale));
                        }
                    }
                    part.loaded = true;
                    if self.parts.iter().all(|part| part.loaded) {
                        out.push(StoreEvent::ListDone);
                    }
                }
                StoreEvent::Status(status) => {
                    part.status = status;
                    out.push(StoreEvent::Status(self.status()));
                }
                event @ (StoreEvent::Columns(_) | StoreEvent::Remove(_)) => out.push(event),
            }
        }
        out
    }
}

/// How long a store waits after applying a batch, given what a pane last reported its view
/// recompute to cost: slow consumers make the engine coalesce more instead of falling behind.
fn pump_delay(view_cost: Option<Duration>) -> Duration {
    view_cost.map_or(FRAME, |cost| (cost * VIEW_COST_FACTOR).clamp(FRAME, MAX_PUMP_DELAY))
}

/// One live table: the row model plus the task(s) feeding it.
pub struct ResourceStore {
    session: Session,
    ty: ResourceType,
    scope: StoreScope,
    query: TableQuery,
    model: TableModel,
    /// Present for a store merged from several namespaced lists.
    merge: Option<Merge>,
    /// Cost of the most expensive pane view of this store, and when it was reported.
    view_cost: Option<(Duration, Instant)>,
    created: Instant,
    timings: StoreTimings,
    _pumps: Vec<Task<()>>,
}

impl EventEmitter<AuthLost> for ResourceStore {}

impl ResourceStore {
    fn new(session: &Session, ty: &ResourceType, scope: StoreScope, query: TableQuery, cx: &mut Context<Self>) -> Self {
        let parts = scope.parts();
        let pumps = Self::pumps(session, ty, &parts, &query, cx);
        Self {
            session: session.clone(),
            ty: ty.clone(),
            merge: (parts.len() > 1).then(|| Merge::new(&parts)),
            scope,
            query,
            model: TableModel::new(),
            view_cost: None,
            created: Instant::now(),
            timings: StoreTimings::default(),
            _pumps: pumps,
        }
    }

    /// Starts one watch per part and the tasks that feed them into the model, one batch per
    /// frame (see [`pump_delay`]).
    fn pumps(
        session: &Session,
        ty: &ResourceType,
        parts: &[Scope],
        query: &TableQuery,
        cx: &mut Context<Self>,
    ) -> Vec<Task<()>> {
        parts
            .iter()
            .enumerate()
            .map(|(part, scope)| {
                let mut watch = session.watch_table(ty, scope.clone(), query.clone());
                cx.spawn(async move |this, cx| {
                    while let Some(mut batch) = watch.next_batch().await {
                        batch.extend(watch.drain());
                        let applied = this.update(cx, |this, cx| {
                            this.apply(part, batch, cx);
                            this.pump_delay()
                        });
                        let Ok(delay) = applied else { break };
                        cx.background_executor().timer(delay).await;
                    }
                })
            })
            .collect()
    }

    /// Starts fresh watches after a permanent failure. The rows shown so far stay until the new
    /// list completes; every handle and observer of this store stays valid. A no-op while the
    /// watch is still running.
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        if self.failure().is_none() {
            return;
        }
        let parts = self.scope.parts();
        if let Some(merge) = &mut self.merge {
            // Rows of every part stay; each part prunes its own namespace when it has listed.
            *merge = Merge::new(&parts);
        }
        self.model.apply(vec![StoreEvent::Status(WatchStatus::Listing)]);
        self._pumps = Self::pumps(&self.session, &self.ty, &parts, &self.query, cx);
        cx.notify();
    }

    fn apply(&mut self, part: usize, batch: Vec<StoreEvent>, cx: &mut Context<Self>) {
        ui_stats::STORE_EVENTS.fetch_add(batch.len() as u64, Ordering::Relaxed);
        ui_stats::STORE_APPLIES.fetch_add(1, Ordering::Relaxed);
        self.timings.applies += 1;
        let batch = match &mut self.merge {
            Some(merge) => merge.translate(part, batch, &self.model),
            None => batch,
        };
        let changes = self.model.apply(batch);
        if !changes.any() {
            return;
        }
        if self.timings.first_rows.is_none() && !self.model.is_empty() {
            self.timings.first_rows = Some(self.created.elapsed());
        }
        if self.timings.live.is_none() && matches!(self.model.status(), WatchStatus::Live) {
            self.timings.live = Some(self.created.elapsed());
        }
        if changes.status
            && let WatchStatus::Failed(error) = self.model.status()
            && matches!(error.kind, ApiErrorKind::Unauthorized | ApiErrorKind::Auth)
        {
            cx.emit(AuthLost(error.clone()));
        }
        ui_stats::STORE_NOTIFIES.fetch_add(1, Ordering::Relaxed);
        cx.notify();
    }

    /// A pane tells the store what recomputing its view just cost (filter + sort over every
    /// row). The store spaces its updates accordingly; see [`pump_delay`]. Does not notify.
    pub fn report_view_cost(&mut self, cost: Duration) {
        let now = Instant::now();
        // Several panes may show this store: the most expensive recent view sets the pace.
        self.view_cost = match self.view_cost {
            Some((known, at)) if known > cost && now.duration_since(at) < VIEW_COST_TTL => Some((known, at)),
            _ => Some((cost, now)),
        };
    }

    /// Spacing between two apply+notify rounds right now.
    pub fn pump_delay(&self) -> Duration {
        pump_delay(self.view_cost.filter(|(_, at)| at.elapsed() < VIEW_COST_TTL).map(|(cost, _)| cost))
    }

    pub fn scope(&self) -> &StoreScope {
        &self.scope
    }

    /// The row model. Row indices are unstable across batches: keep selections by uid.
    pub fn model(&self) -> &TableModel {
        &self.model
    }

    pub fn status(&self) -> &WatchStatus {
        self.model.status()
    }

    pub fn timings(&self) -> StoreTimings {
        self.timings
    }

    /// The permanent failure of this store, if its watch has stopped.
    pub fn failure(&self) -> Option<&ApiError> {
        match self.model.status() {
            WatchStatus::Failed(error) => Some(error),
            _ => None,
        }
    }
}

type StoreKey = (TypeKey, StoreScope, TableQuery);

struct Entry {
    store: Entity<ResourceStore>,
    /// Shared with every [`StoreHandle`]; the strong count minus one is the subscriber count.
    lease: Rc<()>,
    idle_since: Option<Instant>,
    /// How long the store is kept after its last subscriber left.
    grace: Duration,
    _auth: gpui::Subscription,
}

/// A subscription to a store. Clone it freely; the store stays subscribed while any clone lives.
#[derive(Clone)]
pub struct StoreHandle {
    store: Entity<ResourceStore>,
    _lease: Rc<()>,
}

impl StoreHandle {
    pub fn store(&self) -> &Entity<ResourceStore> {
        &self.store
    }

    pub fn read<'a>(&self, cx: &'a App) -> &'a ResourceStore {
        self.store.read(cx)
    }
}

/// Row of the debug HUD's store list.
#[derive(Clone, Debug)]
pub struct StoreInfo {
    pub ty: TypeKey,
    pub scope: StoreScope,
    pub query: TableQuery,
    pub rows: usize,
    pub status: WatchStatus,
    pub subscribers: usize,
    /// Time left before an unsubscribed store is dropped.
    pub drops_in: Option<Duration>,
}

/// All stores of one session.
pub struct StoreRegistry {
    session: Session,
    stores: HashMap<StoreKey, Entry>,
    _sweeper: Task<()>,
}

impl EventEmitter<AuthLost> for StoreRegistry {}

impl StoreRegistry {
    pub fn new(session: Session, cx: &mut Context<Self>) -> Self {
        let sweeper = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SWEEP_INTERVAL).await;
                if this.update(cx, |this, _| this.sweep()).is_err() {
                    break;
                }
            }
        });
        Self { session, stores: HashMap::new(), _sweeper: sweeper }
    }

    /// Subscribes to the store of `ty` in `scope`, starting its watch if needed; `query`
    /// narrows the list on the server (default: not at all). For cluster-scoped types the scope
    /// is ignored. Stores with different queries are separate: a narrowed one never serves an
    /// unfiltered table.
    pub fn acquire_query(
        &mut self,
        ty: &ResourceType,
        scope: StoreScope,
        query: TableQuery,
        cx: &mut Context<Self>,
    ) -> StoreHandle {
        self.acquire_with_grace(ty, scope, query, IDLE_GRACE, cx)
    }

    /// Like [`Self::acquire_query`], for the related resources of an object pane: the store is
    /// kept only [`RELATED_IDLE_GRACE`] after its last subscriber left (unless a table also
    /// acquired it, which raises the grace).
    pub fn acquire_related(
        &mut self,
        ty: &ResourceType,
        scope: StoreScope,
        query: TableQuery,
        cx: &mut Context<Self>,
    ) -> StoreHandle {
        self.acquire_with_grace(ty, scope, query, RELATED_IDLE_GRACE, cx)
    }

    fn acquire_with_grace(
        &mut self,
        ty: &ResourceType,
        scope: StoreScope,
        query: TableQuery,
        grace: Duration,
        cx: &mut Context<Self>,
    ) -> StoreHandle {
        let scope = if ty.namespaced { scope } else { StoreScope::All };
        let key = (ty.key.clone(), scope.clone(), query.clone());
        let session = &self.session;
        let entry = self.stores.entry(key).or_insert_with(|| {
            let store = cx.new(|cx| ResourceStore::new(session, ty, scope, query, cx));
            let auth = cx.subscribe(&store, |_, _, event: &AuthLost, cx| cx.emit(event.clone()));
            Entry { store, lease: Rc::new(()), idle_since: None, grace, _auth: auth }
        });
        entry.idle_since = None;
        entry.grace = entry.grace.max(grace);
        StoreHandle { store: entry.store.clone(), _lease: entry.lease.clone() }
    }

    /// The store of `ty` in `scope` narrowed by `query`, if it is currently alive (does not
    /// subscribe).
    pub fn peek_query(&self, ty: &TypeKey, scope: &Scope, query: &TableQuery) -> Option<&Entity<ResourceStore>> {
        self.stores.get(&(ty.clone(), scope.clone().into(), query.clone())).map(|entry| &entry.store)
    }

    /// Drops every store and starts over on `session` (after a reconnect). Handles held by
    /// panes keep their now-dead stores until the panes are rebuilt.
    pub fn reset(&mut self, session: Session, cx: &mut Context<Self>) {
        self.stores.clear();
        self.session = session;
        cx.notify();
    }

    fn sweep(&mut self) {
        let now = Instant::now();
        self.stores.retain(|_, entry| {
            if Rc::strong_count(&entry.lease) > 1 {
                entry.idle_since = None;
                return true;
            }
            let since = *entry.idle_since.get_or_insert(now);
            now.duration_since(since) < entry.grace
        });
    }

    /// How many stores are alive, subscribed or kept warm.
    pub fn store_count(&self) -> usize {
        self.stores.len()
    }

    /// One line per store, sorted by type, for the debug HUD.
    pub fn snapshot(&self, cx: &App) -> Vec<StoreInfo> {
        let now = Instant::now();
        let mut out: Vec<StoreInfo> = self
            .stores
            .iter()
            .map(|((ty, scope, query), entry)| {
                let store = entry.store.read(cx);
                let subscribers = Rc::strong_count(&entry.lease) - 1;
                StoreInfo {
                    ty: ty.clone(),
                    scope: scope.clone(),
                    query: query.clone(),
                    rows: store.model().len(),
                    status: store.status().clone(),
                    subscribers,
                    drops_in: (subscribers == 0).then(|| {
                        entry.grace.saturating_sub(entry.idle_since.map_or(Duration::ZERO, |t| now.duration_since(t)))
                    }),
                }
            })
            .collect();
        out.sort_by(|a, b| a.ty.cmp(&b.ty));
        out
    }
}

/// The store a pane shows for one resource type, following the namespace-scope fallback rule.
pub struct TableSource {
    session: Entity<ClusterSession>,
    ty: ResourceType,
    /// Server-side narrowing asked for by the pane (see [`TableSource::with_query`]).
    query: TableQuery,
    handle: StoreHandle,
    /// The cluster-wide list was refused for this type.
    all_forbidden: Option<ApiError>,
}

/// Which store shows `selected` namespaces of a namespaced type: the cluster-wide one, filtered
/// locally, unless that list is forbidden; then the selected namespaces are listed themselves.
/// Too many of them (see [`MAX_MERGED_NAMESPACES`]), or none, leaves the forbidden store and
/// its hint in place.
fn wanted_scope(all_forbidden: bool, selected: Option<&HashSet<Arc<str>>>) -> StoreScope {
    match selected {
        Some(selected) if all_forbidden && selected.len() <= MAX_MERGED_NAMESPACES => {
            StoreScope::of(selected).unwrap_or(StoreScope::All)
        }
        _ => StoreScope::All,
    }
}

/// The part of the global namespace selection a pane still has to apply itself to the rows of
/// a store in `scope`: all of it on a cluster-wide store of a namespaced type (changing the
/// selection is then a local re-filter, never a re-list), none for a cluster-scoped type (the
/// selection does not concern it) or a namespace-scoped store (the Forbidden fallback, which
/// lists exactly the selected namespaces).
fn local_filter<'a, T>(namespaced: bool, scope: &StoreScope, selected: Option<&'a T>) -> Option<&'a T> {
    selected.filter(|_| namespaced && !scope.is_namespaced())
}

impl TableSource {
    pub fn new(session: &Entity<ClusterSession>, ty: &ResourceType, cx: &mut App) -> Self {
        Self::with_query(session, ty, TableQuery::default(), cx)
    }

    /// A source whose list the server narrows by `query` (e.g. only warning events), so the
    /// rows the pane does not want are never downloaded. If the server rejects the query the
    /// source falls back to the unfiltered list, so the pane must still filter what it shows.
    pub fn with_query(session: &Entity<ClusterSession>, ty: &ResourceType, query: TableQuery, cx: &mut App) -> Self {
        let handle = session.update(cx, |s, cx| s.acquire_query(ty, StoreScope::All, query.clone(), cx));
        let mut this = Self { session: session.clone(), ty: ty.clone(), query, handle, all_forbidden: None };
        this.reconcile(cx);
        this
    }

    pub fn resource_type(&self) -> &ResourceType {
        &self.ty
    }

    /// The store to render. May change after [`TableSource::reconcile`] returns true.
    pub fn store(&self) -> &Entity<ResourceStore> {
        self.handle.store()
    }

    /// The namespace filter to put in `ViewSpec::namespaces`: the session's selection, except
    /// for a namespace-scoped store, which already holds exactly the selected namespaces.
    pub fn namespace_filter(&self, cx: &App) -> Option<Arc<HashSet<Arc<str>>>> {
        let selected = self.session.read(cx).selected_namespaces();
        local_filter(self.ty.namespaced, self.handle.read(cx).scope(), selected).cloned()
    }

    /// Re-evaluates which store to use. Call when the store or the namespace selection changes.
    /// Returns true when the underlying store was swapped (re-observe [`TableSource::store`]).
    pub fn reconcile(&mut self, cx: &mut App) -> bool {
        let store = self.handle.read(cx);
        let current = store.scope().clone();
        if let Some(error) = store.failure() {
            if current == StoreScope::All && needs_namespace_scope(&self.ty, &Scope::All, error) {
                self.all_forbidden = Some(error.clone());
            } else if error.kind == ApiErrorKind::Unsupported && self.query != TableQuery::default() {
                // The server does not understand the narrowing: list everything instead.
                self.query = TableQuery::default();
                self.handle = self.session.update(cx, |s, cx| s.acquire(&self.ty, current, cx));
                return true;
            }
        }
        let wanted = if self.ty.namespaced {
            wanted_scope(self.all_forbidden.is_some(), self.session.read(cx).selected_namespaces().map(|set| &**set))
        } else {
            StoreScope::All
        };
        if wanted == current {
            return false;
        }
        let query = self.query.clone();
        self.handle = self.session.update(cx, |s, cx| s.acquire_query(&self.ty, wanted, query, cx));
        true
    }

    /// Restarts the failed watch of the store being shown (see [`ResourceStore::restart`]).
    pub fn retry(&mut self, cx: &mut App) {
        if matches!(self.handle.read(cx).scope(), StoreScope::All) {
            // Find out afresh whether the cluster-wide list is still refused.
            self.all_forbidden = None;
        }
        self.handle.store().update(cx, |store, cx| store.restart(cx));
    }

    /// When the table cannot be shown cluster-wide: what the user should do about it.
    pub fn scope_hint(&self, cx: &App) -> Option<SharedString> {
        self.all_forbidden.as_ref()?;
        let plural = &self.ty.key.plural;
        matches!(self.handle.read(cx).scope(), StoreScope::All).then(|| {
            let selected = self.session.read(cx).selected_namespaces().map_or(0, |set| set.len());
            SharedString::from(if selected > MAX_MERGED_NAMESPACES {
                format!(
                    "You are not allowed to list {plural} across all namespaces. Select at most \
                     {MAX_MERGED_NAMESPACES} namespaces to list it in each of them."
                )
            } else {
                format!(
                    "You are not allowed to list {plural} across all namespaces. Select the namespaces you have \
                     access to (type a name to add one that is not listed) to list it there."
                )
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use kuboid_core::types::{Cell, ColumnDef, ColumnKind, Row};

    use super::*;

    fn row(uid: &str, namespace: &str) -> Row {
        Row {
            uid: uid.into(),
            name: uid.into(),
            namespace: Some(namespace.into()),
            created: None,
            deleting: false,
            cells: vec![Cell::Text(uid.into())].into(),
        }
    }

    fn columns() -> StoreEvent {
        let name = ColumnDef {
            name: "Name".into(),
            kind: ColumnKind::Text,
            format: "name".into(),
            description: "".into(),
            priority: 0,
        };
        StoreEvent::Columns(vec![name].into())
    }

    fn forbidden() -> ApiError {
        ApiError::new(ApiErrorKind::Forbidden, Some(403), "pods is forbidden")
    }

    /// Applies a batch of part `at` the way `ResourceStore::apply` does.
    fn feed(merge: &mut Merge, model: &mut TableModel, at: usize, batch: Vec<StoreEvent>) {
        let batch = merge.translate(at, batch, model);
        model.apply(batch);
    }

    fn uids(model: &TableModel) -> Vec<String> {
        let mut uids: Vec<String> = model.rows().iter().map(|row| row.uid.to_string()).collect();
        uids.sort();
        uids
    }

    fn namespaces(names: &[&str]) -> HashSet<Arc<str>> {
        names.iter().map(|name| Arc::from(*name)).collect()
    }

    /// The regression: with the cluster-wide list forbidden, selecting two namespaces left the
    /// table on the failed store. Now each selected namespace is listed and the rows merged.
    #[test]
    fn a_forbidden_cluster_wide_list_falls_back_to_the_selected_namespaces() {
        let (a, b): (Arc<str>, Arc<str>) = ("team-a".into(), "team-b".into());
        assert_eq!(wanted_scope(false, Some(&namespaces(&["team-a", "team-b"]))), StoreScope::All, "filtered locally");
        assert_eq!(wanted_scope(true, None), StoreScope::All, "nothing selected: the hint is shown");
        assert_eq!(wanted_scope(true, Some(&namespaces(&["team-a"]))), StoreScope::Namespace(a.clone()));
        assert_eq!(
            wanted_scope(true, Some(&namespaces(&["team-b", "team-a"]))),
            StoreScope::Namespaces(vec![a.clone(), b.clone()].into()),
            "sorted, so the same selection finds the same store"
        );
        let many: Vec<String> = (0..=MAX_MERGED_NAMESPACES).map(|n| format!("ns-{n}")).collect();
        let many: HashSet<Arc<str>> = many.iter().map(|name| Arc::from(name.as_str())).collect();
        assert_eq!(wanted_scope(true, Some(&many)), StoreScope::All, "not one watch per namespace without bound");

        assert_eq!(StoreScope::of(&Vec::<Arc<str>>::new()), None);
        assert_eq!(StoreScope::from(Scope::Namespace(a.clone())), StoreScope::Namespace(a.clone()));
        let parts = StoreScope::Namespaces(vec![a.clone(), b.clone()].into()).parts();
        assert_eq!(parts, [Scope::Namespace(a), Scope::Namespace(b)]);
        assert!(
            !StoreScope::All.is_namespaced()
                && StoreScope::of(&[Arc::<str>::from("x")]).is_some_and(|s| s.is_namespaced())
        );
    }

    /// One selection for every view: whatever the type, a pane showing the shared cluster-wide
    /// store filters it locally by the same set, so changing the selection re-lists nothing.
    #[test]
    fn the_global_selection_filters_every_namespaced_store_locally() {
        let selected = namespaces(&["team-a", "team-b"]);
        let merged = StoreScope::of(&selected).unwrap_or(StoreScope::All);
        assert_eq!(local_filter(true, &StoreScope::All, Some(&selected)), Some(&selected));
        assert_eq!(local_filter(true, &StoreScope::All, None::<&HashSet<Arc<str>>>), None, "all namespaces");
        assert_eq!(local_filter(false, &StoreScope::All, Some(&selected)), None, "cluster-scoped: unaffected");
        // The Forbidden fallback lists exactly the selected namespaces: nothing left to filter.
        assert_eq!(local_filter(true, &StoreScope::Namespace("team-a".into()), Some(&selected)), None);
        assert_eq!(local_filter(true, &merged, Some(&selected)), None);
        // And the store a selection maps to never depends on which pane asks.
        assert_eq!(wanted_scope(false, Some(&selected)), StoreScope::All);
        assert_eq!(wanted_scope(true, Some(&selected)), merged);
    }

    /// The selection as the engine applies it: the same `ViewSpec::namespaces` on any table.
    #[test]
    fn a_selection_narrows_a_cluster_wide_model_without_a_re_list() {
        use kuboid_core::model::ViewSpec;
        let mut model = TableModel::new();
        model.apply(vec![
            columns(),
            StoreEvent::ListStarted,
            StoreEvent::Upsert(vec![
                row("a1", "team-a"),
                row("b1", "team-b"),
                row("c1", "team-c"),
                row("a2", "team-a"),
            ]),
            StoreEvent::ListDone,
            StoreEvent::Status(WatchStatus::Live),
        ]);
        let generation = model.generation();
        let count = |selected: Option<HashSet<Arc<str>>>| {
            let scope = StoreScope::All;
            let filter = local_filter(true, &scope, selected.as_ref()).cloned().map(Arc::new);
            model.compute_view(&ViewSpec { namespaces: filter, ..ViewSpec::default() }).len()
        };
        assert_eq!(count(None), 4);
        assert_eq!(count(Some(namespaces(&["team-a"]))), 2);
        assert_eq!(count(Some(namespaces(&["team-a", "team-c"]))), 3);
        assert_eq!(count(Some(namespaces(&["gone"]))), 0);
        assert_eq!(model.generation(), generation, "filtering is a view: the rows were not touched");
    }

    #[test]
    fn merged_namespaces_share_one_model() {
        let scopes = [Scope::Namespace("a".into()), Scope::Namespace("b".into())];
        let (mut merge, mut model) = (Merge::new(&scopes), TableModel::new());

        feed(
            &mut merge,
            &mut model,
            0,
            vec![columns(), StoreEvent::ListStarted, StoreEvent::Upsert(vec![row("a1", "a")])],
        );
        assert!(!model.has_loaded() && uids(&model) == ["a1"], "rows show while the lists are running");
        feed(&mut merge, &mut model, 0, vec![StoreEvent::ListDone, StoreEvent::Status(WatchStatus::Live)]);
        assert!(!model.has_loaded(), "namespace b has not listed yet");
        assert_eq!(*model.status(), WatchStatus::Listing, "one part is still listing");

        let b_list = vec![
            columns(),
            StoreEvent::ListStarted,
            StoreEvent::Upsert(vec![row("b1", "b"), row("b2", "b")]),
            StoreEvent::ListDone,
            StoreEvent::Status(WatchStatus::Live),
        ];
        feed(&mut merge, &mut model, 1, b_list);
        assert!(model.has_loaded());
        assert_eq!(*model.status(), WatchStatus::Live);
        assert_eq!(uids(&model), ["a1", "b1", "b2"], "listing b did not prune a's rows");
        assert_eq!(model.columns().len(), 1);

        // Watch events of either namespace.
        feed(&mut merge, &mut model, 0, vec![StoreEvent::Upsert(vec![row("a2", "a")])]);
        feed(&mut merge, &mut model, 1, vec![StoreEvent::Remove(vec!["b1".into()])]);
        assert_eq!(uids(&model), ["a1", "a2", "b2"]);

        // A re-list of a (after a 410) prunes what is gone from a, and only from a.
        let relist = vec![StoreEvent::ListStarted, StoreEvent::Upsert(vec![row("a2", "a"), row("a3", "a")])];
        feed(&mut merge, &mut model, 0, relist);
        assert_eq!(uids(&model), ["a1", "a2", "a3", "b2"], "stale rows stay until the list is done");
        feed(&mut merge, &mut model, 0, vec![StoreEvent::ListDone]);
        assert_eq!(uids(&model), ["a2", "a3", "b2"]);
    }

    #[test]
    fn a_merged_store_reports_its_worst_part() {
        let scopes = [Scope::Namespace("a".into()), Scope::Namespace("b".into())];
        let (mut merge, mut model) = (Merge::new(&scopes), TableModel::new());
        let retrying = WatchStatus::Retrying { error: forbidden(), attempt: 1, retry_in: Duration::from_secs(1) };
        feed(&mut merge, &mut model, 0, vec![StoreEvent::Status(WatchStatus::Live)]);
        feed(&mut merge, &mut model, 1, vec![StoreEvent::Status(retrying.clone())]);
        assert_eq!(*model.status(), retrying);
        feed(&mut merge, &mut model, 1, vec![StoreEvent::Status(WatchStatus::Failed(forbidden()))]);
        assert_eq!(
            *model.status(),
            WatchStatus::Failed(forbidden()),
            "a namespace that cannot be listed is not hidden"
        );
        feed(&mut merge, &mut model, 1, vec![StoreEvent::Status(WatchStatus::Live)]);
        assert_eq!(*model.status(), WatchStatus::Live);
    }

    /// The regression: every batch was followed by a full recompute 16 ms later however long
    /// the recompute took, so an expensive sort on a churning table saturated the UI thread.
    #[test]
    fn expensive_views_slow_the_pump_down() {
        assert_eq!(pump_delay(None), FRAME);
        assert_eq!(pump_delay(Some(Duration::from_millis(1))), FRAME, "cheap views keep the frame rate");
        assert_eq!(pump_delay(Some(Duration::from_millis(9))), Duration::from_millis(36));
        assert_eq!(pump_delay(Some(Duration::from_millis(63))), Duration::from_millis(252));
        assert_eq!(pump_delay(Some(Duration::from_secs(2))), MAX_PUMP_DELAY, "but the table keeps moving");
        // The recompute never takes more than 1 / (1 + factor) of the time between batches.
        for cost in [5u64, 20, 60, 120] {
            let cost = Duration::from_millis(cost);
            assert!(cost.as_secs_f64() / (cost + pump_delay(Some(cost))).as_secs_f64() <= 0.2 + 1e-9);
        }
    }
}
