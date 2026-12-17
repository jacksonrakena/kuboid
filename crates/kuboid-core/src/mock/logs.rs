// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! The mock's pod log endpoint: `GET /api/v1/namespaces/{ns}/pods/{pod}/log`.
//!
//! Every container of every pod has a log. Nothing is stored: line `k` of a container
//! instance is a pure function of the instance's seed and `k`, stamped
//! `start + k * interval` (plus a little jitter), so a stream costs no memory however long
//! it runs or however far behind its reader falls, and two requests for the same range see
//! the same bytes. That makes `tailLines`, `sinceTime`, resumption and `previous` exact.
//!
//! What a container writes is chosen, in this order, by
//!
//! 1. the pod annotation [`LOGS_ANNOTATION`] (`name=format@rate;other=format@rate`, rate in
//!    lines per second), which tests use to build pods with known logs;
//! 2. the container's name, for the containers of the demo OpenSearch pods
//!    (see [`OPENSEARCH_CONTAINERS`]);
//! 3. a hash of pod and container name, for everything else.
//!
//! Like the kubelet, a request is refused with `400 BadRequest` when the container has not
//! started (`... is waiting to start: ...`), has no previous instance, or is not in the pod.
//! Requests for pods in [`FORBIDDEN_NAMESPACE`] get `403`, so the "you may not read logs
//! here" state can be seen in the demo clusters.

use std::io::{self, Write as _};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::{
    Body, Fault, K, MockCluster, Shared, bad_request, fnv, gi, gs, method_not_allowed, mix, respond, rfc3339, status,
};
use crate::format::parse_rfc3339;

/// Pod annotation that sets what each container logs: `name=format@rate;name=format@rate`.
/// Formats: `plain`, `access`, `json`, `ecs`, `gcp`, `pino`, `audit`, `log4j`, `logfmt`,
/// `klog`, `fluent`, `init`. The rate is in lines per second and may be fractional or `0`.
pub const LOGS_ANNOTATION: &str = "demo.kuboid.dev/logs";

/// Pods in this namespace refuse log requests with `403 Forbidden`.
pub const FORBIDDEN_NAMESPACE: &str = "kube-node-lease";

/// How far back a log goes when the request asks for everything.
const HISTORY_LINES: u64 = 200_000;

/// Log streams open right now, and log requests received so far, over every mock cluster of
/// this process (see [`log_activity`]).
static OPEN_STREAMS: AtomicUsize = AtomicUsize::new(0);
static REQUESTS: AtomicU64 = AtomicU64::new(0);

/// `(log streams open right now, log requests received so far)` over every mock cluster this
/// process runs or has run. For a caller that has no [`MockCluster`] to ask (the app's
/// self-test, whose clusters belong to the demo provider): a stream left open by a view that
/// is gone shows here, and so does a stream that was opened again.
pub fn log_activity() -> (usize, u64) {
    (OPEN_STREAMS.load(Ordering::Relaxed), REQUESTS.load(Ordering::Relaxed))
}

/// Size at which buffered lines are handed to the connection.
const CHUNK: usize = 32 * 1024;

const NANOS: i64 = 1_000_000_000;

/// The containers of every demo OpenSearch pod besides `opensearch` itself:
/// `(name, image, format, lines per second)`. `audit-forwarder` is the noisy one; its rate
/// comes from `MockConfig::log_firehose_lines_per_second` instead.
pub(super) const OPENSEARCH_CONTAINERS: [(&str, &str, &str, f64); 6] = [
    ("metrics-exporter", "registry.example.com/prometheus-exporter:1.8.0", "logfmt", 2.0),
    ("log-shipper", "registry.example.com/fluent-bit:3.2.4", "fluent", 5.0),
    ("audit-forwarder", "registry.example.com/audit-forwarder:0.14.2", "audit", 0.0),
    ("security-proxy", "registry.example.com/security-proxy:2.6.1", "ecs", 50.0),
    ("config-reloader", "registry.example.com/config-reloader:0.9.3", "klog", 0.2),
    ("snapshot-agent", "registry.example.com/snapshot-agent:1.3.0", "pino", 1.0),
];

/// Lines per second of the `opensearch` container itself.
const OPENSEARCH_RATE: f64 = 20.0;

/// Adds the sidecars and the init container to an OpenSearch pod template.
pub(super) fn add_opensearch_containers(pod_spec: &mut Value) {
    if let Some(containers) = pod_spec.get_mut("containers").and_then(Value::as_array_mut) {
        for (name, image, ..) in OPENSEARCH_CONTAINERS {
            containers.push(json!({
                "name": name, "image": image, "imagePullPolicy": "IfNotPresent",
                "resources": {"requests": {"cpu": "50m", "memory": "64Mi"}, "limits": {"memory": "128Mi"}},
            }));
        }
    }
    pod_spec["initContainers"] = json!([{
        "name": "init-sysctl", "image": "registry.example.com/busybox:1.37", "imagePullPolicy": "IfNotPresent",
        "command": ["sh", "-c", "sysctl -w vm.max_map_count=262144"],
        "securityContext": {"privileged": true},
    }]);
}

/// `status` with an `initContainerStatuses` entry for every init container of `pod`: once
/// the pod is scheduled its init containers have run to completion.
pub(super) fn with_init_statuses(pod: &Value, mut status: Value, scheduled: bool, created: i64) -> Value {
    let init = pod.pointer("/spec/initContainers").and_then(Value::as_array).filter(|init| !init.is_empty());
    let (Some(init), true) = (init, scheduled) else { return status };
    let uid = fnv(0, &[gs(pod, "/metadata/uid")]);
    let statuses: Vec<Value> = init
        .iter()
        .map(|container| {
            let (name, image) = (gs(container, "/name"), gs(container, "/image"));
            let id = fnv(uid, &[name, "init"]);
            json!({
                "name": name, "image": image, "imageID": format!("{image}@sha256:{:016x}{:016x}", id, mix(id)),
                "containerID": format!("containerd://{:016x}{:016x}{:016x}{:016x}", mix(id ^ 3), mix(id ^ 4), mix(id ^ 5), mix(id ^ 6)),
                "ready": true, "started": false, "restartCount": 0, "lastState": {},
                "state": {"terminated": {
                    "exitCode": 0, "reason": "Completed",
                    "startedAt": rfc3339(created + 1), "finishedAt": rfc3339(created + 2),
                }},
            })
        })
        .collect();
    status["initContainerStatuses"] = Value::Array(statuses);
    status
}

// ---------------------------------------------------------------------------------------------
// State and test controls
// ---------------------------------------------------------------------------------------------

/// One log request the mock received, as the server understood it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRequest {
    pub namespace: String,
    pub pod: String,
    /// Empty when the request named no container.
    pub container: String,
    pub follow: bool,
    pub previous: bool,
    pub timestamps: bool,
    pub tail_lines: Option<u64>,
    pub since_seconds: Option<u64>,
    /// The `sinceTime` parameter as it was sent.
    pub since_time: Option<String>,
    pub limit_bytes: Option<u64>,
    /// HTTP status the request was answered with.
    pub status: u16,
}

/// Requests remembered for [`MockCluster::log_requests`].
const MAX_REMEMBERED: usize = 4096;

#[derive(Default)]
struct Inner {
    requests: Vec<LogRequest>,
    total: u64,
    fault: Option<Fault>,
    /// Responses still to be cut off, and after how many bytes of body.
    cut: Option<(u32, u64)>,
}

pub(super) struct LogState {
    inner: Mutex<Inner>,
    /// Bumped to make every open log stream abort its connection.
    drop_streams: watch::Sender<u64>,
    active: AtomicUsize,
}

impl Default for LogState {
    fn default() -> Self {
        Self { inner: Mutex::default(), drop_streams: watch::Sender::new(0), active: AtomicUsize::new(0) }
    }
}

impl LogState {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl MockCluster {
    /// Abruptly resets every open log stream (clients see a truncated body).
    pub fn drop_log_streams(&self) {
        self.shared.logs.drop_streams.send_modify(|generation| *generation += 1);
    }

    /// Cuts the next `count` log responses off after `after_bytes` bytes of body, wherever
    /// in a line that falls: the connection is reset without the body's proper end, which is
    /// what a client sees when a proxy or the network drops a download. A response shorter
    /// than that is not affected (but counts).
    pub fn cut_log_responses(&self, count: u32, after_bytes: u64) {
        self.shared.logs.inner().cut = (count > 0).then_some((count, after_bytes));
    }

    /// While `Some`, every log request fails with the fault.
    pub fn fail_log_requests(&self, fault: Option<Fault>) {
        self.shared.logs.inner().fault = fault;
    }

    /// The log requests received so far, oldest first (the most recent few thousand).
    pub fn log_requests(&self) -> Vec<LogRequest> {
        self.shared.logs.inner().requests.clone()
    }

    /// Log requests received so far.
    pub fn log_request_count(&self) -> u64 {
        self.shared.logs.inner().total
    }

    /// Log streams currently open.
    pub fn active_log_streams(&self) -> usize {
        self.shared.logs.active.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------------------------------
// What a container logs
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    /// `2026-12-17 10:11:12.345 INFO  [main] c.e.OrderService - message`
    Plain,
    /// An nginx access log: no level at all.
    Access,
    /// zap: `{"level":"info","ts":1765966272.345,"caller":..,"msg":..}`
    Json,
    /// Elastic Common Schema: `@timestamp`, `log.level`, `message`.
    Ecs,
    /// `severity`, `timestamp`, `message`.
    Gcp,
    /// pino: numeric `level`, `time` in epoch milliseconds, `msg`.
    Pino,
    /// A wide JSON record per audit event; the firehose.
    Audit,
    /// OpenSearch's log4j layout, with multi-line stack traces.
    Log4j,
    Logfmt,
    Klog,
    /// fluent-bit, with ANSI colours.
    Fluent,
    /// The few lines an init container prints.
    Init,
}

impl Format {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "plain" => Self::Plain,
            "access" => Self::Access,
            "json" => Self::Json,
            "ecs" => Self::Ecs,
            "gcp" => Self::Gcp,
            "pino" => Self::Pino,
            "audit" => Self::Audit,
            "log4j" => Self::Log4j,
            "logfmt" => Self::Logfmt,
            "klog" => Self::Klog,
            "fluent" => Self::Fluent,
            "init" => Self::Init,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Profile {
    format: Format,
    /// Lines per second.
    rate: f64,
}

impl Profile {
    /// Nanoseconds between lines; `None` for a container that logs nothing.
    fn interval(&self) -> Option<i64> {
        (self.rate > 0.0).then(|| ((NANOS as f64 / self.rate) as i64).max(1))
    }
}

/// What `container` of `pod` logs.
fn profile(shared: &Shared, pod: &Value, container: &str, init: bool) -> Profile {
    let annotated = gs(pod, "/metadata/annotations/demo.kuboid.dev~1logs").split(';').find_map(|entry| {
        let (name, spec) = entry.trim().split_once('=')?;
        let (format, rate) = spec.split_once('@').unwrap_or((spec, "1"));
        (name == container)
            .then_some(Profile { format: Format::parse(format.trim())?, rate: rate.trim().parse().ok()? })
    });
    if let Some(profile) = annotated {
        return profile;
    }
    if init {
        return Profile { format: Format::Init, rate: 5.0 };
    }
    let opensearch = !gs(pod, super::OS_CLUSTER_POINTER).is_empty();
    if opensearch && container == "opensearch" {
        return Profile { format: Format::Log4j, rate: OPENSEARCH_RATE };
    }
    if opensearch && let Some((name, _, format, rate)) = OPENSEARCH_CONTAINERS.iter().find(|c| c.0 == container) {
        let rate =
            if *name == "audit-forwarder" { f64::from(shared.world.cfg.log_firehose_lines_per_second) } else { *rate };
        return Profile { format: Format::parse(format).unwrap_or(Format::Plain), rate };
    }
    let h = fnv(shared.world.cfg.seed, &[gs(pod, "/metadata/generateName"), container]);
    const FORMATS: [Format; 8] = [
        Format::Plain,
        Format::Json,
        Format::Access,
        Format::Logfmt,
        Format::Klog,
        Format::Gcp,
        Format::Pino,
        Format::Ecs,
    ];
    const RATES: [f64; 6] = [0.2, 0.5, 1.0, 2.0, 5.0, 12.0];
    Profile { format: FORMATS[(h % 8) as usize], rate: RATES[((h >> 8) % 6) as usize] }
}

/// One run of a container: the stretch of time its log covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Instance {
    /// Unix nanoseconds of the first line.
    start: i64,
    /// Unix nanoseconds at which it stopped; `None` while it runs.
    end: Option<i64>,
    exit_code: i64,
    seed: u64,
}

/// The container's status entry and whether it is an init container; `None` when the pod has
/// no such container.
fn find_container<'a>(pod: &'a Value, container: &str) -> Option<(Option<&'a Value>, bool)> {
    const LISTS: [(&str, &str, bool); 3] = [
        ("/spec/containers", "/status/containerStatuses", false),
        ("/spec/initContainers", "/status/initContainerStatuses", true),
        ("/spec/ephemeralContainers", "/status/ephemeralContainerStatuses", false),
    ];
    let named = |list: &'a Value, pointer: &str| {
        list.pointer(pointer).and_then(Value::as_array).and_then(|all| all.iter().find(|c| gs(c, "/name") == container))
    };
    LISTS.iter().find_map(|(spec, statuses, init)| named(pod, spec).map(|_| (named(pod, statuses), *init)))
}

/// The instance a request reads, or the kubelet's reason for refusing.
fn instance(pod: &Value, container: &str, status: Option<&Value>, previous: bool) -> Result<Instance, String> {
    let pod_name = gs(pod, "/metadata/name");
    let waiting = |why: &str| format!("container \"{container}\" in pod \"{pod_name}\" is waiting to start: {why}");
    let Some(status) = status else { return Err(waiting("ContainerCreating")) };
    let seconds = |pointer: &str| parse_rfc3339(gs(status, pointer)).map(|secs| secs * NANOS);
    let base = fnv(fnv(0, &[gs(pod, "/metadata/uid")]), &[container]);
    let last = status.pointer("/lastState/terminated").map(|terminated| {
        let end = seconds("/lastState/terminated/finishedAt").unwrap_or(0);
        let start = seconds("/lastState/terminated/startedAt").unwrap_or(end - 40 * NANOS).min(end);
        Instance { start, end: Some(end), exit_code: gi(terminated, "/exitCode"), seed: mix(base ^ end as u64) }
    });
    if previous {
        return last
            .ok_or_else(|| format!("previous terminated container \"{container}\" in pod \"{pod_name}\" not found"));
    }
    if status.pointer("/state/running").is_some() {
        // A restarted container's log starts where the previous instance's ended.
        let started = seconds("/state/running/startedAt").unwrap_or(0);
        let start = last.and_then(|last| last.end).map_or(started, |ended| ended.max(started));
        return Ok(Instance { start, end: None, exit_code: 0, seed: mix(base ^ start as u64) });
    }
    if let Some(terminated) = status.pointer("/state/terminated") {
        let end = seconds("/state/terminated/finishedAt").unwrap_or(0);
        let start = seconds("/state/terminated/startedAt").unwrap_or(end).min(end);
        return Ok(Instance {
            start,
            end: Some(end),
            exit_code: gi(terminated, "/exitCode"),
            seed: mix(base ^ start as u64),
        });
    }
    if let Some(last) = last {
        return Ok(last);
    }
    Err(match gs(status, "/state/waiting/reason") {
        "ErrImagePull" => waiting("image can't be pulled"),
        "ImagePullBackOff" => waiting("trying and failing to pull image"),
        "" => format!("container \"{container}\" in pod \"{pod_name}\" is waiting to start - no logs yet"),
        reason => waiting(reason),
    })
}

fn now_nanos() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

/// Everything needed to write a container's lines.
struct Source {
    instance: Instance,
    format: Format,
    /// Nanoseconds between lines; `None` for a silent container.
    interval: Option<i64>,
    pod: Arc<str>,
    container: Arc<str>,
}

impl Source {
    /// Lines written up to `now`: line `k` exists once its whole slot of time has passed, so
    /// no line carries a timestamp in the future.
    fn available(&self, now: i64) -> u64 {
        let Some(interval) = self.interval else { return 0 };
        let until = self.instance.end.map_or(now, |end| end.min(now));
        ((until - self.instance.start).max(0) / interval) as u64
    }

    fn timestamp(&self, k: u64) -> i64 {
        let interval = self.interval.unwrap_or(NANOS);
        let jitter = (mix(self.instance.seed ^ k.rotate_left(32)) % (interval as u64 / 2 + 1)) as i64;
        self.instance.start + k as i64 * interval + jitter.min(interval - 1)
    }

    /// The first line stamped at or after `since`.
    fn first_since(&self, since: i64) -> u64 {
        let Some(interval) = self.interval else { return 0 };
        let k = ((since - self.instance.start).max(0) / interval) as u64;
        if self.timestamp(k) >= since { k } else { k + 1 }
    }

    /// When line `k` becomes available.
    fn due(&self, k: u64) -> i64 {
        self.instance.start + (k as i64 + 1) * self.interval.unwrap_or(NANOS)
    }

    /// The last line of an instance that died is its dying words.
    fn is_last_gasp(&self, k: u64) -> bool {
        self.instance.exit_code != 0 && self.instance.end.is_some_and(|end| k + 1 == self.available(end))
    }

    fn write(&self, out: &mut Vec<u8>, k: u64, timestamps: bool) {
        let ts = self.timestamp(k);
        let at = Clock::at(ts);
        if timestamps {
            let _ = write!(out, "{}T{}.{:09}Z ", at.date('-'), at.time(), at.nanos);
        }
        let h = mix(self.instance.seed ^ k);
        let line = Line { k, h, at: &at, ts, pod: &self.pod, container: &self.container, fatal: self.is_last_gasp(k) };
        match self.format {
            Format::Plain => line.plain(out),
            Format::Access => line.access(out),
            Format::Json => line.zap(out),
            Format::Ecs => line.ecs(out),
            Format::Gcp => line.gcp(out),
            Format::Pino => line.pino(out),
            Format::Audit => line.audit(out),
            Format::Log4j => line.log4j(out),
            Format::Logfmt => line.logfmt(out),
            Format::Klog => line.klog(out),
            Format::Fluent => line.fluent(out),
            Format::Init => line.init(out),
        }
        out.push(b'\n');
    }
}

// ---------------------------------------------------------------------------------------------
// Line generators
// ---------------------------------------------------------------------------------------------

/// A UTC wall-clock reading.
struct Clock {
    year: i64,
    month: u32,
    day: u32,
    secs_of_day: u32,
    nanos: u32,
}

impl Clock {
    fn at(unix_nanos: i64) -> Self {
        let (secs, nanos) = (unix_nanos.div_euclid(NANOS), unix_nanos.rem_euclid(NANOS) as u32);
        let (days, secs_of_day) = (secs.div_euclid(86_400), secs.rem_euclid(86_400) as u32);
        // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
        let z = days + 719_468;
        let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = yoe + era * 400 + i64::from(month <= 2);
        Self { year, month, day, secs_of_day, nanos }
    }

    /// `2026-12-17` with `separator` between the parts.
    fn date(&self, separator: char) -> String {
        format!("{:04}{separator}{:02}{separator}{:02}", self.year, self.month, self.day)
    }

    /// `10:11:12`
    fn time(&self) -> String {
        let s = self.secs_of_day;
        format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    }

    fn millis(&self) -> u32 {
        self.nanos / 1_000_000
    }

    fn micros(&self) -> u32 {
        self.nanos / 1000
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Severity {
    Debug,
    Info,
    Warn,
    Error,
}

struct Line<'a> {
    k: u64,
    h: u64,
    at: &'a Clock,
    ts: i64,
    pod: &'a str,
    container: &'a str,
    fatal: bool,
}

const INDICES: [&str; 4] = ["logs", "metrics", "traces", "audit"];
const USERS: [&str; 5] = ["svc-ingest", "svc-dashboards", "svc-alerting", "admin", "svc-snapshots"];
const PATHS: [&str; 6] = ["/_bulk", "/_search", "/_cluster/health", "/_cat/indices", "/_msearch", "/_nodes/stats"];
const METHODS: [&str; 6] = ["POST", "POST", "GET", "GET", "POST", "GET"];

impl Line<'_> {
    /// Mostly informational, with the odd warning and error.
    fn severity(&self) -> Severity {
        if self.fatal {
            return Severity::Error;
        }
        match self.h % 200 {
            0..3 => Severity::Error,
            3..12 => Severity::Warn,
            12..30 => Severity::Debug,
            _ => Severity::Info,
        }
    }

    fn pick<T: Copy>(&self, salt: u32, from: &[T]) -> T {
        from[((self.h >> (8 + salt % 5 * 9)) % from.len() as u64) as usize]
    }

    /// A number in `0..below` that differs per line and per `salt`.
    fn number(&self, salt: u64, below: u64) -> u64 {
        mix(self.h ^ salt) % below.max(1)
    }

    fn index(&self) -> String {
        format!("{}-{}", self.pick(1, &INDICES), self.at.date('.'))
    }

    fn plain(&self, out: &mut Vec<u8>) {
        let (at, k) = (self.at, self.k);
        let _ = write!(out, "{} {}.{:03} ", at.date('-'), at.time(), at.millis());
        let _ = match self.severity() {
            _ if self.fatal => write!(out, "FATAL [main] c.e.Application - Unrecoverable error, shutting down seq={k}"),
            Severity::Error => write!(
                out,
                "ERROR [worker-{}] c.e.OrderService - Failed to process order {}: upstream timed out after 30000 ms seq={k}",
                self.number(1, 8),
                self.number(2, 1_000_000)
            ),
            Severity::Warn => {
                write!(
                    out,
                    "WARN  [worker-{}] c.e.RetryPolicy - Retrying request, attempt {} of 5 seq={k}",
                    self.number(1, 8),
                    1 + self.number(2, 4)
                )
            }
            Severity::Debug => write!(
                out,
                "DEBUG [scheduler-1] c.e.CacheRefresher - Cache refreshed, {} entries seq={k}",
                self.number(1, 5000)
            ),
            Severity::Info => write!(
                out,
                "INFO  [worker-{}] c.e.OrderService - Processed order {} in {} ms seq={k}",
                self.number(1, 8),
                self.number(2, 1_000_000),
                1 + self.number(3, 250)
            ),
        };
    }

    fn access(&self, out: &mut Vec<u8>) {
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        const STATUSES: [u16; 8] = [200, 200, 200, 200, 204, 304, 404, 502];
        let at = self.at;
        let _ = write!(
            out,
            "10.{}.{}.{} - - [{:02}/{}/{:04}:{} +0000] \"{} /api/v1/items/{} HTTP/1.1\" {} {} \"-\" \"kube-probe/1.35\" seq={}",
            32 + self.number(1, 64),
            self.number(2, 256),
            1 + self.number(3, 254),
            at.day,
            MONTHS[(at.month as usize + 11) % 12],
            at.year,
            at.time(),
            self.pick(2, &METHODS),
            self.number(4, 5000),
            self.pick(3, &STATUSES),
            self.number(5, 20_000),
            self.k
        );
    }

    fn zap(&self, out: &mut Vec<u8>) {
        let (k, secs) = (self.k, self.ts as f64 / NANOS as f64);
        let _ = match self.severity() {
            _ if self.fatal => write!(
                out,
                r#"{{"level":"fatal","ts":{secs:.6},"caller":"cmd/main.go:71","msg":"unrecoverable error, exiting","seq":{k},"error":"listen tcp :8080: bind: address already in use"}}"#
            ),
            Severity::Error => write!(
                out,
                r#"{{"level":"error","ts":{secs:.6},"caller":"server/handler.go:132","msg":"request failed","seq":{k},"method":"{}","path":"/api/v1/items/{}","status":502,"error":"upstream connect error: connection refused","stacktrace":"example.com/app/server.(*Handler).ServeHTTP\n\t/src/server/handler.go:132\nnet/http.serverHandler.ServeHTTP\n\t/usr/local/go/src/net/http/server.go:3210"}}"#,
                self.pick(2, &METHODS),
                self.number(1, 5000)
            ),
            severity => write!(
                out,
                r#"{{"level":"{}","ts":{secs:.6},"caller":"server/handler.go:88","msg":"{}","seq":{k},"method":"{}","path":"/api/v1/items/{}","status":{},"duration":{:.4}}}"#,
                match severity {
                    Severity::Warn => "warn",
                    Severity::Debug => "debug",
                    _ => "info",
                },
                if severity == Severity::Warn { "slow request" } else { "request handled" },
                self.pick(2, &METHODS),
                self.number(1, 5000),
                if severity == Severity::Warn { 429 } else { 200 },
                self.number(2, 900) as f64 / 1000.0
            ),
        };
    }

    fn ecs(&self, out: &mut Vec<u8>) {
        let (at, k) = (self.at, self.k);
        let which = self.number(7, 6) as usize;
        let _ = write!(
            out,
            r#"{{"@timestamp":"{}T{}.{:03}Z","log.level":"{}","message":"{}","ecs.version":"1.2.0","service.name":"{}","seq":{k},"http":{{"request":{{"method":"{}"}},"response":{{"status_code":{}}}}},"url.path":"{}","user.name":"{}","event.duration":{}"#,
            at.date('-'),
            at.time(),
            at.millis(),
            match self.severity() {
                Severity::Error => "ERROR",
                Severity::Warn => "WARN",
                Severity::Debug => "DEBUG",
                Severity::Info => "INFO",
            },
            match self.severity() {
                Severity::Error => "upstream request failed",
                Severity::Warn => "authentication failed",
                Severity::Debug => "tls session resumed",
                Severity::Info => "request proxied",
            },
            self.container,
            METHODS[which],
            match self.severity() {
                Severity::Error => 503,
                Severity::Warn => 401,
                _ => 200,
            },
            PATHS[which],
            self.pick(4, &USERS),
            1000 * (1 + self.number(3, 90_000))
        );
        if self.severity() == Severity::Error {
            let _ = write!(
                out,
                r#","error.type":"java.net.ConnectException","error.message":"Connection refused: localhost/127.0.0.1:9200","error.stack_trace":"java.net.ConnectException: Connection refused: localhost/127.0.0.1:9200\n\tat io.netty.channel.nio.AbstractNioChannel$AbstractNioUnsafe.finishConnect(AbstractNioChannel.java:337)\n\tat io.netty.channel.nio.NioEventLoop.processSelectedKey(NioEventLoop.java:776)\n\tat java.base/java.lang.Thread.run(Thread.java:1583)""#
            );
        }
        out.push(b'}');
    }

    fn gcp(&self, out: &mut Vec<u8>) {
        let (at, k) = (self.at, self.k);
        let _ = write!(
            out,
            r#"{{"severity":"{}","timestamp":"{}T{}.{:06}Z","message":"{}","seq":{k},"httpRequest":{{"requestMethod":"{}","requestUrl":"/v1/items/{}","status":{}}},"logging.googleapis.com/labels":{{"pod":"{}"}}}}"#,
            match self.severity() {
                Severity::Error => "ERROR",
                Severity::Warn => "WARNING",
                Severity::Debug => "DEBUG",
                Severity::Info => "INFO",
            },
            at.date('-'),
            at.time(),
            at.micros(),
            match self.severity() {
                Severity::Error => "backend unavailable",
                Severity::Warn => "quota nearly exhausted",
                Severity::Debug => "cache hit",
                Severity::Info => "request completed",
            },
            self.pick(2, &METHODS),
            self.number(1, 5000),
            if self.severity() == Severity::Error { 503 } else { 200 },
            self.pod
        );
    }

    fn pino(&self, out: &mut Vec<u8>) {
        let (k, millis) = (self.k, self.ts / 1_000_000);
        let _ = write!(
            out,
            r#"{{"level":{},"time":{millis},"pid":17,"hostname":"{}","name":"{}","msg":"{}","seq":{k},"repository":"s3-backups""#,
            match self.severity() {
                Severity::Error => 50,
                Severity::Warn => 40,
                Severity::Debug => 20,
                Severity::Info => 30,
            },
            self.pod,
            self.container,
            match self.severity() {
                Severity::Error => "snapshot status check failed",
                Severity::Warn => "snapshot is taking longer than expected",
                Severity::Debug => "polling repository",
                Severity::Info => "snapshot status checked",
            }
        );
        let _ = match self.severity() {
            Severity::Error => write!(
                out,
                r#","err":{{"type":"RepositoryException","message":"[s3-backups] could not read repository data","stack":"RepositoryException: [s3-backups] could not read repository data\n    at SnapshotClient.status (/app/lib/client.js:88:13)\n    at async Agent.tick (/app/lib/agent.js:41:7)"}}}}"#
            ),
            _ => write!(
                out,
                r#","state":"{}","shards":{{"total":{},"failed":0}},"duration_ms":{}}}"#,
                if self.severity() == Severity::Warn { "IN_PROGRESS" } else { "SUCCESS" },
                6 + self.number(1, 30),
                self.number(2, 4000)
            ),
        };
    }

    fn audit(&self, out: &mut Vec<u8>) {
        const CATEGORIES: [&str; 5] =
            ["INDEX_EVENT", "GRANTED_PRIVILEGES", "AUTHENTICATED", "INDEX_EVENT", "COMPLIANCE_DOC_WRITE"];
        let (at, k) = (self.at, self.k);
        let (level, msg) = match self.h % 400 {
            0 => ("error", "audit event rejected by sink"),
            1..9 => ("warn", "audit event delayed"),
            _ => ("info", "audit event forwarded"),
        };
        let _ = write!(
            out,
            r#"{{"ts":"{}T{}.{:06}Z","level":"{level}","logger":"audit.forwarder","msg":"{msg}","seq":{k},"category":"{}","user":"{}-{}","index":"{}","shard":{},"bytes":{},"took_ms":{},"node":"{}","trace_id":"{:016x}"}}"#,
            at.date('-'),
            at.time(),
            at.micros(),
            self.pick(1, &CATEGORIES),
            self.pick(2, &USERS),
            self.number(1, 12),
            self.index(),
            self.number(2, 12),
            64 + self.number(3, 8000),
            self.number(4, 40),
            self.pod,
            mix(self.h)
        );
    }

    /// Every [`TRACE_PERIOD`] lines there is a failure with a stack trace.
    fn log4j(&self, out: &mut Vec<u8>) {
        const TRACE_PERIOD: u64 = 120;
        const TRACE_AT: u64 = 100;
        const FRAMES: [&str; 9] = [
            "org.opensearch.index.engine.InternalEngine.planIndexingAsPrimary(InternalEngine.java:1081)",
            "org.opensearch.index.engine.InternalEngine.indexingStrategyForOperation(InternalEngine.java:1010)",
            "org.opensearch.index.engine.InternalEngine.index(InternalEngine.java:880)",
            "org.opensearch.index.shard.IndexShard.index(IndexShard.java:1139)",
            "org.opensearch.index.shard.IndexShard.applyIndexOperation(IndexShard.java:1084)",
            "org.opensearch.action.bulk.TransportShardBulkAction.executeBulkItemRequest(TransportShardBulkAction.java:625)",
            "org.opensearch.transport.TcpTransport.handleException(TcpTransport.java:790)",
            "org.opensearch.common.util.concurrent.ThreadContext$ContextPreservingRunnable.run(ThreadContext.java:916)",
            "java.base/java.lang.Thread.run(Thread.java:1583)",
        ];
        let (at, k) = (self.at, self.k);
        let frame = |out: &mut Vec<u8>, n: u64| {
            let _ = write!(out, "\tat {} ~[opensearch-2.19.1.jar:2.19.1]", FRAMES[(n % 9) as usize]);
        };
        match (k % TRACE_PERIOD).checked_sub(TRACE_AT) {
            Some(1) => {
                let _ = write!(
                    out,
                    "org.opensearch.index.engine.VersionConflictEngineException: [{:x}]: version conflict, required seqNo [{}], primary term [2]. current document has seqNo [{}] and primary term [2]",
                    self.h & 0xFFFF_FFFF,
                    self.number(1, 900),
                    900 + self.number(2, 900)
                );
                return;
            }
            Some(n @ 2..=7) => return frame(out, n - 2),
            Some(8) => return out.extend_from_slice(b"Caused by: java.io.IOException: Connection reset by peer"),
            Some(n @ 9..=11) => return frame(out, n - 3),
            Some(12) => return out.extend_from_slice(b"\t... 23 more"),
            _ => {}
        }
        let head = |out: &mut Vec<u8>, level: &str, logger: &str| {
            let _ = write!(
                out,
                "[{}T{},{:03}][{level:<5}][{logger:<25}] [{}] ",
                at.date('-'),
                at.time(),
                at.millis(),
                self.pod
            );
        };
        if k % TRACE_PERIOD == TRACE_AT {
            head(out, "ERROR", "o.o.a.b.TransportShardBulkAction");
            let _ =
                write!(out, "[{}][{}] failed to execute bulk item (index) seq={k}", self.index(), self.number(1, 6));
            return;
        }
        let _ = match self.severity() {
            _ if self.fatal => {
                head(out, "ERROR", "o.o.b.OpenSearchUncaughtExceptionHandler");
                write!(
                    out,
                    "fatal error in thread [main], exiting: java.lang.OutOfMemoryError: Java heap space seq={k}"
                )
            }
            Severity::Error => {
                head(out, "ERROR", "o.o.t.TransportService");
                write!(
                    out,
                    "failed to send ping to [{{{}}}{{10.42.{}.{}:9300}}], connection timed out seq={k}",
                    self.pod,
                    self.number(1, 64),
                    self.number(2, 255)
                )
            }
            Severity::Warn => {
                head(out, "WARN", "o.o.m.j.JvmGcMonitorService");
                write!(
                    out,
                    "[gc][{}] overhead, spent [{}ms] collecting in the last [1s] seq={k}",
                    self.k / 7,
                    300 + self.number(1, 600)
                )
            }
            Severity::Debug => {
                head(out, "DEBUG", "o.o.i.s.IndexShard");
                write!(
                    out,
                    "[{}][{}] primary-replica resync completed with 0 operations seq={k}",
                    self.index(),
                    self.number(1, 6)
                )
            }
            Severity::Info => match self.number(9, 3) {
                0 => {
                    head(out, "INFO", "o.o.c.m.MetadataMappingService");
                    write!(out, "[{}/{:016x}] update_mapping [_doc] seq={k}", self.index(), mix(self.h ^ 5))
                }
                1 => {
                    head(out, "INFO", "o.o.i.s.s.query");
                    write!(
                        out,
                        "[{}][{}] took[{}ms], took_millis[{}], total_hits[{} hits], search_type[QUERY_THEN_FETCH], source[{{\"query\":{{\"match_all\":{{}}}}}}] seq={k}",
                        self.index(),
                        self.number(1, 6),
                        self.number(2, 3000),
                        self.number(2, 3000),
                        self.number(3, 10_000)
                    )
                }
                _ => {
                    head(out, "INFO", "o.o.c.r.a.AllocationService");
                    write!(
                        out,
                        "Cluster health status changed from [YELLOW] to [GREEN] (reason: [shards started [[{}][{}]]]). seq={k}",
                        self.index(),
                        self.number(1, 6)
                    )
                }
            },
        };
    }

    fn logfmt(&self, out: &mut Vec<u8>) {
        let (at, k) = (self.at, self.k);
        let _ = write!(
            out,
            "ts={}T{}.{:03}Z caller=collector.go:{} ",
            at.date('-'),
            at.time(),
            at.millis(),
            100 + self.number(1, 200)
        );
        let _ = match self.severity() {
            Severity::Error => {
                write!(out, "level=error msg=\"Failed to scrape node stats\" err=\"context deadline exceeded\" seq={k}")
            }
            Severity::Warn => write!(
                out,
                "level=warn msg=\"Scrape was slow\" duration_seconds={:.3} seq={k}",
                2.0 + self.number(2, 4000) as f64 / 1000.0
            ),
            Severity::Debug => write!(out, "level=debug msg=\"Collector registered\" collector=indices seq={k}"),
            Severity::Info => write!(
                out,
                "level=info msg=\"Scrape complete\" target=http://localhost:9200{} duration_seconds={:.3} seq={k}",
                self.pick(1, &PATHS),
                self.number(2, 400) as f64 / 1000.0
            ),
        };
    }

    fn klog(&self, out: &mut Vec<u8>) {
        let (at, k) = (self.at, self.k);
        let letter = match self.severity() {
            Severity::Error => 'E',
            Severity::Warn => 'W',
            _ => 'I',
        };
        let _ = write!(
            out,
            "{letter}{:02}{:02} {}.{:06}       1 reloader.go:{}] ",
            at.month,
            at.day,
            at.time(),
            at.micros(),
            100 + self.number(1, 300)
        );
        let _ = match self.severity() {
            Severity::Error => write!(
                out,
                "\"Failed to reload configuration\" err=\"Post \\\"http://localhost:9200/_reload\\\": EOF\" seq={k}"
            ),
            Severity::Warn => write!(out, "\"Configuration checksum unchanged, skipping reload\" seq={k}"),
            _ => write!(
                out,
                "\"Configuration reloaded\" path=\"/usr/share/opensearch/config/opensearch.yml\" checksum=\"{:08x}\" seq={k}",
                self.h & 0xFFFF_FFFF
            ),
        };
    }

    fn fluent(&self, out: &mut Vec<u8>) {
        let (at, k) = (self.at, self.k);
        let (colour, level) = match self.severity() {
            Severity::Error => (91, "error"),
            Severity::Warn => (93, " warn"),
            Severity::Debug => (96, "debug"),
            Severity::Info => (92, " info"),
        };
        let _ =
            write!(out, "\x1b[1m[\x1b[0m{} {}\x1b[1m]\x1b[0m [\x1b[{colour}m{level}\x1b[0m] ", at.date('/'), at.time());
        let _ = match self.severity() {
            Severity::Error => write!(
                out,
                "[output:opensearch:opensearch.0] HTTP status=429 URI=/_bulk, response: too many requests seq={k}"
            ),
            Severity::Warn => write!(
                out,
                "[engine] failed to flush chunk '1-{}.{}.flb', retry in {} seconds: task_id={}, input=tail.0 > output=opensearch.0 (out_id=0) seq={k}",
                self.ts / NANOS,
                self.number(1, 999_999_999),
                4 + self.number(2, 60),
                self.number(3, 16)
            ),
            Severity::Debug => {
                write!(out, "[input:tail:tail.0] inode={} file has been rotated seq={k}", self.number(1, 9_000_000))
            }
            Severity::Info => {
                write!(
                    out,
                    "[output:opensearch:opensearch.0] HTTP status=200 URI=/_bulk, flushed {} records seq={k}",
                    1 + self.number(1, 2000)
                )
            }
        };
    }

    fn init(&self, out: &mut Vec<u8>) {
        const STEPS: [&str; 5] = [
            "+ sysctl -w vm.max_map_count=262144",
            "vm.max_map_count = 262144",
            "+ ulimit -n 65536",
            "+ chown -R 1000:1000 /usr/share/opensearch/data",
            "init complete",
        ];
        out.extend_from_slice(STEPS[(self.k % 5) as usize].as_bytes());
    }
}

// ---------------------------------------------------------------------------------------------
// The endpoint
// ---------------------------------------------------------------------------------------------

/// The query parameters of a log request.
#[derive(Default)]
struct Query {
    container: String,
    follow: bool,
    previous: bool,
    timestamps: bool,
    tail_lines: Option<u64>,
    since_seconds: Option<u64>,
    since_time: Option<String>,
    limit_bytes: Option<u64>,
}

impl Query {
    fn parse(query: Option<&str>) -> Result<Self, String> {
        let mut q = Self::default();
        for (key, value) in form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
            let truthy = matches!(&*value, "true" | "1");
            let number = || value.parse::<u64>().map(Some).map_err(|_| format!("invalid value for {key}: {value:?}"));
            match &*key {
                "container" => q.container = value.into_owned(),
                "follow" => q.follow = truthy,
                "previous" => q.previous = truthy,
                "timestamps" => q.timestamps = truthy,
                "tailLines" => q.tail_lines = number()?,
                "sinceSeconds" => q.since_seconds = number()?,
                "limitBytes" => q.limit_bytes = number()?,
                "sinceTime" => q.since_time = Some(value.into_owned()),
                _ => {}
            }
        }
        Ok(q)
    }
}

/// What it takes to send one log: resolved while the request is answered.
struct Stream {
    source: Source,
    /// The next line to send.
    next: u64,
    follow: bool,
    timestamps: bool,
    limit_bytes: Option<u64>,
    namespace: String,
    previous: bool,
    /// Fault injection: reset the connection after this many bytes of body.
    cut_after: Option<u64>,
}

pub(super) fn serve(shared: &Arc<Shared>, req: &Request<Incoming>, ns: &str, pod: &str) -> Response<Body> {
    if req.method() != Method::GET {
        return method_not_allowed();
    }
    let query = match Query::parse(req.uri().query()) {
        Ok(query) => query,
        Err(message) => return bad_request(&message),
    };
    let (response, stream) = match open(shared, ns, pod, &query) {
        Ok(mut stream) => {
            {
                let mut inner = shared.logs.inner();
                if let Some((left, after)) = inner.cut {
                    stream.cut_after = Some(after);
                    inner.cut = (left > 1).then_some((left - 1, after));
                }
            }
            let (tx, rx) = mpsc::channel(4);
            (respond(StatusCode::OK, "text/plain", Body::Stream(rx)), Some((stream, tx)))
        }
        Err(response) => (response, None),
    };
    {
        let mut inner = shared.logs.inner();
        inner.total += 1;
        REQUESTS.fetch_add(1, Ordering::Relaxed);
        if inner.requests.len() >= MAX_REMEMBERED {
            inner.requests.remove(0);
        }
        inner.requests.push(LogRequest {
            namespace: ns.to_owned(),
            pod: pod.to_owned(),
            container: query.container.clone(),
            follow: query.follow,
            previous: query.previous,
            timestamps: query.timestamps,
            tail_lines: query.tail_lines,
            since_seconds: query.since_seconds,
            since_time: query.since_time.clone(),
            limit_bytes: query.limit_bytes,
            status: response.status().as_u16(),
        });
    }
    if let Some((stream, tx)) = stream {
        // Counted before the response goes out, so a client that sees the stream open is counted.
        shared.logs.active.fetch_add(1, Ordering::Relaxed);
        OPEN_STREAMS.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(run(StreamGuard(shared.clone()), stream, tx));
    }
    response
}

/// Validates a request the way the API server and the kubelet do, in their order.
fn open(shared: &Arc<Shared>, ns: &str, pod_name: &str, query: &Query) -> Result<Stream, Response<Body>> {
    let fault = shared.logs.inner().fault;
    if let Some(fault) = fault {
        return Err(fault.response(None, "get", Some(ns)));
    }
    if ns == FORBIDDEN_NAMESPACE {
        let message = format!(
            "pods \"{pod_name}\" is forbidden: User \"system:serviceaccount:demo:kuboid\" cannot get resource \"pods/log\" in API group \"\" in the namespace \"{ns}\""
        );
        return Err(status(403, "Forbidden", &message, json!({"name": pod_name, "kind": "pods"})));
    }
    let Some(obj) = shared.state().get(K::Pod, ns, pod_name).cloned() else {
        let message = format!("pods \"{pod_name}\" not found");
        return Err(status(404, "NotFound", &message, json!({"name": pod_name, "kind": "pods"})));
    };
    let pod = obj.json(&shared.world);
    let names = |pointer: &str| -> Vec<&str> {
        pod.pointer(pointer)
            .and_then(Value::as_array)
            .map(|all| all.iter().map(|c| gs(c, "/name")).collect())
            .unwrap_or_default()
    };
    let container = match (query.container.as_str(), names("/spec/containers").as_slice()) {
        ("", [only]) => *only,
        ("", regular) => {
            let mut message = format!(
                "a container name must be specified for pod {pod_name}, choose one of: [{}]",
                regular.join(" ")
            );
            let init = names("/spec/initContainers");
            if !init.is_empty() {
                message.push_str(&format!(" or one of the init containers: [{}]", init.join(" ")));
            }
            return Err(bad_request(&message));
        }
        (named, _) => named,
    };
    let Some((container_status, init)) = find_container(pod, container) else {
        return Err(bad_request(&format!("container {container} is not valid for pod {pod_name}")));
    };
    let instance =
        instance(pod, container, container_status, query.previous).map_err(|message| bad_request(&message))?;
    let profile = profile(shared, pod, container, init);
    let source = Source {
        instance,
        format: profile.format,
        interval: profile.interval(),
        pod: pod_name.into(),
        container: container.into(),
    };

    let now = now_nanos();
    let available = source.available(now);
    let mut next = available.saturating_sub(HISTORY_LINES);
    if let Some(tail) = query.tail_lines {
        next = next.max(available.saturating_sub(tail));
    }
    let since = match (&query.since_time, query.since_seconds) {
        (Some(time), _) => match parse_rfc3339(time) {
            Some(secs) => Some(secs * NANOS),
            None => return Err(bad_request(&format!("invalid sinceTime: {time:?}"))),
        },
        (None, Some(secs)) => Some(now - i64::try_from(secs).unwrap_or(i64::MAX / NANOS).saturating_mul(NANOS)),
        (None, None) => None,
    };
    if let Some(since) = since {
        next = next.max(source.first_since(since));
    }
    Ok(Stream {
        source,
        next,
        follow: query.follow,
        timestamps: query.timestamps,
        limit_bytes: query.limit_bytes,
        namespace: ns.to_owned(),
        previous: query.previous,
        cut_after: None,
    })
}

/// Decrements the open-stream gauge when a stream task ends, however it ends.
struct StreamGuard(Arc<Shared>);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.logs.active.fetch_sub(1, Ordering::Relaxed);
        OPEN_STREAMS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Whether the instance being streamed is still the container's current one.
fn still_current(shared: &Shared, stream: &Stream) -> bool {
    let Some(obj) = shared.state().get(K::Pod, &stream.namespace, &stream.source.pod).cloned() else { return false };
    let pod = obj.json(&shared.world);
    find_container(pod, &stream.source.container)
        .and_then(|(status, _)| instance(pod, &stream.source.container, status, stream.previous).ok())
        .is_some_and(|current| current == stream.source.instance)
}

async fn run(guard: StreamGuard, mut stream: Stream, tx: mpsc::Sender<io::Result<Bytes>>) {
    let shared = &guard.0;
    let mut changed = shared.changed.subscribe();
    let mut dropped = shared.logs.drop_streams.subscribe();
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK + 1024);
    let mut budget = stream.limit_bytes;
    let mut cut = stream.cut_after;
    loop {
        // Everything written so far, a chunk at a time: a slow reader holds the task here,
        // and the lines it has not read yet do not exist anywhere.
        loop {
            let available = stream.source.available(now_nanos());
            if stream.next >= available {
                break;
            }
            while stream.next < available && buf.len() < CHUNK {
                stream.source.write(&mut buf, stream.next, stream.timestamps);
                stream.next += 1;
            }
            let mut done = false;
            if let Some(left) = &mut budget {
                done = buf.len() as u64 >= *left;
                buf.truncate((*left).min(buf.len() as u64) as usize);
                *left -= buf.len() as u64;
            }
            if let Some(left) = &mut cut {
                if buf.len() as u64 >= *left {
                    buf.truncate(*left as usize);
                    if !buf.is_empty() && tx.send(Ok(Bytes::copy_from_slice(&buf))).await.is_err() {
                        return;
                    }
                    // Let what was sent reach the client before the connection goes.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let _ = tx
                        .send(Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "log response cut off by fault injection",
                        )))
                        .await;
                    return;
                }
                *left -= buf.len() as u64;
            }
            if !buf.is_empty() {
                let chunk = Bytes::copy_from_slice(&buf);
                buf.clear();
                if tx.send(Ok(chunk)).await.is_err() {
                    return;
                }
            }
            if done {
                return;
            }
        }
        if !stream.follow || stream.source.instance.end.is_some() {
            // Dropping `tx` ends the chunked body cleanly.
            return;
        }
        let wait = match stream.source.interval {
            Some(_) => Duration::from_nanos((stream.source.due(stream.next) - now_nanos()).max(0) as u64),
            None => Duration::from_secs(3600),
        };
        tokio::select! {
            // Lines are sent in batches no finer than this, as a kubelet's are.
            _ = tokio::time::sleep(wait.max(Duration::from_millis(10))) => {}
            _ = changed.changed() => {
                // The container stopped or restarted, or the pod went away: the log ends.
                if !still_current(shared, &stream) {
                    return;
                }
            }
            _ = dropped.changed() => {
                // An error mid-body makes hyper reset the connection without the final chunk.
                let _ = tx.send(Err(io::Error::new(io::ErrorKind::ConnectionAborted, "log stream dropped by fault injection"))).await;
                return;
            }
            _ = tx.closed() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(format: Format, rate: f64, end: Option<i64>, exit_code: i64) -> Source {
        let profile = Profile { format, rate };
        Source {
            instance: Instance { start: 1_800_000_000 * NANOS, end, exit_code, seed: 7 },
            format,
            interval: profile.interval(),
            pod: "logs-nodes-green-0".into(),
            container: "c".into(),
        }
    }

    fn lines(source: &Source, range: std::ops::Range<u64>, timestamps: bool) -> Vec<String> {
        let mut out = Vec::new();
        range.for_each(|k| source.write(&mut out, k, timestamps));
        String::from_utf8(out).expect("utf-8").lines().map(str::to_owned).collect()
    }

    #[test]
    fn clock_reads_civil_time() {
        let at = Clock::at(1_797_502_272 * NANOS + 123_456_789);
        assert_eq!(
            (at.date('-'), at.time(), at.millis(), at.micros()),
            ("2026-12-17".to_owned(), "10:11:12".to_owned(), 123, 123_456)
        );
        let at = Clock::at(951_782_400 * NANOS);
        assert_eq!((at.date('/'), at.time()), ("2000/02/29".to_owned(), "00:00:00".to_owned()));
    }

    #[test]
    fn lines_are_deterministic_ordered_and_never_in_the_future() {
        for rate in [0.2, 7.0, 2000.0, 250_000.0] {
            let source = source(Format::Audit, rate, None, 0);
            let now = source.instance.start + 90 * NANOS;
            let available = source.available(now);
            assert!(available > 0);
            let first = available.saturating_sub(5000);
            let mut previous = i64::MIN;
            for k in first..available {
                let ts = source.timestamp(k);
                assert!(ts > previous && ts <= now, "line {k} at rate {rate}");
                previous = ts;
            }
            assert!(source.due(available) > now);
            assert_eq!(lines(&source, first..first + 20, true), lines(&source, first..first + 20, true));
            // `first_since` is the first line at or after the time asked for.
            for k in [first, first + 1, available - 1] {
                let ts = source.timestamp(k);
                assert_eq!(source.first_since(ts), k);
                assert_eq!(source.first_since(ts + 1), k + 1);
            }
        }
        assert_eq!(source(Format::Plain, 0.0, None, 0).available(i64::MAX), 0);
    }

    #[test]
    fn every_format_writes_one_line_per_line_with_its_sequence_number() {
        const ALL: [&str; 12] =
            ["plain", "access", "json", "ecs", "gcp", "pino", "audit", "log4j", "logfmt", "klog", "fluent", "init"];
        for name in ALL {
            let format = Format::parse(name).expect("a format");
            let source = source(format, 10.0, None, 0);
            let written = lines(&source, 0..600, true);
            assert_eq!(written.len(), 600, "{name}");
            for (k, line) in written.iter().enumerate() {
                let (stamp, text) = line.split_once(' ').expect("a timestamp");
                assert_eq!(stamp.len(), 30, "{name}: {line}");
                assert_eq!(
                    parse_rfc3339(stamp).map(|secs| secs * NANOS),
                    Some(source.timestamp(k as u64) / NANOS * NANOS)
                );
                if matches!(format, Format::Json | Format::Ecs | Format::Gcp | Format::Pino | Format::Audit) {
                    let value: Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}: {text}"));
                    assert_eq!(value["seq"], k as u64, "{name}");
                } else if format != Format::Init && !(format == Format::Log4j && (101..=112).contains(&(k % 120))) {
                    assert!(text.ends_with(&format!("seq={k}")), "{name}: {text}");
                }
            }
            assert_eq!(lines(&source, 3..4, false)[0], written[3].split_once(' ').expect("a timestamp").1);
        }
        assert_eq!(Format::parse("nope"), None);
    }

    #[test]
    fn a_log4j_failure_is_followed_by_its_stack_trace() {
        let trace = lines(&source(Format::Log4j, 20.0, None, 0), 100..114, false);
        assert!(trace[0].contains("][ERROR][o.o.a.b.TransportShardBulkAction] [logs-nodes-green-0] "), "{}", trace[0]);
        assert!(trace[1].starts_with("org.opensearch.index.engine.VersionConflictEngineException: "));
        assert!(trace[2..8].iter().chain(&trace[9..12]).all(|line| line.starts_with("\tat ")));
        assert_eq!(trace[8], "Caused by: java.io.IOException: Connection reset by peer");
        assert_eq!(trace[12], "\t... 23 more");
        assert!(trace[13].starts_with('['));
    }

    #[test]
    fn an_instance_that_died_ends_on_a_fatal_line() {
        let end = 1_800_000_040 * NANOS;
        let source = source(Format::Plain, 5.0, Some(end), 1);
        let available = source.available(i64::MAX);
        assert_eq!(available, 200);
        let all = lines(&source, 0..available, false);
        assert!(all[199].contains(" FATAL "), "{}", all[199]);
        assert!(all[..199].iter().all(|line| !line.contains(" FATAL ")));
    }
}
