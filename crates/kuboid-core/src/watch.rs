//! The list+watch engine behind every live table.
//!
//! One tokio task per [`TableWatch`]:
//!
//! 1. **LIST** the collection as a server-side Table, 500 rows per page, handing each page to the
//!    consumer as soon as it is decoded (`ListStarted`, `Columns`, `Upsert`…, `ListDone`).
//! 2. **WATCH** from the list's resource version, also as Table. kube's typed watcher cannot
//!    carry the Table `Accept` header, so the newline-delimited stream is split and decoded here.
//!    Events are coalesced per uid and flushed at most every [`FLUSH_INTERVAL`]; while the
//!    consumer is busy the bounded channel stays full and the engine simply keeps coalescing,
//!    so memory is bounded by the number of distinct objects and the latest state is never lost.
//! 3. A stream that ends (server timeout, dropped connection) is resumed from the last seen
//!    resource version without re-listing. `410 Gone` re-lists. Transient failures back off
//!    exponentially with jitter; permanent ones (`401/403/404/405`) end the watch with
//!    [`WatchStatus::Failed`].

use std::hash::{BuildHasher, Hasher};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use indexmap::IndexMap;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::session::{ActiveGuard, ByteStream, Core, Session, Task, WatchGauge, closed_error};
use crate::table::{TABLE_ACCEPT, TableDecoder, WatchEvent};
use crate::types::{
    ApiError, ApiErrorKind, ColumnDef, ResourceType, Row, Scope, StoreEvent, TableQuery, TypeKey, WatchStatus,
};

/// Rows in the first LIST page: small, so the first rows paint quickly.
const PAGE_SIZE: u32 = 500;
/// Rows in every later page. Pages are fetched one after another, so on a high-latency link the
/// round trips dominate a big list (measured: ~400 ms per page against a remote cluster);
/// larger follow-up pages cut the time to a complete list several-fold.
const FOLLOW_PAGE_SIZE: u32 = 2500;
/// Watch events are delivered at most this often.
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);
/// Batches the consumer may lag behind before the engine starts holding events back.
const CHANNEL_CAPACITY: usize = 16;
/// Server-side watch timeout (plus up to [`WATCH_TIMEOUT_SPREAD_SECS`] so watches do not all
/// reconnect in the same instant).
const WATCH_TIMEOUT_SECS: u64 = 285;
const WATCH_TIMEOUT_SPREAD_SECS: u64 = 30;
/// How long past the server-side timeout a silent stream is presumed dead (half-open TCP).
const IDLE_GRACE: Duration = Duration::from_secs(30);
/// A stream that stayed up this long proves the connection healthy and resets the backoff.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// Re-list interval for types that support `list` but not `watch`.
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// A watch opened without a resource version cannot be resumed (see [`Engine::watch`]): when
/// such a stream ends the collection is listed again, but no more often than this.
const UNVERSIONED_RELIST_INTERVAL: Duration = Duration::from_secs(5);
/// Longest watch line accepted. One line is one object (or one Table row), which etcd caps at
/// a few MiB; a stream that sends this much without a newline is not a watch stream.
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// A stream that ends (or is refused as expired) this soon after opening is not retried at
/// once, so a misbehaving server cannot turn the watch into a hot loop.
pub(crate) const QUICK_END: Duration = Duration::from_secs(1);

const BACKOFF_BASE: Duration = Duration::from_millis(500);
const BACKOFF_CAP: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------------------------
// Public handle
// ---------------------------------------------------------------------------------------------

/// A live table: receives coalesced [`StoreEvent`] batches. Dropping it stops the watch.
pub struct TableWatch {
    rx: mpsc::Receiver<Vec<StoreEvent>>,
    ty: ResourceType,
    scope: Scope,
    _task: Option<Task<()>>,
}

impl TableWatch {
    /// Next batch; `None` once the watch has ended (after `WatchStatus::Failed`, or because the
    /// session was closed). Awaitable from any executor.
    pub async fn next_batch(&mut self) -> Option<Vec<StoreEvent>> {
        self.rx.recv().await
    }

    /// A batch that is already waiting, without blocking.
    pub fn try_next_batch(&mut self) -> Option<Vec<StoreEvent>> {
        self.rx.try_recv().ok()
    }

    /// Everything that is already waiting, in order, as one batch (empty when nothing is).
    pub fn drain(&mut self) -> Vec<StoreEvent> {
        let mut events = Vec::new();
        while let Ok(batch) = self.rx.try_recv() {
            events.extend(batch);
        }
        events
    }

    /// True once the engine has stopped and every batch has been taken.
    pub fn is_finished(&self) -> bool {
        self.rx.is_closed() && self.rx.is_empty()
    }

    pub fn resource_type(&self) -> &ResourceType {
        &self.ty
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }
}

impl Session {
    /// Starts a live table of `ty`. Never fails synchronously: problems arrive as
    /// `StoreEvent::Status`. For cluster-scoped types `scope` is ignored.
    pub fn watch_table(&self, ty: &ResourceType, scope: Scope, query: TableQuery) -> TableWatch {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let engine = Engine::new(self.core().clone(), ty.clone(), scope.clone(), query, tx.clone());
        let task = self.spawn(engine.run());
        if task.is_none() {
            // Capacity is free on a fresh channel; a closed session reports itself and ends.
            let _ = tx.try_send(vec![StoreEvent::Status(WatchStatus::Failed(closed_error()))]);
        }
        TableWatch { rx, ty: ty.clone(), scope, _task: task }
    }
}

/// True when `error` is the API server refusing a cluster-wide list of a namespaced type, i.e.
/// when retrying the watch with `Scope::Namespace` may succeed (namespace-restricted RBAC).
pub fn needs_namespace_scope(ty: &ResourceType, scope: &Scope, error: &ApiError) -> bool {
    ty.namespaced && *scope == Scope::All && error.kind == ApiErrorKind::Forbidden
}

// ---------------------------------------------------------------------------------------------
// URLs
// ---------------------------------------------------------------------------------------------

/// Percent-encodes a query value (everything but RFC 3986 unreserved characters).
pub(crate) fn encode_query(value: &str, out: &mut String) {
    crate::types::percent_encode(value, out);
}

pub(crate) fn push_param(url: &mut String, name: &str, value: &str) {
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(name);
    url.push('=');
    encode_query(value, url);
}

fn collection_url(key: &TypeKey, namespaced: bool, scope: &Scope, query: &TableQuery, include_object: &str) -> String {
    let namespace = match scope {
        Scope::Namespace(ns) if namespaced => Some(&**ns),
        _ => None,
    };
    let mut url = key.url_path(namespace);
    push_param(&mut url, "includeObject", include_object);
    if let Some(selector) = query.label_selector.as_deref().filter(|s| !s.is_empty()) {
        push_param(&mut url, "labelSelector", selector);
    }
    if let Some(selector) = query.field_selector.as_deref().filter(|s| !s.is_empty()) {
        push_param(&mut url, "fieldSelector", selector);
    }
    url
}

pub(crate) fn list_url(base: &str, continue_token: Option<&str>) -> String {
    let mut url = base.to_owned();
    let limit = if continue_token.is_some() { FOLLOW_PAGE_SIZE } else { PAGE_SIZE };
    push_param(&mut url, "limit", &limit.to_string());
    if let Some(token) = continue_token {
        push_param(&mut url, "continue", token);
    }
    url
}

pub(crate) fn watch_url(base: &str, resource_version: Option<&str>, timeout_secs: u64) -> String {
    let mut url = base.to_owned();
    push_param(&mut url, "watch", "true");
    push_param(&mut url, "allowWatchBookmarks", "true");
    push_param(&mut url, "timeoutSeconds", &timeout_secs.to_string());
    if let Some(version) = resource_version {
        push_param(&mut url, "resourceVersion", version);
    }
    url
}

/// Events are tiny and their interesting timestamps live outside `metadata`, so their tables
/// are requested with the full object attached.
fn is_event_type(key: &TypeKey) -> bool {
    &*key.plural == "events" && matches!(&*key.group, "" | "events.k8s.io")
}

// ---------------------------------------------------------------------------------------------
// Small shared pieces (also used by the single-object watch)
// ---------------------------------------------------------------------------------------------

/// A value in `[0, 1)` from the std hasher's per-instance random keys: enough for jitter
/// without pulling in an RNG crate.
fn random_unit() -> f64 {
    let bits = std::collections::hash_map::RandomState::new().build_hasher().finish();
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

pub(crate) fn watch_timeout_secs() -> u64 {
    WATCH_TIMEOUT_SECS + (random_unit() * WATCH_TIMEOUT_SPREAD_SECS as f64) as u64
}

pub(crate) fn idle_limit(timeout_secs: u64) -> Duration {
    Duration::from_secs(timeout_secs) + IDLE_GRACE
}

/// Exponential backoff with jitter: 0.5s, 1s, 2s … capped at 30s, each scaled by `[0.5, 1)`.
#[derive(Default)]
pub(crate) struct Backoff {
    attempt: u32,
}

impl Backoff {
    /// Registers a failure; returns the attempt number (1-based) and how long to wait.
    pub(crate) fn next(&mut self) -> (u32, Duration) {
        self.attempt = self.attempt.saturating_add(1);
        (self.attempt, Self::delay(self.attempt, random_unit()))
    }

    fn delay(attempt: u32, unit: f64) -> Duration {
        let exponent = attempt.saturating_sub(1).min(16);
        let full = BACKOFF_BASE.saturating_mul(1 << exponent).min(BACKOFF_CAP);
        full.mul_f64(0.5 + unit.clamp(0.0, 1.0) / 2.0)
    }

    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
    }

    /// Resets when a stream opened at `opened` stayed up long enough to count as healthy.
    pub(crate) fn reset_if_healthy(&mut self, opened: Instant) {
        if opened.elapsed() >= HEALTHY_AFTER {
            self.reset();
        }
    }
}

/// Splits a chunked byte stream into newline-terminated lines without copying lines that
/// arrive whole inside one chunk.
pub(crate) struct LineBuffer {
    partial: Vec<u8>,
    /// Most bytes of an unfinished line that are kept.
    limit: usize,
}

impl Default for LineBuffer {
    fn default() -> Self {
        Self::with_limit(MAX_LINE_BYTES)
    }
}

/// A stream sent more than the line limit without a newline; it has to be abandoned.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LineTooLong;

impl LineTooLong {
    pub(crate) fn into_error(self) -> ApiError {
        ApiError::new(
            ApiErrorKind::Decode,
            None,
            format!("the watch stream sent more than {} MiB without a line break", MAX_LINE_BYTES / (1024 * 1024)),
        )
    }
}

impl LineBuffer {
    pub(crate) fn with_limit(limit: usize) -> Self {
        Self { partial: Vec::new(), limit }
    }

    /// Feeds one chunk, calling `on_line` for every complete, non-blank line (without its
    /// terminator). Stops early when the callback breaks; the rest of the chunk is discarded.
    ///
    /// `Err` when the unfinished line would outgrow the limit: a 2xx body that is not
    /// newline-delimited (a proxy's error page, a misbehaving aggregated API) must not be
    /// buffered without bound. What was buffered is dropped.
    pub(crate) fn feed<B>(
        &mut self,
        mut chunk: &[u8],
        mut on_line: impl FnMut(&[u8]) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>, LineTooLong> {
        while let Some(newline) = chunk.iter().position(|b| *b == b'\n') {
            let (head, tail) = chunk.split_at(newline);
            chunk = &tail[1..];
            let flow = if self.partial.is_empty() {
                Self::emit(head, &mut on_line)
            } else {
                self.partial.extend_from_slice(head);
                let flow = Self::emit(&self.partial, &mut on_line);
                self.partial.clear();
                flow
            };
            if flow.is_break() {
                return Ok(flow);
            }
        }
        if self.partial.len().saturating_add(chunk.len()) > self.limit {
            self.partial = Vec::new();
            return Err(LineTooLong);
        }
        self.partial.extend_from_slice(chunk);
        Ok(ControlFlow::Continue(()))
    }

    fn emit<B>(line: &[u8], on_line: &mut impl FnMut(&[u8]) -> ControlFlow<B>) -> ControlFlow<B> {
        let line = line.trim_ascii();
        if line.is_empty() { ControlFlow::Continue(()) } else { on_line(line) }
    }
}

// ---------------------------------------------------------------------------------------------
// Coalescer
// ---------------------------------------------------------------------------------------------

enum Pending {
    /// `fresh`: the object was created inside this window, so the consumer has never seen it.
    Upsert {
        row: Row,
        fresh: bool,
    },
    Remove,
}

/// Collapses a burst of watch events into the minimal batch that leaves the consumer's store
/// in the same final state: the latest row per uid, and a removal only for objects the
/// consumer actually knows.
#[derive(Default)]
pub(crate) struct Coalescer {
    pending: IndexMap<Arc<str>, Pending>,
}

impl Coalescer {
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    /// An object the consumer has never seen. Not for the `ADDED` events of a watch opened
    /// without a resource version: those replay objects the consumer already holds from the
    /// list, and must go through [`Coalescer::modified`] so that a following `DELETED` is not
    /// cancelled against them.
    pub(crate) fn added(&mut self, row: Row) {
        self.upsert(row, true);
    }

    pub(crate) fn modified(&mut self, row: Row) {
        self.upsert(row, false);
    }

    fn upsert(&mut self, row: Row, added: bool) {
        // Freshness is decided by the first event of the window: a removal followed by a
        // re-add (synthetic uids can be reused) must still replace the consumer's old row.
        let fresh = match self.pending.get(&row.uid) {
            Some(Pending::Upsert { fresh, .. }) => *fresh,
            Some(Pending::Remove) => false,
            None => added,
        };
        self.pending.insert(row.uid.clone(), Pending::Upsert { row, fresh });
    }

    pub(crate) fn deleted(&mut self, uid: Arc<str>) {
        match self.pending.get(&uid) {
            // Created and deleted within one window: the consumer never needs to hear of it.
            Some(Pending::Upsert { fresh: true, .. }) => {
                self.pending.swap_remove(&uid);
            }
            _ => {
                self.pending.insert(uid, Pending::Remove);
            }
        }
    }

    /// Takes the pending changes as events. A uid appears in at most one of the two events, so
    /// their relative order cannot matter.
    pub(crate) fn drain(&mut self) -> Vec<StoreEvent> {
        let mut removed = Vec::new();
        let mut upserted = Vec::new();
        for (uid, pending) in self.pending.drain(..) {
            match pending {
                Pending::Upsert { row, .. } => upserted.push(row),
                Pending::Remove => removed.push(uid),
            }
        }
        let mut events = Vec::with_capacity(2);
        if !removed.is_empty() {
            events.push(StoreEvent::Remove(removed));
        }
        if !upserted.is_empty() {
            events.push(StoreEvent::Upsert(upserted));
        }
        events
    }
}

// ---------------------------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------------------------

/// The consumer dropped its [`TableWatch`].
struct ConsumerGone;

enum ListError {
    Gone(ConsumerGone),
    /// The layout changed between pages, or the continue token expired: start over.
    Restart(ApiError),
    Api(ApiError),
}

impl From<ConsumerGone> for ListError {
    fn from(gone: ConsumerGone) -> Self {
        ListError::Gone(gone)
    }
}

/// Why one watch stream stopped being read.
enum StreamEnd {
    /// Server timeout or dropped connection: resume from the last resource version.
    Ended,
    /// `410 Gone` or a changed column layout: the store must be rebuilt.
    Relist,
    /// An undecodable line: resuming would skip an event, so back off and re-list.
    Corrupt(ApiError),
    /// The server answers this watch with something other than what the list promised (plain
    /// objects after a Table list): stop watching and keep the table fresh by re-listing.
    Unwatchable(ApiError),
    Error(ApiError),
    ConsumerGone,
}

struct Engine {
    core: Arc<Core>,
    ty: ResourceType,
    /// Collection URL with the constant query parameters.
    base_url: String,
    tx: mpsc::Sender<Vec<StoreEvent>>,
    decoder: TableDecoder,
    coalescer: Coalescer,
    backoff: Backoff,
    /// The layout last announced to the consumer.
    announced: Option<Arc<[ColumnDef]>>,
    listed_once: bool,
    /// Whether the last reported status was `Live`.
    live: bool,
    /// Consecutive re-lists forced right after a watch opened (drives their backoff).
    quick_relists: u32,
    /// False for types without the `watch` verb, and once the server proved unable to serve
    /// this watch: the table is then kept fresh by re-listing every [`POLL_INTERVAL`].
    watchable: bool,
}

impl Engine {
    fn new(
        core: Arc<Core>,
        ty: ResourceType,
        scope: Scope,
        query: TableQuery,
        tx: mpsc::Sender<Vec<StoreEvent>>,
    ) -> Self {
        let events = is_event_type(&ty.key);
        let base_url =
            collection_url(&ty.key, ty.namespaced, &scope, &query, if events { "Object" } else { "Metadata" });
        // Discovery leaves `verbs` empty only for hand-built types; assume those can watch.
        let watchable = ty.verbs.is_empty() || ty.supports("watch");
        Engine {
            core,
            ty,
            base_url,
            tx,
            decoder: TableDecoder::for_query(&query, events),
            coalescer: Coalescer::default(),
            backoff: Backoff::default(),
            announced: None,
            listed_once: false,
            live: false,
            quick_relists: 0,
            watchable,
        }
    }

    async fn run(mut self) {
        let _active = ActiveGuard::new(&self.core, WatchGauge::Table);
        // Err = the consumer is gone or the watch failed for good; either way the task ends.
        let _: Result<(), ConsumerGone> = async {
            loop {
                let Some(resource_version) = self.list().await? else { return Ok(()) };
                if self.watchable {
                    if !self.watch(resource_version).await? {
                        return Ok(());
                    }
                } else {
                    // Polling has no stream to prove the connection healthy; a list does.
                    self.backoff.reset();
                    self.status(WatchStatus::Live).await?;
                    self.sleep(POLL_INTERVAL).await?;
                }
            }
        }
        .await;
    }

    async fn send(&self, batch: Vec<StoreEvent>) -> Result<(), ConsumerGone> {
        self.tx.send(batch).await.map_err(|_| ConsumerGone)
    }

    /// Reports a state transition (a stream resuming while already `Live` is not one).
    async fn status(&mut self, status: WatchStatus) -> Result<(), ConsumerGone> {
        let live = status == WatchStatus::Live;
        if live && self.live {
            return Ok(());
        }
        self.live = live;
        self.send(vec![StoreEvent::Status(status)]).await
    }

    /// Sleeps, returning early with `Err` when the consumer goes away.
    async fn sleep(&self, duration: Duration) -> Result<(), ConsumerGone> {
        tokio::select! {
            _ = tokio::time::sleep(duration) => Ok(()),
            _ = self.tx.closed() => Err(ConsumerGone),
        }
    }

    /// Reports a failure. `Ok(true)`: waited out the backoff, try again. `Ok(false)`: permanent,
    /// `Failed` was sent and the watch is over.
    async fn retry_or_fail(&mut self, error: ApiError, transient: bool) -> Result<bool, ConsumerGone> {
        if !transient {
            self.status(WatchStatus::Failed(error)).await?;
            return Ok(false);
        }
        let (attempt, retry_in) = self.backoff.next();
        tracing::debug!(resource = %self.ty.key, %error, attempt, ?retry_in, "watch retrying");
        self.status(WatchStatus::Retrying { error, attempt, retry_in }).await?;
        self.sleep(retry_in).await?;
        Ok(true)
    }

    /// Lists until it succeeds. Returns the resource version to watch from (`Some(None)` when
    /// the server did not supply one), or `None` when the watch failed permanently.
    ///
    /// A successful list deliberately does *not* reset the backoff. Lists are also what a
    /// broken watch stream falls back to (an undecodable line, an over-long line), and a
    /// failure that repeats on every stream would otherwise cost a full paged LIST every few
    /// hundred milliseconds, forever. Only a stream that stayed up resets it
    /// ([`Backoff::reset_if_healthy`]).
    async fn list(&mut self) -> Result<Option<Option<String>>, ConsumerGone> {
        loop {
            self.status(WatchStatus::Listing).await?;
            // Whatever was pending is superseded by the list (ListDone prunes what it missed).
            self.coalescer.clear();
            if self.listed_once {
                self.core.stats.relists.fetch_add(1, Ordering::Relaxed);
            }
            self.listed_once = true;
            let (error, transient) = match self.list_once().await {
                Ok(resource_version) => return Ok(Some(resource_version)),
                Err(ListError::Gone(gone)) => return Err(gone),
                Err(ListError::Restart(error)) => (error, true),
                Err(ListError::Api(error)) => {
                    let transient = error.retryable();
                    (error, transient)
                }
            };
            if !self.retry_or_fail(error, transient).await? {
                return Ok(None);
            }
        }
    }

    /// One complete paged LIST, streamed to the consumer page by page.
    async fn list_once(&mut self) -> Result<Option<String>, ListError> {
        let mut continue_token: Option<String> = None;
        let mut resource_version = None;
        let mut first_page = true;
        loop {
            let url = list_url(&self.base_url, continue_token.as_deref());
            let body = self.core.get(&url, TABLE_ACCEPT).await.map_err(|e| match e.kind {
                // The continue token outlived the server's compaction window.
                ApiErrorKind::Gone => ListError::Restart(e),
                _ => ListError::Api(e),
            })?;
            let page = self.decoder.decode_list(&body).map_err(ListError::Api)?;
            drop(body);
            let mut batch = Vec::with_capacity(3);
            if first_page {
                let columns = self.decoder.columns();
                if columns != self.announced {
                    if let Some(columns) = &columns {
                        batch.push(StoreEvent::Columns(columns.clone()));
                    }
                    self.announced = columns;
                }
                batch.push(StoreEvent::ListStarted);
            } else if page.columns.is_some() {
                return Err(ListError::Restart(ApiError::new(
                    ApiErrorKind::Other,
                    None,
                    "the table layout changed while listing",
                )));
            }
            first_page = false;
            if !page.rows.is_empty() {
                batch.push(StoreEvent::Upsert(page.rows));
            }
            if page.resource_version.is_some() {
                resource_version = page.resource_version;
            }
            continue_token = page.continue_token;
            if continue_token.is_none() {
                batch.push(StoreEvent::ListDone);
            }
            self.send(batch).await?;
            if continue_token.is_none() {
                return Ok(resource_version);
            }
        }
    }

    /// Watches until a re-list is needed (`Ok(true)`) or the watch failed for good (`Ok(false)`).
    ///
    /// A server whose list carried no resource version gets a watch without one, which the
    /// server starts by replaying every existing object as `ADDED`. Such a stream cannot be
    /// resumed: a reconnect replays again but says nothing about what was deleted in between.
    /// So its `ADDED` events are treated as updates of rows the consumer already has, and when
    /// it ends without having supplied a version the collection is listed again (which prunes).
    async fn watch(&mut self, mut resource_version: Option<String>) -> Result<bool, ConsumerGone> {
        loop {
            let timeout_secs = watch_timeout_secs();
            let url = watch_url(&self.base_url, resource_version.as_deref(), timeout_secs);
            let replay = resource_version.is_none();
            let opened = Instant::now();
            let end = match self.core.open_stream(&url, TABLE_ACCEPT).await {
                Ok(mut stream) => {
                    self.status(WatchStatus::Live).await?;
                    let end = self.pump(&mut stream, &mut resource_version, replay, idle_limit(timeout_secs)).await;
                    drop(stream);
                    end
                }
                Err(error) if error.kind == ApiErrorKind::Gone => StreamEnd::Relist,
                Err(error) => StreamEnd::Error(error),
            };
            self.backoff.reset_if_healthy(opened);
            if matches!(end, StreamEnd::Ended | StreamEnd::Error(_)) && !self.coalescer.is_empty() {
                // The store lives on across the reconnect, so nothing pending may be dropped.
                let batch = self.coalescer.drain();
                self.send(batch).await?;
            }
            match end {
                StreamEnd::ConsumerGone => return Err(ConsumerGone),
                StreamEnd::Relist => {
                    // A server that calls even a fresh list's version expired would otherwise
                    // be re-listed in a tight loop.
                    if opened.elapsed() < QUICK_END {
                        self.quick_relists = self.quick_relists.saturating_add(1);
                        self.sleep(Backoff::delay(self.quick_relists, random_unit())).await?;
                    } else {
                        self.quick_relists = 0;
                    }
                    return Ok(true);
                }
                StreamEnd::Corrupt(error) => {
                    self.core.count_error();
                    self.retry_or_fail(error, true).await?;
                    return Ok(true);
                }
                StreamEnd::Unwatchable(error) => {
                    self.core.count_error();
                    tracing::warn!(resource = %self.ty.key, %error, "watch unusable; polling instead");
                    self.watchable = false;
                    return Ok(true);
                }
                StreamEnd::Error(error) => {
                    let transient = error.retryable();
                    if !self.retry_or_fail(error, transient).await? {
                        return Ok(false);
                    }
                }
                // A stream that closes right after opening must not turn into a hot loop.
                StreamEnd::Ended if opened.elapsed() < QUICK_END => {
                    let (_, delay) = self.backoff.next();
                    self.sleep(delay).await?;
                }
                StreamEnd::Ended => {}
            }
            if resource_version.is_none() {
                // Nothing to resume from: whatever was deleted while no stream was open would
                // never be reported. List again instead, at a bounded rate.
                self.sleep(UNVERSIONED_RELIST_INTERVAL.saturating_sub(opened.elapsed())).await?;
                return Ok(true);
            }
        }
    }

    /// Reads one watch stream, coalescing events and flushing them on a timer.
    async fn pump(
        &mut self,
        stream: &mut ByteStream,
        resource_version: &mut Option<String>,
        replay: bool,
        idle: Duration,
    ) -> StreamEnd {
        let Engine { core, tx, decoder, coalescer, .. } = self;
        let mut lines = LineBuffer::default();
        // Set when the first event of a window arrives; the window is flushed once it passes
        // *and* the consumer has room, so a slow consumer just makes windows longer.
        let mut flush_at: Option<Instant> = None;
        loop {
            let flush = async {
                match flush_at {
                    Some(deadline) => {
                        tokio::time::sleep_until(deadline).await;
                        tx.reserve().await
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                permit = flush => match permit {
                    Ok(permit) => {
                        permit.send(coalescer.drain());
                        flush_at = None;
                    }
                    Err(_) => return StreamEnd::ConsumerGone,
                },
                _ = tx.closed() => return StreamEnd::ConsumerGone,
                chunk = tokio::time::timeout(idle, stream.chunk()) => {
                    let chunk = match chunk {
                        Ok(Ok(Some(chunk))) => chunk,
                        // Silence past the server's own timeout: treat like a dropped connection.
                        Ok(Ok(None)) | Err(_) => return StreamEnd::Ended,
                        Ok(Err(error)) => return StreamEnd::Error(error),
                    };
                    let flow = lines.feed(&chunk, |line| {
                        core.stats.watch_events.fetch_add(1, Ordering::Relaxed);
                        let decoded = match decoder.decode_watch_line(line) {
                            Ok(decoded) => decoded,
                            Err(error) if error.kind == ApiErrorKind::Unsupported => {
                                return ControlFlow::Break(StreamEnd::Unwatchable(error));
                            }
                            Err(error) => return ControlFlow::Break(StreamEnd::Corrupt(error)),
                        };
                        if decoded.columns.is_some() {
                            return ControlFlow::Break(StreamEnd::Relist);
                        }
                        if decoded.resource_version.is_some() {
                            *resource_version = decoded.resource_version;
                        }
                        match decoded.event {
                            // Replayed objects are already in the consumer's store.
                            WatchEvent::Added(rows) if replay => {
                                rows.into_iter().for_each(|row| coalescer.modified(row));
                            }
                            WatchEvent::Added(rows) => rows.into_iter().for_each(|row| coalescer.added(row)),
                            WatchEvent::Modified(rows) => rows.into_iter().for_each(|row| coalescer.modified(row)),
                            WatchEvent::Deleted(uids) => uids.into_iter().for_each(|uid| coalescer.deleted(uid)),
                            WatchEvent::Bookmark => {}
                            WatchEvent::Error(error) if error.kind == ApiErrorKind::Gone => {
                                return ControlFlow::Break(StreamEnd::Relist);
                            }
                            WatchEvent::Error(error) => return ControlFlow::Break(StreamEnd::Error(error)),
                        }
                        ControlFlow::Continue(())
                    });
                    match flow {
                        Ok(ControlFlow::Continue(())) => {}
                        Ok(ControlFlow::Break(end)) => return end,
                        Err(too_long) => return StreamEnd::Corrupt(too_long.into_error()),
                    }
                    if flush_at.is_none() && !coalescer.is_empty() {
                        flush_at = Some(Instant::now() + FLUSH_INTERVAL);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Cell;

    fn row(uid: &str, status: &str) -> Row {
        Row {
            uid: uid.into(),
            name: uid.into(),
            namespace: None,
            created: None,
            deleting: false,
            cells: Box::new([Cell::Text(status.into())]),
        }
    }

    fn upserts(events: &[StoreEvent]) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|e| match e {
                StoreEvent::Upsert(rows) => Some(rows),
                _ => None,
            })
            .flatten()
            .map(|r| (r.uid.to_string(), r.cells[0].as_text().unwrap_or_default().to_owned()))
            .collect()
    }

    fn removes(events: &[StoreEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                StoreEvent::Remove(uids) => Some(uids),
                _ => None,
            })
            .flatten()
            .map(|uid| uid.to_string())
            .collect()
    }

    #[test]
    fn coalescer_keeps_latest_state_per_uid() {
        let mut c = Coalescer::default();
        assert!(c.is_empty());
        assert!(c.drain().is_empty());
        c.modified(row("a", "Pending"));
        c.added(row("b", "Pending"));
        c.modified(row("a", "Running"));
        c.modified(row("a", "Succeeded"));
        let events = c.drain();
        assert_eq!(events.len(), 1, "one Upsert event");
        assert_eq!(
            upserts(&events),
            [("a".to_owned(), "Succeeded".to_owned()), ("b".to_owned(), "Pending".to_owned())]
        );
        assert!(c.is_empty());
    }

    #[test]
    fn coalescer_cancels_add_then_delete_but_keeps_real_removals() {
        let mut c = Coalescer::default();
        // Created and deleted inside the window: nothing to tell the consumer.
        c.added(row("fresh", "Pending"));
        c.modified(row("fresh", "Running"));
        c.deleted("fresh".into());
        // Known to the consumer (only modified in this window), then deleted: must be removed.
        c.modified(row("known", "Running"));
        c.deleted("known".into());
        // Deleted without any prior event in the window.
        c.deleted("old".into());
        c.deleted("old".into());
        let events = c.drain();
        assert!(upserts(&events).is_empty());
        assert_eq!(removes(&events), ["known", "old"]);
    }

    #[test]
    fn coalescer_orders_remove_and_upsert_of_the_same_uid() {
        let mut c = Coalescer::default();
        // Delete then re-add under the same (synthetic) uid: final state is "present", and it
        // must replace the consumer's old row rather than vanish.
        c.deleted("ns/name".into());
        c.added(row("ns/name", "new"));
        let events = c.drain();
        assert!(removes(&events).is_empty());
        assert_eq!(upserts(&events), [("ns/name".to_owned(), "new".to_owned())]);

        // ...and if that re-added object is deleted again in the same window, the consumer's
        // original row still has to go.
        c.deleted("ns/name".into());
        c.added(row("ns/name", "new"));
        c.deleted("ns/name".into());
        let events = c.drain();
        assert!(upserts(&events).is_empty());
        assert_eq!(removes(&events), ["ns/name"]);

        // Upsert then delete then add: present, not fresh.
        c.modified(row("x", "1"));
        c.deleted("x".into());
        c.added(row("x", "2"));
        c.deleted("y".into());
        let events = c.drain();
        assert_eq!(upserts(&events), [("x".to_owned(), "2".to_owned())]);
        assert_eq!(removes(&events), ["y"]);
        // Removals come first, and no uid is in both events.
        assert!(matches!(events[0], StoreEvent::Remove(_)));
    }

    #[test]
    fn coalescer_clear_drops_everything() {
        let mut c = Coalescer::default();
        c.added(row("a", "x"));
        c.deleted("b".into());
        c.clear();
        assert!(c.is_empty() && c.drain().is_empty());
    }

    fn feed_all(buffer: &mut LineBuffer, chunks: &[&[u8]]) -> Vec<String> {
        let mut lines = Vec::new();
        for chunk in chunks {
            let flow: Result<ControlFlow<()>, LineTooLong> = buffer.feed(chunk, |line| {
                lines.push(String::from_utf8_lossy(line).into_owned());
                ControlFlow::Continue(())
            });
            assert_eq!(flow, Ok(ControlFlow::Continue(())));
        }
        lines
    }

    #[test]
    fn line_buffer_reassembles_lines_across_chunks() {
        let mut buffer = LineBuffer::default();
        let lines =
            feed_all(&mut buffer, &[b"{\"a\":1}\n{\"b\"", b":2}", b"\n\n\r\n{\"c\":3}\r\n{\"d\"", b"", b":4}\n"]);
        assert_eq!(lines, ["{\"a\":1}", "{\"b\":2}", "{\"c\":3}", "{\"d\":4}"]);
        // A trailing fragment stays buffered until its newline arrives.
        assert!(feed_all(&mut buffer, &[b"{\"e\""]).is_empty());
        assert_eq!(feed_all(&mut buffer, &[b":5}\n"]), ["{\"e\":5}"]);
        // One byte at a time.
        let bytes = b"{\"x\":\"y\"}\n{\"z\":0}\n";
        let chunks: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(feed_all(&mut buffer, &chunks), ["{\"x\":\"y\"}", "{\"z\":0}"]);
    }

    #[test]
    fn line_buffer_stops_when_asked() {
        let mut buffer = LineBuffer::default();
        let mut seen = 0;
        let flow = buffer.feed(b"1\n2\n3\n", |line| {
            seen += 1;
            if line == b"2" { ControlFlow::Break("stop") } else { ControlFlow::Continue(()) }
        });
        assert_eq!((flow, seen), (Ok(ControlFlow::Break("stop")), 2));
    }

    #[test]
    fn line_buffer_refuses_endless_lines() {
        let mut buffer = LineBuffer::with_limit(16);
        // Complete lines may be of any length, and so may the chunks they arrive in.
        let long = [b"0123456789abcdefghijklmnopqrstuvwxyz\n".as_slice(), b"x\n"].concat();
        assert_eq!(feed_all(&mut buffer, &[&long]), ["0123456789abcdefghijklmnopqrstuvwxyz", "x"]);
        // An unfinished line is kept up to the limit...
        assert!(feed_all(&mut buffer, &[b"01234567", b"89abcdef"]).is_empty());
        assert_eq!(feed_all(&mut buffer, &[b"\n"]), ["0123456789abcdef"]);
        // ...and a stream that never sends a newline is given up on rather than buffered.
        let mut fed = 0usize;
        let overflow = loop {
            let flow: Result<ControlFlow<()>, LineTooLong> =
                buffer.feed(b"<html>", |_| panic!("no line is ever complete"));
            fed += 6;
            match flow {
                Ok(_) => assert!(fed <= 16, "kept {fed} bytes of a newline-less stream"),
                Err(error) => break error,
            }
        };
        assert_eq!(overflow, LineTooLong);
        assert!(buffer.partial.is_empty() && buffer.partial.capacity() == 0, "the buffered bytes are released");
        assert_eq!(overflow.into_error().kind, ApiErrorKind::Decode);
        // One oversized chunk without a newline is refused outright.
        let flow: Result<ControlFlow<()>, LineTooLong> = buffer.feed(&[b'a'; 64], |_| ControlFlow::Continue(()));
        assert_eq!(flow, Err(LineTooLong));
        // The default limit is the documented one.
        assert_eq!(LineBuffer::default().limit, MAX_LINE_BYTES);
    }

    #[test]
    fn backoff_grows_caps_and_resets() {
        let full = |attempt| Backoff::delay(attempt, 1.0);
        assert_eq!(full(1), Duration::from_millis(500));
        assert_eq!(full(2), Duration::from_secs(1));
        assert_eq!(full(5), Duration::from_secs(8));
        assert_eq!(full(7), BACKOFF_CAP);
        assert_eq!(full(u32::MAX), BACKOFF_CAP);
        assert_eq!(Backoff::delay(3, 0.0), Duration::from_secs(1), "jitter halves at most");

        let mut backoff = Backoff::default();
        let (first, delay) = backoff.next();
        assert_eq!(first, 1);
        assert!(delay >= Duration::from_millis(250) && delay <= Duration::from_millis(500), "{delay:?}");
        for _ in 0..40 {
            let (_, delay) = backoff.next();
            assert!(delay <= BACKOFF_CAP);
        }
        assert_eq!(backoff.next().0, 42);
        backoff.reset();
        assert_eq!(backoff.next().0, 1);
        let unit = random_unit();
        assert!((0.0..1.0).contains(&unit));
    }

    fn ty(group: &str, plural: &str, namespaced: bool) -> ResourceType {
        ResourceType {
            key: TypeKey::new(group, "v1", plural),
            kind: "Kind".into(),
            namespaced,
            verbs: vec!["list".into(), "watch".into()],
            short_names: Vec::new(),
            categories: Vec::new(),
        }
    }

    #[test]
    fn urls() {
        let pods = ty("", "pods", true);
        let base = collection_url(&pods.key, true, &Scope::All, &TableQuery::default(), "Metadata");
        assert_eq!(base, "/api/v1/pods?includeObject=Metadata");
        assert_eq!(list_url(&base, None), "/api/v1/pods?includeObject=Metadata&limit=500");
        assert_eq!(
            list_url(&base, Some("eyJ2IjoibWV0YS5rOHMuaW8vdjEiLCJydiI6MX0=")),
            "/api/v1/pods?includeObject=Metadata&limit=2500&continue=eyJ2IjoibWV0YS5rOHMuaW8vdjEiLCJydiI6MX0%3D"
        );
        assert_eq!(
            watch_url(&base, Some("12345"), 290),
            "/api/v1/pods?includeObject=Metadata&watch=true&allowWatchBookmarks=true&timeoutSeconds=290&resourceVersion=12345"
        );
        assert_eq!(
            watch_url(&base, None, 290),
            "/api/v1/pods?includeObject=Metadata&watch=true&allowWatchBookmarks=true&timeoutSeconds=290"
        );

        let query = TableQuery {
            label_selector: Some("app=web,tier in (a, b)".into()),
            field_selector: Some("status.phase!=Running".into()),
            ..TableQuery::default()
        };
        let deployments = ty("apps", "deployments", true);
        assert_eq!(
            collection_url(&deployments.key, true, &Scope::Namespace("team-a".into()), &query, "Metadata"),
            "/apis/apps/v1/namespaces/team-a/deployments?includeObject=Metadata&labelSelector=app%3Dweb%2Ctier%20in%20%28a%2C%20b%29&fieldSelector=status.phase%21%3DRunning"
        );
        // Cluster-scoped types ignore a namespace scope; empty selectors are omitted.
        let nodes = ty("", "nodes", false);
        let empty = TableQuery { label_selector: Some(String::new()), ..TableQuery::default() };
        assert_eq!(
            collection_url(&nodes.key, false, &Scope::Namespace("team-a".into()), &empty, "Metadata"),
            "/api/v1/nodes?includeObject=Metadata"
        );

        assert!(is_event_type(&TypeKey::new("", "v1", "events")));
        assert!(is_event_type(&TypeKey::new("events.k8s.io", "v1", "events")));
        assert!(!is_event_type(&TypeKey::new("example.io", "v1", "events")));

        let mut encoded = String::new();
        encode_query("a b/ü~_-.", &mut encoded);
        assert_eq!(encoded, "a%20b%2F%C3%BC~_-.");
    }

    #[test]
    fn forbidden_cluster_wide_lists_are_recognisable() {
        let forbidden = ApiError::new(ApiErrorKind::Forbidden, Some(403), "pods is forbidden");
        let missing = ApiError::new(ApiErrorKind::NotFound, Some(404), "not found");
        assert!(needs_namespace_scope(&ty("", "pods", true), &Scope::All, &forbidden));
        assert!(!needs_namespace_scope(&ty("", "pods", true), &Scope::Namespace("a".into()), &forbidden));
        assert!(!needs_namespace_scope(&ty("", "nodes", false), &Scope::All, &forbidden));
        assert!(!needs_namespace_scope(&ty("", "pods", true), &Scope::All, &missing));
    }

    #[test]
    fn timeouts_are_spread() {
        for _ in 0..50 {
            let secs = watch_timeout_secs();
            assert!((WATCH_TIMEOUT_SECS..WATCH_TIMEOUT_SECS + WATCH_TIMEOUT_SPREAD_SECS).contains(&secs));
            assert!(idle_limit(secs) > Duration::from_secs(secs));
        }
    }
}
