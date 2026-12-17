// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! One container's log stream: a tokio task that opens
//! `GET …/pods/{pod}/log?container=…&follow=true&timestamps=true`, feeds the body through a
//! [`Processor`] into the container's [`Inbox`], and keeps the connection alive for as long
//! as there is a log to follow.
//!
//! What it does when the stream ends depends on the container, which it learns from the pod
//! watch through a `watch` channel:
//!
//! * the container (that instance of it) is over and the body ended the way the server meant
//!   it to — the log is complete; wait for a restart;
//! * the container is still running, or the connection broke in the middle of the body
//!   (whatever the container is doing: a log that was cut off is not a complete log) — resume
//!   from the timestamp of the last line, dropping the lines the server repeats, with backoff
//!   if it keeps happening;
//! * the container was restarted — follow the new instance and say so with a marker line.
//!
//! Failures to open are sorted into states a person can act on ([`StreamState`]): not started
//! yet, forbidden, no previous instance, pod gone.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use super::pod::{ContainerInfo, ContainerState};
use super::split::{Inbox, Marker, Processor};
use super::time::rfc3339_seconds;
use super::view::{LogLimits, ViewShared};
use super::{LogOptions, Since};
use crate::session::{ByteStream, Core};
use crate::types::{ApiError, ApiErrorKind};
use crate::watch::{Backoff, QUICK_END, push_param};

/// How long after a stream ended the pod watch is given to report that the container did.
const SETTLE: Duration = Duration::from_millis(750);
/// Pause before resuming a stream that had been up for a while.
const RESUME_DELAY: Duration = Duration::from_millis(200);
/// How often a container the server calls "waiting to start" is tried again when the pod
/// watch has nothing new to say.
const WAITING_POLL: Duration = Duration::from_secs(2);
/// `tailLines` of a resumed stream is at least this, so that a short outage leaves no gap.
const RESUME_TAIL: u32 = 10_000;

/// Why a container's log cannot be read. None of these gets better by retrying.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogProblem {
    /// RBAC does not allow `get` on `pods/log` here.
    Forbidden,
    /// The credentials were rejected.
    Unauthorized,
    /// The previous instance was asked for, but the container has never been restarted (or
    /// that log is gone).
    NoPreviousInstance,
    /// The pod does not exist (any more).
    PodNotFound,
    /// The pod has no container of this name.
    ContainerNotFound,
    /// Anything else the server refuses for good; the error says what.
    Other,
}

/// How a complete log came to its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// The container instance being followed has exited.
    Terminated { exit_code: i32, reason: Arc<str> },
    /// A read that does not follow (`previous`, or `follow: false`) has delivered everything.
    Complete,
    /// The pod was deleted.
    PodDeleted,
}

/// What one container's log stream is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamState {
    /// Not being read: the container is not selected.
    Idle,
    /// The container has not started yet; reading begins when it does. `reason` is the
    /// kubelet's (`ContainerCreating`, `PodInitializing`, `ImagePullBackOff`, ...).
    Waiting {
        reason: Arc<str>,
    },
    Connecting,
    /// Connected: lines arrive as the container writes them.
    Streaming,
    /// The connection was lost or could not be made; it is tried again in `retry_in`.
    Reconnecting {
        error: ApiError,
        attempt: u32,
        retry_in: Duration,
    },
    /// The log is complete. A restarted container is picked up again by itself.
    Ended(EndReason),
    /// The log cannot be read; see [`LogProblem`]. Selecting the container again retries.
    Unavailable {
        problem: LogProblem,
        error: ApiError,
    },
}

impl StreamState {
    /// One sentence for a person.
    pub fn describe(&self) -> String {
        match self {
            StreamState::Idle => "Not selected".to_owned(),
            StreamState::Waiting { reason } if reason.is_empty() => "Waiting for the container to start".to_owned(),
            StreamState::Waiting { reason } => format!("Waiting for the container to start ({reason})"),
            StreamState::Connecting => "Connecting".to_owned(),
            StreamState::Streaming => "Streaming".to_owned(),
            StreamState::Reconnecting { error, retry_in, .. } => {
                format!("Reconnecting in {:.0?}: {}", retry_in, error.message)
            }
            StreamState::Ended(EndReason::Terminated { exit_code, reason }) if reason.is_empty() => {
                format!("Container exited with code {exit_code}")
            }
            StreamState::Ended(EndReason::Terminated { exit_code, reason }) => {
                format!("Container exited with code {exit_code} ({reason})")
            }
            StreamState::Ended(EndReason::Complete) => "End of log".to_owned(),
            StreamState::Ended(EndReason::PodDeleted) => "The pod was deleted".to_owned(),
            StreamState::Unavailable { problem, error } => match problem {
                LogProblem::Forbidden => {
                    "You are not allowed to read this pod's logs (pods/log is forbidden)".to_owned()
                }
                LogProblem::Unauthorized => "The cluster rejected the credentials".to_owned(),
                LogProblem::NoPreviousInstance => {
                    "There is no previous instance of this container: it has not been restarted".to_owned()
                }
                LogProblem::PodNotFound => "The pod no longer exists".to_owned(),
                LogProblem::ContainerNotFound => "The pod has no container of this name".to_owned(),
                LogProblem::Other => error.message.clone(),
            },
        }
    }

    /// Whether lines can still be expected without anything else changing.
    pub fn is_live(&self) -> bool {
        matches!(self, StreamState::Connecting | StreamState::Streaming | StreamState::Reconnecting { .. })
    }
}

/// What a failed attempt to open a log stream means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpenFailure {
    /// The container has no log yet; try again when it has started.
    Waiting(Arc<str>),
    Permanent(LogProblem),
    Transient,
}

/// Sorts the server's answer to a log request. The API server passes the kubelet's refusals
/// on as `400 BadRequest` with the reason in the message.
pub(crate) fn classify_open_error(error: &ApiError) -> OpenFailure {
    let message = error.message.as_str();
    match (error.kind, error.status) {
        (ApiErrorKind::Forbidden, _) => OpenFailure::Permanent(LogProblem::Forbidden),
        (ApiErrorKind::Unauthorized | ApiErrorKind::Auth, _) => OpenFailure::Permanent(LogProblem::Unauthorized),
        (ApiErrorKind::NotFound, _) => OpenFailure::Permanent(LogProblem::PodNotFound),
        (_, Some(400)) => {
            if let Some((_, reason)) = message.split_once("is waiting to start") {
                OpenFailure::Waiting(reason.trim_start_matches(':').trim().into())
            } else if message.contains("ContainerCreating") || message.contains("PodInitializing") {
                OpenFailure::Waiting("".into())
            } else if message.contains("previous terminated container") {
                OpenFailure::Permanent(LogProblem::NoPreviousInstance)
            } else if message.contains("is not valid for pod") || message.contains("a container name must be specified")
            {
                OpenFailure::Permanent(LogProblem::ContainerNotFound)
            } else {
                OpenFailure::Permanent(LogProblem::Other)
            }
        }
        _ if error.retryable() => OpenFailure::Transient,
        _ => OpenFailure::Permanent(LogProblem::Other),
    }
}

/// The per-container state everyone shares: the stream task writes it, the flusher drains
/// the inbox, the session reads the counters.
pub(crate) struct Slot {
    pub(crate) name: Arc<str>,
    pub(crate) inbox: Inbox,
    pub(crate) lines: AtomicU64,
    pub(crate) bytes: AtomicU64,
    pub(crate) truncated: AtomicU64,
    pub(crate) reconnects: AtomicU64,
    /// Lines per second over the last second, as `f32` bits.
    pub(crate) rate: AtomicU32,
    pub(crate) first_line: OnceLock<Instant>,
    state: Mutex<StreamState>,
}

impl Slot {
    pub(crate) fn new(name: Arc<str>, limits: &LogLimits) -> Self {
        Self {
            name,
            inbox: Inbox::new(limits.inbox_lines, limits.inbox_bytes),
            lines: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            truncated: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            rate: AtomicU32::new(0),
            first_line: OnceLock::new(),
            state: Mutex::new(StreamState::Idle),
        }
    }

    pub(crate) fn state(&self) -> StreamState {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Stores `state`; false when it was that already.
    fn set_state(&self, state: StreamState) -> bool {
        let mut current = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if *current == state {
            return false;
        }
        *current = state;
        true
    }
}

/// What the session tells a stream task, kept current through a `watch` channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ctl {
    /// The container is selected (or was until moments ago): keep reading.
    pub(crate) active: bool,
    pub(crate) info: ContainerInfo,
    pub(crate) pod_gone: bool,
    /// Bumped to have a refused request made again.
    pub(crate) retry: u32,
    /// Bumped (by an explicit [`LogSession::retry`](super::LogSession::retry) only) to have a
    /// log that was taken for complete asked for again from where it stopped.
    pub(crate) reread: u32,
}

/// One run of a container. A restart gives a new one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Instance {
    restart_count: u32,
    container_id: Arc<str>,
}

impl Instance {
    fn of(info: &ContainerInfo) -> Self {
        Self { restart_count: info.restart_count, container_id: info.container_id.clone() }
    }
}

enum End {
    /// The body ended the way the server meant it to.
    Eof,
    /// The connection failed or was closed in the middle of the body.
    Failed(ApiError),
    Deactivated,
    /// The session is gone.
    Closed,
}

enum Plan {
    Connect,
    Park(StreamState),
}

pub(crate) struct StreamTask {
    pub(crate) core: Arc<Core>,
    /// `/api/v1/namespaces/{ns}/pods/{pod}/log`.
    pub(crate) base_url: String,
    pub(crate) options: Arc<LogOptions>,
    pub(crate) slot: Arc<Slot>,
    pub(crate) view: Arc<ViewShared>,
    /// Wakes the flusher.
    pub(crate) data: Arc<Notify>,
    pub(crate) ctl: watch::Receiver<Ctl>,
}

impl StreamTask {
    fn set_state(&self, state: StreamState) {
        if self.slot.set_state(state) {
            self.view.touch();
        }
    }

    fn follows(&self) -> bool {
        self.options.follow && !self.options.previous
    }

    /// The request for a first read, or (with the timestamp of the last line taken) for
    /// picking up where an earlier one stopped.
    fn url(&self, resume: Option<i64>) -> String {
        let options = &*self.options;
        let mut url = self.base_url.clone();
        push_param(&mut url, "container", &self.slot.name);
        push_param(&mut url, "timestamps", "true");
        if options.previous {
            push_param(&mut url, "previous", "true");
        } else if options.follow {
            push_param(&mut url, "follow", "true");
        }
        match resume {
            // The server's `sinceTime` has second resolution: ask from the start of the
            // boundary second and let the processor drop what it already has.
            Some(last) => {
                push_param(&mut url, "sinceTime", &rfc3339_seconds(last));
                if let Some(tail) = options.tail_lines {
                    push_param(&mut url, "tailLines", &tail.max(RESUME_TAIL).to_string());
                }
            }
            None => {
                match options.since {
                    Some(Since::Seconds(seconds)) => push_param(&mut url, "sinceSeconds", &seconds.max(1).to_string()),
                    Some(Since::Time(unix)) => {
                        push_param(&mut url, "sinceTime", &rfc3339_seconds(unix.saturating_mul(1_000_000_000)));
                    }
                    None => {}
                }
                if let Some(tail) = options.tail_lines {
                    push_param(&mut url, "tailLines", &tail.to_string());
                }
                if let Some(limit) = options.limit_bytes {
                    push_param(&mut url, "limitBytes", &limit.to_string());
                }
            }
        }
        url
    }

    /// What to do about the container as the pod describes it now.
    fn plan(&self, ctl: &Ctl, drained: Option<&Instance>, finished: bool) -> Plan {
        if ctl.pod_gone {
            return Plan::Park(StreamState::Ended(EndReason::PodDeleted));
        }
        if finished {
            return Plan::Park(StreamState::Ended(EndReason::Complete));
        }
        if self.options.previous {
            // Whether there is a previous instance is for the server to say.
            return Plan::Connect;
        }
        let over = |exit_code: i32, reason: &Arc<str>| {
            if drained == Some(&Instance::of(&ctl.info)) {
                Plan::Park(StreamState::Ended(EndReason::Terminated { exit_code, reason: reason.clone() }))
            } else {
                Plan::Connect
            }
        };
        match (&ctl.info.state, &ctl.info.last_termination) {
            (ContainerState::Running, _) => Plan::Connect,
            (ContainerState::Terminated { exit_code, reason }, _) => over(*exit_code, reason),
            // Crash-looping: the log of the instance that just died is what there is.
            (ContainerState::Waiting { .. } | ContainerState::NotStarted, Some(last)) => {
                over(last.exit_code, &last.reason)
            }
            (ContainerState::Waiting { reason }, None) => Plan::Park(StreamState::Waiting { reason: reason.clone() }),
            (ContainerState::NotStarted, None) => Plan::Park(StreamState::Waiting { reason: "".into() }),
        }
    }

    /// Reads the stream until it ends or the container is deselected.
    async fn pump(&mut self, stream: &mut ByteStream, processor: &mut Processor) -> End {
        loop {
            tokio::select! {
                biased;
                changed = self.ctl.changed() => {
                    if changed.is_err() {
                        return End::Closed;
                    }
                    if !self.ctl.borrow().active {
                        return End::Deactivated;
                    }
                }
                // Strict: a body that was cut off must not pass for one that ended.
                chunk = stream.chunk_strict() => match chunk {
                    Ok(Some(bytes)) => {
                        processor.feed(&bytes, &self.slot.inbox);
                        self.publish(processor);
                    }
                    Ok(None) => return End::Eof,
                    Err(error) => return End::Failed(error),
                },
            }
        }
    }

    /// Makes the processor's counters visible and wakes the flusher.
    fn publish(&self, processor: &Processor) {
        let tally = processor.tally();
        if tally.lines > 0 {
            self.slot.first_line.get_or_init(Instant::now);
        }
        self.slot.lines.store(tally.lines, Ordering::Relaxed);
        self.slot.bytes.store(tally.bytes, Ordering::Relaxed);
        self.slot.truncated.store(tally.truncated, Ordering::Relaxed);
        self.data.notify_one();
    }

    /// After a stream ended: whether the instance it followed is over, giving the pod watch
    /// up to [`SETTLE`] to say so. `None` when the session is gone.
    async fn instance_over(&mut self, instance: &Instance) -> Option<bool> {
        let deadline = Instant::now() + SETTLE;
        loop {
            {
                let ctl = self.ctl.borrow_and_update();
                if ctl.pod_gone || Instance::of(&ctl.info) != *instance || ctl.info.state != ContainerState::Running {
                    return Some(true);
                }
            }
            match tokio::time::timeout_at(deadline, self.ctl.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return None,
                Err(_) => return Some(false),
            }
        }
    }

    /// Sleeps, but not through a change of plans. False when the session is gone.
    async fn pause(&mut self, duration: Duration) -> bool {
        tokio::select! {
            () = tokio::time::sleep(duration) => true,
            changed = self.ctl.changed() => changed.is_ok(),
        }
    }
}

/// Runs until the session drops the sending side of `task.ctl`.
pub(crate) async fn run(mut task: StreamTask) {
    let mut processor = Processor::new();
    let mut backoff = Backoff::default();
    // The instance whose log has been read to its end.
    let mut drained: Option<Instance> = None;
    // The instance the last successful connection read from.
    let mut connected: Option<Instance> = None;
    // A read that does not follow has delivered everything.
    let mut finished = false;
    // A refusal that only a new selection may try again.
    let mut refused: Option<StreamState> = None;
    let mut retry = 0;
    let mut reread = 0;
    loop {
        let ctl = task.ctl.borrow_and_update().clone();
        if std::mem::replace(&mut retry, ctl.retry) != ctl.retry {
            refused = None;
        }
        if std::mem::replace(&mut reread, ctl.reread) != ctl.reread {
            // Asked for by a person who doubts the log is all there: read on from the last
            // line held (the lines the server repeats are dropped).
            drained = None;
            finished = false;
        }
        if !ctl.active {
            refused = None;
            task.set_state(StreamState::Idle);
            if task.ctl.changed().await.is_err() {
                return;
            }
            continue;
        }
        let plan = match &refused {
            Some(state) => Plan::Park(state.clone()),
            None => task.plan(&ctl, drained.as_ref(), finished),
        };
        if let Plan::Park(state) = plan {
            task.set_state(state);
            if task.ctl.changed().await.is_err() {
                return;
            }
            continue;
        }

        let instance = Instance::of(&ctl.info);
        if !matches!(task.slot.state(), StreamState::Reconnecting { .. }) {
            task.set_state(StreamState::Connecting);
        }
        let resume = processor.resume_point();
        let opened = Instant::now();
        let mut stream = match task.core.open_stream(&task.url(resume), "*/*").await {
            Ok(stream) => stream,
            Err(error) => {
                let retry_in = match classify_open_error(&error) {
                    OpenFailure::Waiting(reason) => {
                        task.set_state(StreamState::Waiting { reason });
                        WAITING_POLL
                    }
                    OpenFailure::Permanent(problem) => {
                        refused = Some(StreamState::Unavailable { problem, error });
                        continue;
                    }
                    OpenFailure::Transient => {
                        let (attempt, retry_in) = backoff.next();
                        task.set_state(StreamState::Reconnecting { error, attempt, retry_in });
                        retry_in
                    }
                };
                if !task.pause(retry_in).await {
                    return;
                }
                continue;
            }
        };
        if resume.is_some() {
            let restarted = connected.as_ref().is_some_and(|before| *before != instance);
            processor.begin_resume(if restarted { Marker::Restarted } else { Marker::Gap });
        }
        connected = Some(instance.clone());
        task.set_state(StreamState::Streaming);
        let end = task.pump(&mut stream, &mut processor).await;
        drop(stream);

        let error = match end {
            End::Closed => return,
            End::Deactivated => {
                processor.finish(false, &task.slot.inbox);
                task.publish(&processor);
                continue;
            }
            End::Eof if !task.follows() => {
                processor.finish(true, &task.slot.inbox);
                task.publish(&processor);
                finished = true;
                continue;
            }
            End::Eof => None,
            End::Failed(error) => Some(error),
        };
        // The log ends when its container does, provided the body itself ended as the server
        // meant it to. A connection that broke is a broken connection whatever the container
        // is doing: what it had not delivered is still to be fetched, so the instance is not
        // marked as read to its end and the stream is resumed.
        let over = if error.is_none() && task.follows() {
            match task.instance_over(&instance).await {
                Some(over) => over,
                None => return,
            }
        } else {
            false
        };
        processor.finish(over, &task.slot.inbox);
        task.publish(&processor);
        if over {
            drained = Some(instance);
            backoff.reset();
            continue;
        }
        let error = error.unwrap_or_else(|| {
            ApiError::new(ApiErrorKind::Network, None, "the log stream ended while the container is running")
        });
        if task.ctl.borrow().pod_gone {
            // Nothing is left to resume from; what was read is what there is.
            continue;
        }
        let (attempt, retry_in) = if opened.elapsed() >= QUICK_END {
            backoff.reset();
            (1, RESUME_DELAY)
        } else {
            backoff.next()
        };
        task.slot.reconnects.fetch_add(1, Ordering::Relaxed);
        task.set_state(StreamState::Reconnecting { error, attempt, retry_in });
        if !task.pause(retry_in).await {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::classify_status;

    fn status(code: u16, reason: &str, message: &str) -> ApiError {
        let body = serde_json::json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure", "message": message, "reason": reason, "code": code,
        });
        classify_status(code, body.to_string().as_bytes())
    }

    #[test]
    fn sorts_the_answers_to_a_log_request() {
        let cases = [
            (
                status(
                    400,
                    "BadRequest",
                    "container \"opensearch\" in pod \"logs-nodes-green-0\" is waiting to start: ContainerCreating",
                ),
                OpenFailure::Waiting("ContainerCreating".into()),
            ),
            (
                status(
                    400,
                    "BadRequest",
                    "container \"app\" in pod \"web-1\" is waiting to start: trying and failing to pull image",
                ),
                OpenFailure::Waiting("trying and failing to pull image".into()),
            ),
            (
                status(400, "BadRequest", "container \"app\" in pod \"web-1\" is waiting to start: PodInitializing"),
                OpenFailure::Waiting("PodInitializing".into()),
            ),
            (
                status(400, "BadRequest", "previous terminated container \"app\" in pod \"web-1\" not found"),
                OpenFailure::Permanent(LogProblem::NoPreviousInstance),
            ),
            (
                status(400, "BadRequest", "container nope is not valid for pod web-1"),
                OpenFailure::Permanent(LogProblem::ContainerNotFound),
            ),
            (
                status(
                    400,
                    "BadRequest",
                    "a container name must be specified for pod web-1, choose one of: [app istio-proxy]",
                ),
                OpenFailure::Permanent(LogProblem::ContainerNotFound),
            ),
            (status(400, "BadRequest", "invalid sinceTime"), OpenFailure::Permanent(LogProblem::Other)),
            (
                status(
                    403,
                    "Forbidden",
                    "pods \"web-1\" is forbidden: User \"jo\" cannot get resource \"pods/log\" in API group \"\" in the namespace \"prod\"",
                ),
                OpenFailure::Permanent(LogProblem::Forbidden),
            ),
            (status(401, "Unauthorized", "Unauthorized"), OpenFailure::Permanent(LogProblem::Unauthorized)),
            (status(404, "NotFound", "pods \"web-1\" not found"), OpenFailure::Permanent(LogProblem::PodNotFound)),
            (
                status(
                    500,
                    "InternalError",
                    "Get \"https://10.0.0.1:10250/containerLogs/prod/web-1/app\": dial tcp 10.0.0.1:10250: connect: connection refused",
                ),
                OpenFailure::Transient,
            ),
            (
                status(503, "ServiceUnavailable", "the server is currently unable to handle the request"),
                OpenFailure::Transient,
            ),
            (status(504, "Timeout", "request timed out"), OpenFailure::Transient),
            (ApiError::new(ApiErrorKind::Network, None, "connection reset"), OpenFailure::Transient),
            (
                ApiError::new(ApiErrorKind::Auth, None, "credential plugin failed"),
                OpenFailure::Permanent(LogProblem::Unauthorized),
            ),
            (ApiError::new(ApiErrorKind::Decode, None, "garbage"), OpenFailure::Permanent(LogProblem::Other)),
        ];
        for (error, expected) in cases {
            assert_eq!(classify_open_error(&error), expected, "{error:?}");
        }
    }

    #[test]
    fn every_state_reads_as_a_sentence() {
        let error = ApiError::new(ApiErrorKind::Other, Some(400), "the kubelet said no");
        let states = [
            (StreamState::Idle, "Not selected"),
            (
                StreamState::Waiting { reason: "ContainerCreating".into() },
                "Waiting for the container to start (ContainerCreating)",
            ),
            (StreamState::Waiting { reason: "".into() }, "Waiting for the container to start"),
            (StreamState::Streaming, "Streaming"),
            (
                StreamState::Reconnecting { error: error.clone(), attempt: 2, retry_in: Duration::from_secs(2) },
                "Reconnecting in 2s: the kubelet said no",
            ),
            (
                StreamState::Ended(EndReason::Terminated { exit_code: 137, reason: "OOMKilled".into() }),
                "Container exited with code 137 (OOMKilled)",
            ),
            (StreamState::Ended(EndReason::Complete), "End of log"),
            (StreamState::Ended(EndReason::PodDeleted), "The pod was deleted"),
            (
                StreamState::Unavailable { problem: LogProblem::Forbidden, error: error.clone() },
                "You are not allowed to read this pod's logs (pods/log is forbidden)",
            ),
            (
                StreamState::Unavailable { problem: LogProblem::NoPreviousInstance, error: error.clone() },
                "There is no previous instance of this container: it has not been restarted",
            ),
            (StreamState::Unavailable { problem: LogProblem::Other, error }, "the kubelet said no"),
        ];
        for (state, expected) in states {
            assert_eq!(state.describe(), expected);
        }
        assert!(StreamState::Streaming.is_live() && !StreamState::Idle.is_live());
    }
}
