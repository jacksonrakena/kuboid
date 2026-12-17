//! `Session`: one connected cluster.
//!
//! A session owns the single shared `kube::Client` (one connection pool, gzip on), the engine
//! counters and the registry of every task spawned on its behalf. All Kubernetes IO in this crate
//! goes through [`Core::get`] / [`Core::open_stream`], and every failure is classified in exactly
//! one place: [`classify_kube_error`] (transport/auth) and [`classify_status`] (HTTP status).
//!
//! Executor rule: every public `async fn` here (and in `discovery`, `watch`, `object`) spawns
//! its real work on the session's tokio handle and awaits the `JoinHandle`, so it can be awaited
//! from GPUI's executor.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use kube::client::{AuthError, Body};
use serde::Deserialize;
use tokio::runtime::Handle;
use tokio::task::{AbortHandle, JoinHandle};

use crate::metrics::MetricsStore;
use crate::provider::{Connection, ConnectionCleanup};
use crate::types::{ApiError, ApiErrorKind, EngineStats};

/// Upper bound for one non-streaming request (a 500-row Table page, a GET, discovery).
/// The client itself has no read timeout because watches are long-lived.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound for receiving the response headers of a streaming request.
const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) const ACCEPT_JSON: &str = "application/json";

/// `/version` of the connected API server. Fields are empty when the server withheld them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerVersion {
    /// e.g. `v1.33.4-eks-1234567`.
    pub git_version: Arc<str>,
    pub major: Arc<str>,
    pub minor: Arc<str>,
    /// e.g. `linux/arm64`.
    pub platform: Arc<str>,
}

/// One connected cluster. Cheap to clone; all clones share the client, counters and tasks.
#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
}

struct Inner {
    core: Arc<Core>,
    tasks: Arc<TaskRegistry>,
    display_name: Arc<str>,
    detail: Arc<str>,
    default_namespace: Option<Arc<str>>,
    version: ServerVersion,
    cleanup: Mutex<Option<Arc<dyn ConnectionCleanup>>>,
    /// Created on first use; its poller is a session task like any other.
    metrics: OnceLock<MetricsStore>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Tasks only hold `Arc<Core>`, never the session, so the last clone going away gets here.
        self.tasks.close();
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("display_name", &self.inner.display_name)
            .field("detail", &self.inner.detail)
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl Session {
    /// Builds the client and verifies that the server is reachable and accepts the credentials.
    ///
    /// On failure the connection's cleanup hook is run before the error is returned, so
    /// disposable credentials never outlive a failed connect. The same holds when the caller
    /// stops awaiting: the attempt finishes in the background and then cleans up after itself.
    pub async fn connect(connection: Connection, rt: Handle) -> Result<Session, ApiError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task_rt = rt.clone();
        rt.spawn(async move {
            let result = Self::connect_on_runtime(connection, task_rt).await;
            if let Err(Ok(session)) = tx.send(result) {
                session.close().await;
            }
        });
        rx.await.unwrap_or_else(|_| Err(closed_error()))
    }

    async fn connect_on_runtime(connection: Connection, rt: Handle) -> Result<Session, ApiError> {
        let Connection { config, display_name, detail, default_namespace, cleanup } = connection;
        let established = async {
            // `Client::try_from` runs the exec credential plugin synchronously.
            let client = tokio::task::spawn_blocking(move || kube::Client::try_from(config))
                .await
                .map_err(|e| ApiError::new(ApiErrorKind::Other, None, format!("client setup was interrupted: {e}")))?
                .map_err(|e| classify_kube_error(&e))?;
            let core = Arc::new(Core { client, rt, stats: Stats::default() });
            let version = match core.get("/version", ACCEPT_JSON).await {
                Ok(body) => parse_version(&body),
                // Authenticated but not allowed to read /version: still a usable connection.
                Err(e) if matches!(e.kind, ApiErrorKind::Forbidden | ApiErrorKind::NotFound) => {
                    ServerVersion::default()
                }
                Err(e) => return Err(e),
            };
            Ok((core, version))
        }
        .await;
        match established {
            Ok((core, version)) => Ok(Session {
                inner: Arc::new(Inner {
                    core,
                    tasks: Arc::new(TaskRegistry::default()),
                    display_name,
                    detail,
                    default_namespace,
                    version,
                    cleanup: Mutex::new(cleanup),
                    metrics: OnceLock::new(),
                }),
            }),
            Err(e) => {
                if let Some(cleanup) = cleanup {
                    cleanup.cleanup().await;
                }
                Err(e)
            }
        }
    }

    pub fn display_name(&self) -> &Arc<str> {
        &self.inner.display_name
    }

    pub fn detail(&self) -> &Arc<str> {
        &self.inner.detail
    }

    pub fn default_namespace(&self) -> Option<&Arc<str>> {
        self.inner.default_namespace.as_ref()
    }

    pub fn server_version(&self) -> &ServerVersion {
        &self.inner.version
    }

    /// Snapshot of the engine counters (cheap; safe to poll every frame).
    pub fn stats(&self) -> EngineStats {
        self.inner.core.stats.snapshot()
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.inner.tasks.state).closed
    }

    /// Aborts every task of this session (watches end without further events) and runs the
    /// provider's cleanup hook. Idempotent: the hook runs at most once across all clones.
    pub async fn close(&self) {
        self.inner.tasks.close();
        let cleanup = lock(&self.inner.cleanup).take();
        if let Some(cleanup) = cleanup {
            cleanup.cleanup().await;
        }
    }

    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.inner.core
    }

    /// The resource metrics of this cluster (`metrics.k8s.io`): one store per session, shared
    /// by every clone. Nothing is requested until something subscribes.
    pub fn metrics(&self) -> MetricsStore {
        self.inner
            .metrics
            .get_or_init(|| {
                MetricsStore::new(Some(Spawner { core: self.inner.core.clone(), tasks: self.inner.tasks.clone() }))
            })
            .clone()
    }

    /// Spawns a session-owned task. `None` once the session is closed.
    pub(crate) fn spawn<T: Send + 'static>(&self, fut: impl Future<Output = T> + Send + 'static) -> Option<Task<T>> {
        TaskRegistry::spawn(&self.inner.tasks, &self.inner.core.rt, fut)
    }

    /// Runs `fut` on the session's runtime and awaits it from whatever executor the caller is on.
    /// Dropping the returned future cancels the work.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        fut: impl Future<Output = Result<T, ApiError>> + Send + 'static,
    ) -> Result<T, ApiError> {
        match self.spawn(fut) {
            Some(task) => task.join().await?,
            None => Err(closed_error()),
        }
    }
}

pub(crate) fn closed_error() -> ApiError {
    ApiError::new(ApiErrorKind::Other, None, "the session is closed")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// Task registry
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct TaskRegistry {
    state: Mutex<RegistryState>,
}

#[derive(Default)]
struct RegistryState {
    closed: bool,
    next_id: u64,
    tasks: HashMap<u64, AbortHandle>,
}

impl TaskRegistry {
    fn spawn<T: Send + 'static>(
        this: &Arc<Self>,
        rt: &Handle,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> Option<Task<T>> {
        let mut state = lock(&this.state);
        if state.closed {
            return None;
        }
        let handle = rt.spawn(fut);
        let id = state.next_id;
        state.next_id += 1;
        state.tasks.insert(id, handle.abort_handle());
        Some(Task { handle, id, registry: Arc::downgrade(this) })
    }

    fn close(&self) {
        let tasks = {
            let mut state = lock(&self.state);
            state.closed = true;
            std::mem::take(&mut state.tasks)
        };
        for task in tasks.into_values() {
            task.abort();
        }
    }
}

/// The ability to start session-owned tasks, for a component that outlives the call that
/// made it (the metrics poller starts on first subscription). Holds the session's task
/// registry and `Core`, never the session.
pub(crate) struct Spawner {
    core: Arc<Core>,
    tasks: Arc<TaskRegistry>,
}

impl Spawner {
    pub(crate) fn core(&self) -> &Arc<Core> {
        &self.core
    }

    /// Spawns a session-owned task. `None` once the session is closed.
    pub(crate) fn spawn<T: Send + 'static>(&self, fut: impl Future<Output = T> + Send + 'static) -> Option<Task<T>> {
        TaskRegistry::spawn(&self.tasks, &self.core.rt, fut)
    }
}

/// A session-owned tokio task; aborted and deregistered when dropped.
pub(crate) struct Task<T> {
    handle: JoinHandle<T>,
    id: u64,
    registry: Weak<TaskRegistry>,
}

impl<T> Task<T> {
    /// Waits for the task. Fails when the task was aborted (session closed) or panicked.
    pub(crate) async fn join(mut self) -> Result<T, ApiError> {
        (&mut self.handle).await.map_err(|e| {
            if e.is_cancelled() {
                closed_error()
            } else {
                ApiError::new(ApiErrorKind::Other, None, "internal error: an engine task failed")
            }
        })
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.handle.abort();
        if let Some(registry) = self.registry.upgrade() {
            lock(&registry.state).tasks.remove(&self.id);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Core: client + counters, shared with tasks
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct Stats {
    pub(crate) table_watches: AtomicUsize,
    pub(crate) object_watches: AtomicUsize,
    pub(crate) requests: AtomicU64,
    pub(crate) bytes_received: AtomicU64,
    pub(crate) watch_events: AtomicU64,
    pub(crate) relists: AtomicU64,
    pub(crate) errors: AtomicU64,
}

impl Stats {
    fn snapshot(&self) -> EngineStats {
        EngineStats {
            active_table_watches: self.table_watches.load(Ordering::Relaxed),
            active_object_watches: self.object_watches.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            watch_events: self.watch_events.load(Ordering::Relaxed),
            relists: self.relists.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }
}

/// Which "active watches" gauge an [`ActiveGuard`] holds up.
#[derive(Clone, Copy)]
pub(crate) enum WatchGauge {
    Table,
    Object,
}

/// Keeps a gauge incremented for as long as a watch task's future is alive (including abort).
pub(crate) struct ActiveGuard {
    core: Arc<Core>,
    gauge: WatchGauge,
}

impl ActiveGuard {
    pub(crate) fn new(core: &Arc<Core>, gauge: WatchGauge) -> Self {
        core.gauge(gauge).fetch_add(1, Ordering::Relaxed);
        Self { core: core.clone(), gauge }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.core.gauge(self.gauge).fetch_sub(1, Ordering::Relaxed);
    }
}

/// The part of a session that tasks hold on to.
pub(crate) struct Core {
    pub(crate) client: kube::Client,
    pub(crate) rt: Handle,
    pub(crate) stats: Stats,
}

impl Core {
    fn gauge(&self, gauge: WatchGauge) -> &AtomicUsize {
        match gauge {
            WatchGauge::Table => &self.stats.table_watches,
            WatchGauge::Object => &self.stats.object_watches,
        }
    }

    pub(crate) fn count_error(&self) {
        self.stats.errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Sends a GET and returns the successful response; any non-2xx is classified.
    async fn send(
        &self,
        path_and_query: &str,
        accept: &str,
        streaming: bool,
    ) -> Result<http::Response<Body>, ApiError> {
        let mut request = http::Request::get(path_and_query).header(http::header::ACCEPT, accept);
        if streaming {
            // API servers gzip watch streams one member per event, which the client's decompression
            // layer cannot decode; watch frames are small, so opt out (same as kube's own watcher).
            request = request.header(http::header::ACCEPT_ENCODING, "identity");
        }
        let request = request
            .body(Body::empty())
            .map_err(|e| ApiError::new(ApiErrorKind::Other, None, format!("invalid request: {e}")))?;
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        let response = self.client.send(request).await.map_err(|e| classify_kube_error(&e))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.into_body().collect_bytes().await.unwrap_or_default();
        self.stats.bytes_received.fetch_add(body.len() as u64, Ordering::Relaxed);
        Err(classify_status(status.as_u16(), &body))
    }

    /// GET returning the whole (decompressed) body. Bounded by [`REQUEST_TIMEOUT`].
    pub(crate) async fn get(&self, path_and_query: &str, accept: &str) -> Result<Bytes, ApiError> {
        let request = async {
            let response = self.send(path_and_query, accept, false).await?;
            let body = response.into_body().collect_bytes().await.map_err(|e| classify_kube_error(&e))?;
            self.stats.bytes_received.fetch_add(body.len() as u64, Ordering::Relaxed);
            Ok(body)
        };
        let result = match tokio::time::timeout(REQUEST_TIMEOUT, request).await {
            Ok(result) => result,
            Err(_) => Err(ApiError::new(
                ApiErrorKind::Timeout,
                None,
                format!("the API server did not answer within {}s", REQUEST_TIMEOUT.as_secs()),
            )),
        };
        if result.is_err() {
            self.count_error();
        }
        result
    }

    /// GET whose body is consumed incrementally (watch streams).
    pub(crate) async fn open_stream(
        self: &Arc<Self>,
        path_and_query: &str,
        accept: &str,
    ) -> Result<ByteStream, ApiError> {
        let result = match tokio::time::timeout(STREAM_OPEN_TIMEOUT, self.send(path_and_query, accept, true)).await {
            Ok(Ok(response)) => Ok(ByteStream { body: response.into_body(), core: self.clone() }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(ApiError::new(ApiErrorKind::Timeout, None, "timed out opening the watch stream")),
        };
        if result.is_err() {
            self.count_error();
        }
        result
    }
}

/// An open streaming response.
pub(crate) struct ByteStream {
    body: Body,
    core: Arc<Core>,
}

impl ByteStream {
    /// Next chunk of the body; `Ok(None)` when the server closed the stream (including the
    /// abrupt EOF that API servers and load balancers produce when a watch times out).
    pub(crate) async fn chunk(&mut self) -> Result<Option<Bytes>, ApiError> {
        self.next_chunk(false).await
    }

    /// Like [`Self::chunk`], but `Ok(None)` only when the body ended the way the server meant
    /// it to; a connection that went away in the middle of it is an error. For bodies whose
    /// end means something (a container's log is complete when its stream ends).
    pub(crate) async fn chunk_strict(&mut self) -> Result<Option<Bytes>, ApiError> {
        self.next_chunk(true).await
    }

    async fn next_chunk(&mut self, strict: bool) -> Result<Option<Bytes>, ApiError> {
        loop {
            match self.body.frame().await {
                None => return Ok(None),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        self.core.stats.bytes_received.fetch_add(data.len() as u64, Ordering::Relaxed);
                        return Ok(Some(data));
                    }
                }
                Some(Err(e)) if is_unexpected_eof(&e) && !strict => return Ok(None),
                Some(Err(e)) if is_unexpected_eof(&e) => {
                    let message = "the connection closed before the response was complete";
                    return Err(ApiError::new(ApiErrorKind::Network, None, message));
                }
                Some(Err(e)) => {
                    self.core.count_error();
                    return Err(classify_kube_error(&e));
                }
            }
        }
    }
}

fn parse_version(body: &[u8]) -> ServerVersion {
    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase", default)]
    struct Wire<'a> {
        git_version: &'a str,
        major: &'a str,
        minor: &'a str,
        platform: &'a str,
    }
    let wire: Wire = serde_json::from_slice(body).unwrap_or_default();
    ServerVersion {
        git_version: wire.git_version.into(),
        major: wire.major.into(),
        minor: wire.minor.into(),
        platform: wire.platform.into(),
    }
}

// ---------------------------------------------------------------------------------------------
// Error classification (the single place)
// ---------------------------------------------------------------------------------------------

/// Maps an HTTP status code to an error kind.
pub fn kind_for_status(code: u16) -> ApiErrorKind {
    match code {
        401 => ApiErrorKind::Unauthorized,
        403 => ApiErrorKind::Forbidden,
        404 => ApiErrorKind::NotFound,
        410 => ApiErrorKind::Gone,
        // Requests the server will never accept for this type, however often we retry.
        400 | 405 | 406 | 415 | 422 | 501 => ApiErrorKind::Unsupported,
        408 | 504 => ApiErrorKind::Timeout,
        _ => ApiErrorKind::Other,
    }
}

/// Classifies a non-2xx response. `body` is usually a `metav1.Status`; proxies send text/HTML.
pub fn classify_status(code: u16, body: &[u8]) -> ApiError {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct StatusWire {
        message: String,
        reason: String,
    }
    let (message, reason) = match serde_json::from_slice::<StatusWire>(body) {
        Ok(status) => (status.message, status.reason),
        Err(_) => (String::from_utf8_lossy(body).into_owned(), String::new()),
    };
    status_error(code, &message, &reason)
}

/// Builds the error for a `metav1.Status` (HTTP error body or in-stream watch `ERROR` event).
pub(crate) fn status_error(code: u16, message: &str, reason: &str) -> ApiError {
    let message = clip(message.trim(), 400);
    let message = if !message.is_empty() && !message.starts_with('<') {
        message
    } else if !reason.is_empty() {
        format!("{reason} (HTTP {code})")
    } else {
        match http::StatusCode::from_u16(code).ok().and_then(|s| s.canonical_reason()) {
            Some(text) => format!("HTTP {code} {text}"),
            None => format!("HTTP {code}"),
        }
    };
    // In-stream statuses without a code but with reason Expired/Gone are still "410 Gone".
    let kind = match (code, reason) {
        (0, "Expired" | "Gone") => ApiErrorKind::Gone,
        _ => kind_for_status(code),
    };
    ApiError::new(kind, (code != 0).then_some(code), message)
}

/// Classifies a transport-level `kube::Error` (connect, TLS, auth plugin, body read, decode).
pub fn classify_kube_error(error: &kube::Error) -> ApiError {
    match error {
        kube::Error::Api(status) => status_error(status.code, &status.message, &status.reason),
        kube::Error::Auth(auth) => auth_error(auth),
        kube::Error::SerdeError(e) => ApiError::new(ApiErrorKind::Decode, None, format!("unexpected response: {e}")),
        kube::Error::FromUtf8(_) => ApiError::new(ApiErrorKind::Decode, None, "the response was not valid UTF-8"),
        kube::Error::HyperError(_) | kube::Error::Service(_) | kube::Error::ReadEvents(_) => transport_error(error),
        kube::Error::RustlsTls(_) | kube::Error::TlsRequired => {
            ApiError::new(ApiErrorKind::Network, None, format!("TLS setup failed: {}", root_cause(error)))
        }
        other => ApiError::new(ApiErrorKind::Other, None, clip(&other.to_string(), 400)),
    }
}

fn transport_error(error: &kube::Error) -> ApiError {
    let mut timed_out = false;
    let mut tls = false;
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    // Bounded walk: middleware stacks nest a handful of errors, and a cyclic `source` must not hang.
    for _ in 0..16 {
        let Some(e) = current else { break };
        // A failing credential refresh surfaces as a boxed service error.
        if let Some(auth) = e.downcast_ref::<AuthError>() {
            return auth_error(auth);
        }
        if let Some(kube::Error::Auth(auth)) = e.downcast_ref::<kube::Error>() {
            return auth_error(auth);
        }
        if let Some(kube::Error::Api(status)) = e.downcast_ref::<kube::Error>() {
            return status_error(status.code, &status.message, &status.reason);
        }
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            timed_out |= io.kind() == std::io::ErrorKind::TimedOut;
        }
        let text = e.to_string().to_ascii_lowercase();
        timed_out |= text.contains("timed out") || text.contains("deadline has elapsed");
        tls |= text.contains("certificate") || text.contains("tls") || text.contains("handshake");
        current = e.source();
    }
    let cause = root_cause(error);
    if timed_out {
        ApiError::new(ApiErrorKind::Timeout, None, format!("timed out talking to the API server: {cause}"))
    } else if tls {
        ApiError::new(ApiErrorKind::Network, None, format!("TLS error: {cause}"))
    } else {
        ApiError::new(ApiErrorKind::Network, None, format!("cannot reach the API server: {cause}"))
    }
}

fn auth_error(error: &AuthError) -> ApiError {
    let message = match error {
        // Only stderr is shown: stdout is where a plugin prints the credential itself.
        AuthError::AuthExecRun { cmd, out } => {
            let program = cmd.rsplit('/').next().unwrap_or(cmd);
            let stderr = tail(String::from_utf8_lossy(&out.stderr).trim(), 800);
            if stderr.is_empty() {
                format!("credential plugin `{program}` failed ({})", out.status)
            } else {
                format!("credential plugin `{program}` failed ({}): {stderr}", out.status)
            }
        }
        AuthError::AuthExecStart(io) => format!("could not start the credential plugin: {io}"),
        // The parse error would quote the plugin's stdout, i.e. possibly a token.
        AuthError::AuthExecParse(_) => {
            "the credential plugin printed something that is not an ExecCredential".to_owned()
        }
        other => clip(&other.to_string(), 400),
    };
    ApiError::new(ApiErrorKind::Auth, None, message)
}

fn root_cause(error: &(dyn StdError + 'static)) -> String {
    let mut current = error;
    for _ in 0..16 {
        match current.source() {
            Some(next) => current = next,
            None => break,
        }
    }
    clip(&current.to_string(), 300)
}

fn is_unexpected_eof(error: &kube::Error) -> bool {
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    for _ in 0..16 {
        let Some(e) = current else { return false };
        if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof) {
            return true;
        }
        let text = e.to_string();
        if text.contains("unexpected EOF") || text.contains("connection closed before message completed") {
            return true;
        }
        current = e.source();
    }
    false
}

/// First `max` characters of `text` (plus an ellipsis when cut).
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Last `max` characters of `text`: for plugin stderr the final lines carry the actual error.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let start = text.char_indices().nth(count - max).map_or(0, |(i, _)| i);
    format!("…{}", &text[start..])
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn status_codes_map_to_kinds() {
        let cases = [
            (401, ApiErrorKind::Unauthorized),
            (403, ApiErrorKind::Forbidden),
            (404, ApiErrorKind::NotFound),
            (410, ApiErrorKind::Gone),
            (405, ApiErrorKind::Unsupported),
            (406, ApiErrorKind::Unsupported),
            (400, ApiErrorKind::Unsupported),
            (504, ApiErrorKind::Timeout),
            (429, ApiErrorKind::Other),
            (500, ApiErrorKind::Other),
            (503, ApiErrorKind::Other),
        ];
        for (code, kind) in cases {
            assert_eq!(kind_for_status(code), kind, "{code}");
        }
        assert!(classify_status(503, b"").retryable());
        assert!(!classify_status(403, b"").retryable());
    }

    #[test]
    fn status_body_is_used_as_message() {
        let body = br#"{"kind":"Status","apiVersion":"v1","status":"Failure","message":"pods is forbidden: User \"jane\" cannot list resource \"pods\" in API group \"\" at the cluster scope","reason":"Forbidden","code":403}"#;
        let e = classify_status(403, body);
        assert_eq!(e.kind, ApiErrorKind::Forbidden);
        assert_eq!(e.status, Some(403));
        assert!(e.message.starts_with("pods is forbidden: User \"jane\""));
    }

    #[test]
    fn non_json_bodies_are_tolerated() {
        let e = classify_status(502, b"<html><body>Bad Gateway</body></html>");
        assert_eq!((e.kind, e.status), (ApiErrorKind::Other, Some(502)));
        assert_eq!(e.message, "HTTP 502 Bad Gateway");

        let e = classify_status(401, b"Unauthorized\n");
        assert_eq!((e.kind, e.message.as_str()), (ApiErrorKind::Unauthorized, "Unauthorized"));

        let e = classify_status(404, b"");
        assert_eq!(e.message, "HTTP 404 Not Found");

        let e = classify_status(599, &[0xff, 0xfe]);
        assert_eq!(e.kind, ApiErrorKind::Other);
    }

    #[test]
    fn in_stream_status_without_code_is_gone_when_expired() {
        let e = status_error(0, "too old resource version: 1 (2)", "Expired");
        assert_eq!((e.kind, e.status), (ApiErrorKind::Gone, None));
        let e = status_error(410, "too old resource version", "Expired");
        assert_eq!((e.kind, e.status), (ApiErrorKind::Gone, Some(410)));
    }

    #[test]
    fn exec_plugin_failure_shows_stderr_but_never_stdout() {
        let out = std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: b"{\"status\":{\"token\":\"SECRET-TOKEN\"}}".to_vec(),
            stderr: b"\nerror: session expired, run `atlas kitt login`\n".to_vec(),
        };
        let e = classify_kube_error(&kube::Error::Auth(AuthError::AuthExecRun {
            cmd: "/opt/atlassian/bin/atlas".into(),
            out: Box::new(out),
        }));
        assert_eq!(e.kind, ApiErrorKind::Auth);
        assert!(e.message.contains("`atlas`"), "{}", e.message);
        assert!(e.message.contains("session expired"), "{}", e.message);
        assert!(!e.message.contains("SECRET-TOKEN"));
        assert!(!e.retryable());
    }

    #[test]
    fn exec_plugin_missing_binary_is_an_auth_error() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "No such file or directory (os error 2)");
        let e = classify_kube_error(&kube::Error::Auth(AuthError::AuthExecStart(io)));
        assert_eq!(e.kind, ApiErrorKind::Auth);
        assert!(e.message.contains("could not start the credential plugin"));
    }

    #[test]
    fn nested_errors_are_unwrapped() {
        // An auth failure during token refresh arrives boxed inside a service error.
        let nested: Box<dyn StdError + Send + Sync> = Box::new(AuthError::MissingCommand);
        assert_eq!(classify_kube_error(&kube::Error::Service(nested)).kind, ApiErrorKind::Auth);

        let refused = std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused (os error 61)");
        let e = classify_kube_error(&kube::Error::Service(Box::new(refused)));
        assert_eq!(e.kind, ApiErrorKind::Network);
        assert!(e.message.contains("Connection refused"), "{}", e.message);
        assert!(e.retryable());

        let slow = std::io::Error::new(std::io::ErrorKind::TimedOut, "operation timed out");
        assert_eq!(classify_kube_error(&kube::Error::Service(Box::new(slow))).kind, ApiErrorKind::Timeout);

        let cert = std::io::Error::other("invalid peer certificate: UnknownIssuer");
        let e = classify_kube_error(&kube::Error::Service(Box::new(cert)));
        assert_eq!(e.kind, ApiErrorKind::Network);
        assert!(e.message.starts_with("TLS error"), "{}", e.message);
    }

    #[test]
    fn eof_detection() {
        let eof = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof");
        assert!(is_unexpected_eof(&kube::Error::Service(Box::new(eof))));
        let other = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(!is_unexpected_eof(&kube::Error::Service(Box::new(other))));
    }

    #[test]
    fn clip_and_tail_respect_char_boundaries() {
        assert_eq!(clip("héllo", 2), "hé…");
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(tail("héllo", 2), "…lo");
        assert_eq!(tail("abc", 5), "abc");
    }

    #[test]
    fn version_parsing_is_lenient() {
        let v = parse_version(
            br#"{"major":"1","minor":"33+","gitVersion":"v1.33.4-eks","platform":"linux/arm64","extra":1}"#,
        );
        assert_eq!((&*v.git_version, &*v.major, &*v.minor, &*v.platform), ("v1.33.4-eks", "1", "33+", "linux/arm64"));
        assert_eq!(parse_version(b"not json"), ServerVersion::default());
    }

    struct CountingCleanup(AtomicUsize);

    #[async_trait::async_trait]
    impl ConnectionCleanup for CountingCleanup {
        async fn cleanup(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn connection(url: &str, cleanup: Arc<CountingCleanup>) -> Connection {
        let mut config = kube::Config::new(url.parse().expect("static test url"));
        config.connect_timeout = Some(Duration::from_secs(2));
        Connection {
            config,
            display_name: "test".into(),
            detail: "detail".into(),
            default_namespace: Some("team-a".into()),
            cleanup: Some(cleanup),
        }
    }

    /// Minimal HTTP/1.1 responder: answers every request on every connection with `response`.
    async fn serve(response: &'static str) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    while let Ok(n) = socket.read(&mut buf).await {
                        if n == 0 || socket.write_all(response.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        addr
    }

    fn http_response(status: &str, body: &str) -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connect_close_and_task_lifecycle() {
        let addr = serve(http_response("200 OK", r#"{"major":"1","minor":"33","gitVersion":"v1.33.0"}"#)).await;
        let cleanup = Arc::new(CountingCleanup(AtomicUsize::new(0)));
        let session = Session::connect(connection(&format!("http://{addr}"), cleanup.clone()), Handle::current())
            .await
            .expect("connect to local test server");
        assert_eq!(&*session.server_version().git_version, "v1.33.0");
        assert_eq!(&**session.display_name(), "test");
        assert_eq!(session.default_namespace().map(|n| &**n), Some("team-a"));
        assert!(session.stats().requests >= 1);
        assert!(session.stats().bytes_received > 0);

        assert_eq!(session.run(async { Ok(7) }).await, Ok(7));

        let clone = session.clone();
        let never = session.spawn(std::future::pending::<()>()).expect("session is open");
        clone.close().await;
        session.close().await;
        assert_eq!(cleanup.0.load(Ordering::SeqCst), 1, "cleanup runs exactly once");
        assert!(session.is_closed());
        assert_eq!(never.join().await, Err(closed_error()));
        assert_eq!(session.run(async { Ok(1) }).await, Err(closed_error()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_last_clone_aborts_tasks() {
        let addr = serve(http_response("200 OK", "{}")).await;
        let cleanup = Arc::new(CountingCleanup(AtomicUsize::new(0)));
        let session = Session::connect(connection(&format!("http://{addr}"), cleanup.clone()), Handle::current())
            .await
            .expect("connect to local test server");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = session
            .spawn(async move {
                let _tx = tx;
                std::future::pending::<()>().await;
            })
            .expect("session is open");
        // Keep the guard from aborting the task itself: only the session's drop may do it.
        let _task = std::mem::ManuallyDrop::new(task);
        drop(session);
        assert!(rx.await.is_err(), "the task was aborted when the last session clone went away");
        assert_eq!(cleanup.0.load(Ordering::SeqCst), 0, "cleanup needs close()");
    }

    fn exec_plugin(script: &str) -> kube::config::ExecConfig {
        kube::config::ExecConfig {
            api_version: Some("client.authentication.k8s.io/v1".into()),
            command: Some("/bin/sh".into()),
            args: Some(vec!["-c".into(), script.into()]),
            env: None,
            drop_env: None,
            install_hint: None,
            interactive_mode: Some(kube::config::ExecInteractiveMode::Never),
            provide_cluster_info: false,
            cluster: None,
            other: Default::default(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_plugins_run_off_thread_and_their_failures_are_readable() {
        let addr = serve(http_response("200 OK", r#"{"gitVersion":"v1.33.0"}"#)).await;

        let cleanup = Arc::new(CountingCleanup(AtomicUsize::new(0)));
        let mut failing = connection(&format!("http://{addr}"), cleanup.clone());
        failing.config.auth_info.exec = Some(exec_plugin(
            "echo 'PRINTED-ON-STDOUT'; echo 'error: session expired, please sign in again' >&2; exit 3",
        ));
        let err = Session::connect(failing, Handle::current()).await.expect_err("plugin failure must fail the connect");
        assert_eq!(err.kind, ApiErrorKind::Auth, "{err:?}");
        assert!(err.message.contains("session expired, please sign in again"), "{}", err.message);
        assert!(err.message.contains("`sh`") && !err.message.contains("PRINTED-ON-STDOUT"), "{}", err.message);
        assert_eq!(cleanup.0.load(Ordering::SeqCst), 1);

        let mut missing = connection(&format!("http://{addr}"), cleanup.clone());
        let mut exec = exec_plugin("true");
        exec.command = Some("/nonexistent/kuboid-test-plugin".into());
        missing.config.auth_info.exec = Some(exec);
        let err = Session::connect(missing, Handle::current()).await.expect_err("missing plugin must fail the connect");
        assert_eq!(err.kind, ApiErrorKind::Auth, "{err:?}");
        assert!(err.message.contains("could not start the credential plugin"), "{}", err.message);

        let mut working = connection(&format!("http://{addr}"), cleanup.clone());
        working.config.auth_info.exec = Some(exec_plugin(
            r#"echo '{"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{"token":"t"}}'"#,
        ));
        let session = Session::connect(working, Handle::current()).await.expect("plugin credentials are accepted");
        assert_eq!(&*session.server_version().git_version, "v1.33.0");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_connect_classifies_and_cleans_up() {
        let addr = serve(http_response(
            "401 Unauthorized",
            r#"{"kind":"Status","message":"Unauthorized","reason":"Unauthorized","code":401}"#,
        ))
        .await;
        let cleanup = Arc::new(CountingCleanup(AtomicUsize::new(0)));
        let err = Session::connect(connection(&format!("http://{addr}"), cleanup.clone()), Handle::current())
            .await
            .expect_err("401 must fail the connect");
        assert_eq!((err.kind, err.status), (ApiErrorKind::Unauthorized, Some(401)));
        assert_eq!(cleanup.0.load(Ordering::SeqCst), 1);

        // Nothing listens on this port: a network error, not a hang or a panic.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let dead = listener.local_addr().expect("local addr");
        drop(listener);
        let cleanup = Arc::new(CountingCleanup(AtomicUsize::new(0)));
        let err = Session::connect(connection(&format!("http://{dead}"), cleanup.clone()), Handle::current())
            .await
            .expect_err("connection refused must fail the connect");
        assert_eq!(err.kind, ApiErrorKind::Network, "{err:?}");
        assert_eq!(cleanup.0.load(Ordering::SeqCst), 1);
    }
}
