//! The mock's resource metrics API: `metrics.k8s.io/v1beta1` for pods and nodes.
//!
//! ```text
//! GET /apis/metrics.k8s.io/v1beta1/pods                      PodMetricsList
//! GET /apis/metrics.k8s.io/v1beta1/namespaces/{ns}/pods      PodMetricsList
//! GET /apis/metrics.k8s.io/v1beta1/namespaces/{ns}/pods/{n}  PodMetrics, or 404 without a sample
//! GET /apis/metrics.k8s.io/v1beta1/nodes[/{n}]               NodeMetricsList / NodeMetrics
//!     ?labelSelector=...                                     honoured for pods and nodes
//! ```
//!
//! Like metrics-server it offers `get` and `list` only: `watch=true` answers 405, there is
//! no Table form and no pagination.
//!
//! Nothing is stored. The usage of a container is a pure function of the cluster's seed, the
//! pod, the container and the 15-second bucket the request falls in: a base relative to the
//! container's request (CPU) or limit (memory), a slow wave and a little jitter. Two requests
//! in one bucket agree; successive buckets differ. Most containers idle below their request,
//! some run above their CPU request, and a few sit near their memory limit, so every tone a
//! table or a page can show appears in a demo cluster.
//!
//! A pod has no sample when it is not Running, is younger than 30 seconds, or is one of the
//! fixed 2% the scraper "misses". Node usage is its own function (20% to 85% of
//! allocatable), not the sum of the node's pods.
//!
//! What a cluster does with the API is [`MockMetrics`]; requests for pods in
//! [`METRICS_FORBIDDEN_NAMESPACE`] are always refused, so the forbidden state can be seen in
//! the demo clusters.

use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};

use hyper::body::Incoming;
use hyper::{Method, Request, Response};
use serde_json::{Value, json};

use super::{
    Body, JSON, K, Obj, Params, PodState, Selector, Shared, bad_request, fnv, gs, method_not_allowed, mix, not_found,
    now_secs, ok, pod_state_of, push, put, rfc3339, status,
};
use crate::metrics::quantity::{parse_cpu, parse_memory};

pub(super) const GROUP: &str = "metrics.k8s.io";
pub(super) const VERSION: &str = "v1beta1";

/// Namespaced metrics requests for this namespace answer `403 Forbidden`.
pub const METRICS_FORBIDDEN_NAMESPACE: &str = "kube-public";

/// Seconds per sample: requests within one bucket see the same values.
const BUCKET_SECS: i64 = 15;
/// A pod younger than this has not been scraped yet.
const MIN_AGE_SECS: i64 = 30;

/// What a mock cluster does with `metrics.k8s.io`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MockMetrics {
    /// Listed in discovery and answering.
    #[default]
    Served,
    /// Not in discovery; every request is 404 (a cluster without metrics-server).
    Absent,
    /// Listed, but every request is 403.
    Forbidden,
    /// Listed; cluster-wide requests (all pods, nodes) are 403, namespaced ones work.
    ForbiddenClusterWide,
    /// Listed, but every request is 503 (the APIService's backend is down).
    Unavailable,
}

impl MockMetrics {
    fn code(self) -> u8 {
        match self {
            MockMetrics::Served => 0,
            MockMetrics::Absent => 1,
            MockMetrics::Forbidden => 2,
            MockMetrics::ForbiddenClusterWide => 3,
            MockMetrics::Unavailable => 4,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => MockMetrics::Absent,
            2 => MockMetrics::Forbidden,
            3 => MockMetrics::ForbiddenClusterWide,
            4 => MockMetrics::Unavailable,
            _ => MockMetrics::Served,
        }
    }
}

/// Metrics requests received so far, over every mock cluster of this process.
static REQUESTS: AtomicU64 = AtomicU64::new(0);

/// Metrics requests received so far over every mock cluster this process runs or has run
/// (whatever their answer). For a caller that has no `MockCluster` to ask: the app's
/// self-test, whose clusters belong to the demo provider.
pub fn metrics_activity() -> u64 {
    REQUESTS.load(Ordering::Relaxed)
}

/// The run-time side of the endpoint: the mode, the request counter and the test clock.
pub(super) struct MetricsMock {
    mode: AtomicU8,
    requests: AtomicU64,
    /// Seconds added to the wall clock, so a test can step to the next bucket.
    clock_offset: AtomicI64,
}

impl MetricsMock {
    pub(super) fn new(mode: MockMetrics) -> Self {
        Self { mode: AtomicU8::new(mode.code()), requests: AtomicU64::new(0), clock_offset: AtomicI64::new(0) }
    }

    pub(super) fn mode(&self) -> MockMetrics {
        MockMetrics::from_code(self.mode.load(Ordering::Relaxed))
    }

    pub(super) fn set_mode(&self, mode: MockMetrics) {
        self.mode.store(mode.code(), Ordering::Relaxed);
    }

    /// Whether discovery lists the group.
    pub(super) fn listed(&self) -> bool {
        self.mode() != MockMetrics::Absent
    }

    pub(super) fn requests(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    pub(super) fn advance(&self, seconds: i64) {
        self.clock_offset.fetch_add(seconds, Ordering::Relaxed);
    }

    fn now(&self) -> i64 {
        now_secs() + self.clock_offset.load(Ordering::Relaxed)
    }
}

// -- discovery -----------------------------------------------------------------------------------

/// `(plural, kind, namespaced)`. Not `KINDS` entries: there are no objects behind them.
const RESOURCES: [(&str, &str, bool); 2] = [("nodes", "NodeMetrics", false), ("pods", "PodMetrics", true)];
const VERBS: [&str; 2] = ["get", "list"];

/// Legacy `APIGroup`.
pub(super) fn api_group() -> Value {
    let version = json!({"groupVersion": format!("{GROUP}/{VERSION}"), "version": VERSION});
    json!({"name": GROUP, "versions": [version], "preferredVersion": version})
}

/// Legacy `APIResourceList`.
pub(super) fn api_resource_list() -> Value {
    let resources: Vec<Value> = RESOURCES
        .iter()
        .map(|(plural, kind, namespaced)| {
            json!({"name": plural, "singularName": "", "namespaced": namespaced, "kind": kind, "verbs": VERBS})
        })
        .collect();
    json!({"kind": "APIResourceList", "apiVersion": "v1", "groupVersion": format!("{GROUP}/{VERSION}"), "resources": resources})
}

/// The group's entry of an `APIGroupDiscoveryList`.
pub(super) fn aggregated_group() -> Value {
    let resources: Vec<Value> = RESOURCES
        .iter()
        .map(|(plural, kind, namespaced)| {
            json!({
                "resource": plural,
                "responseKind": {"group": GROUP, "version": VERSION, "kind": kind},
                "scope": if *namespaced { "Namespaced" } else { "Cluster" },
                "singularResource": "",
                "verbs": VERBS,
            })
        })
        .collect();
    json!({"metadata": {"name": GROUP}, "versions": [{"version": VERSION, "resources": resources, "freshness": "Current"}]})
}

// -- values --------------------------------------------------------------------------------------

/// A value in `[0, 1)` from 16 bits of a hash.
fn unit(h: u64) -> f64 {
    (h & 0xFFFF) as f64 / 65_536.0
}

/// How a value moves from bucket to bucket: a ten-minute wave of `wave` and jitter of
/// `jitter`, both as fractions of the value.
fn drift(h: u64, bucket: i64, wave: f64, jitter: f64) -> f64 {
    let phase = (h >> 40) % 40;
    let angle = (bucket.rem_euclid(40) as f64 + phase as f64) / 40.0 * std::f64::consts::TAU;
    1.0 + wave * angle.sin() + jitter * (unit(mix(h ^ bucket as u64)) - 0.5) * 2.0
}

/// `(cpu nanocores, memory bytes)` of one container in one bucket.
fn container_usage(seed: u64, ns: &str, pod: &str, container: &Value, bucket: i64) -> (u64, u64) {
    let name = gs(container, "/name");
    let quantity = |pointer: &str, parse: fn(&str) -> Option<u64>| container.pointer(pointer)?.as_str().and_then(parse);
    let cpu_request = quantity("/resources/requests/cpu", parse_cpu);
    let cpu_limit = quantity("/resources/limits/cpu", parse_cpu);
    let memory_request = quantity("/resources/requests/memory", parse_memory);
    let memory_limit = quantity("/resources/limits/memory", parse_memory);
    let h = fnv(seed, &[ns, pod, name, "usage"]);

    // CPU: most idle below the request, some run close to it, one in ten above it.
    let cpu_base = cpu_request.or(cpu_limit).unwrap_or(20_000_000) as f64;
    let cpu_share = match h % 100 {
        0..=69 => 0.15 + 0.55 * unit(h >> 16),
        70..=89 => 0.80 + 0.18 * unit(h >> 16),
        _ => 1.15 + 0.65 * unit(h >> 16),
    };
    let mut cpu = cpu_base * cpu_share * drift(h, bucket, 0.10, 0.06);
    if let Some(limit) = cpu_limit {
        // A limit throttles: usage never exceeds it, and the busiest containers sit on it.
        if h % 100 >= 95 {
            cpu = limit as f64 * (0.93 + 0.06 * unit(h >> 20));
        }
        cpu = cpu.min(limit as f64);
    }

    // Memory: against the limit when there is one. Most are comfortable, some above 75% of
    // the limit, a few above 90%.
    let memory_base = memory_limit.or(memory_request).unwrap_or(48 << 20) as f64;
    let memory_share = match (h >> 8) % 100 {
        0..=79 => 0.35 + 0.35 * unit(h >> 24),
        80..=92 => 0.78 + 0.09 * unit(h >> 24),
        _ => 0.93 + 0.05 * unit(h >> 24),
    };
    let mut memory = memory_base * memory_share * drift(h.rotate_left(17), bucket, 0.02, 0.01);
    if let Some(limit) = memory_limit {
        memory = memory.min(limit as f64 * 0.995);
    }
    (cpu.max(1.0) as u64, memory.max(1024.0) as u64)
}

/// `(cpu nanocores, memory bytes)` of a node in one bucket: 20% to 85% of allocatable.
fn node_usage(seed: u64, name: &str, node: &Value, bucket: i64) -> (u64, u64) {
    let allocatable = |resource: &str, parse: fn(&str) -> Option<u64>| {
        node.pointer(&format!("/status/allocatable/{resource}")).and_then(Value::as_str).and_then(parse).unwrap_or(0)
    };
    let h = fnv(seed, &[name, "node-usage"]);
    let share = |h: u64| {
        let base = 0.20 + 0.65 * unit(h >> 16);
        (base * drift(h, bucket, 0.05, 0.02)).clamp(0.20, 0.85)
    };
    let cpu = allocatable("cpu", parse_cpu) as f64 * share(h);
    let memory = allocatable("memory", parse_memory) as f64 * share(h.rotate_left(23));
    (cpu as u64, memory as u64)
}

/// The containers a kubelet reports: the regular ones and the sidecars.
fn reporting_containers(pod: &Value) -> impl Iterator<Item = &Value> {
    let list = |pointer: &str| pod.pointer(pointer).and_then(Value::as_array).into_iter().flatten();
    list("/spec/initContainers")
        .filter(|container| gs(container, "/restartPolicy") == "Always")
        .chain(list("/spec/containers"))
}

/// Whether the scraper has a sample for the pod.
fn has_sample(seed: u64, obj: &Obj, pod: &Value, now: i64) -> bool {
    pod_state_of(pod) == PodState::Running
        && gs(pod, "/status/phase") == "Running"
        && now - obj.created >= MIN_AGE_SECS
        && !fnv(seed, &[&obj.ns, &obj.name, "scrape"]).is_multiple_of(50)
}

/// `15.0NNs`: the window metrics-server reports is never quite the scrape interval.
fn window(h: u64) -> String {
    format!("{BUCKET_SECS}.{:03}s", h % 100)
}

fn write_usage(out: &mut Vec<u8>, cpu: u64, memory: u64) {
    push(out, &format!("{{\"cpu\":\"{cpu}n\",\"memory\":\"{}Ki\"}}", memory / 1024));
}

/// One `PodMetrics` (without the surrounding braces' `kind`, which a list item does not carry).
fn write_pod(out: &mut Vec<u8>, seed: u64, obj: &Obj, pod: &Value, bucket: i64, single: bool) {
    let timestamp = rfc3339(bucket * BUCKET_SECS);
    push(out, "{");
    if single {
        push(out, &format!("\"kind\":\"PodMetrics\",\"apiVersion\":\"{GROUP}/{VERSION}\","));
    }
    push(out, "\"metadata\":{\"name\":");
    put(out, &*obj.name);
    push(out, ",\"namespace\":");
    put(out, &*obj.ns);
    push(out, ",\"creationTimestamp\":");
    put(out, &timestamp);
    if let Some(labels) = pod.pointer("/metadata/labels") {
        push(out, ",\"labels\":");
        put(out, labels);
    }
    push(out, "},\"timestamp\":");
    put(out, &timestamp);
    push(out, ",\"window\":");
    put(out, &window(fnv(seed, &[&obj.ns, &obj.name, "window"])));
    push(out, ",\"containers\":[");
    for (at, container) in reporting_containers(pod).enumerate() {
        if at > 0 {
            push(out, ",");
        }
        push(out, "{\"name\":");
        put(out, gs(container, "/name"));
        push(out, ",\"usage\":");
        let (cpu, memory) = container_usage(seed, &obj.ns, &obj.name, container, bucket);
        write_usage(out, cpu, memory);
        push(out, "}");
    }
    push(out, "]}");
}

fn write_node(out: &mut Vec<u8>, seed: u64, obj: &Obj, node: &Value, bucket: i64, single: bool) {
    let timestamp = rfc3339(bucket * BUCKET_SECS);
    push(out, "{");
    if single {
        push(out, &format!("\"kind\":\"NodeMetrics\",\"apiVersion\":\"{GROUP}/{VERSION}\","));
    }
    push(out, "\"metadata\":{\"name\":");
    put(out, &*obj.name);
    push(out, ",\"creationTimestamp\":");
    put(out, &timestamp);
    if let Some(labels) = node.pointer("/metadata/labels") {
        push(out, ",\"labels\":");
        put(out, labels);
    }
    push(out, "},\"timestamp\":");
    put(out, &timestamp);
    push(out, ",\"window\":");
    put(out, &window(fnv(seed, &[&obj.name, "window"])));
    push(out, ",\"usage\":");
    let (cpu, memory) = node_usage(seed, &obj.name, node, bucket);
    write_usage(out, cpu, memory);
    push(out, "}");
}

// -- requests ------------------------------------------------------------------------------------

fn forbidden(verb: &str, resource: &str, ns: Option<&str>) -> Response<Body> {
    let place = match ns {
        Some(ns) => format!("in the namespace \"{ns}\""),
        None => "at the cluster scope".to_owned(),
    };
    let message = format!(
        "{resource}.{GROUP} is forbidden: User \"system:serviceaccount:demo:kuboid\" cannot {verb} resource \"{resource}\" in API group \"{GROUP}\" {place}"
    );
    status(403, "Forbidden", &message, json!({"group": GROUP, "kind": resource}))
}

fn no_sample(kind: &str, name: &str) -> Response<Body> {
    let message = format!("{kind}.{GROUP} \"{name}\" not found");
    status(404, "NotFound", &message, json!({"name": name, "group": GROUP, "kind": kind}))
}

/// Everything under `/apis/metrics.k8s.io/{version}/`.
pub(super) fn serve(shared: &Shared, req: &Request<Incoming>, version: &str, rest: &[&str]) -> Response<Body> {
    let mock = &shared.metrics;
    let mode = mock.mode();
    if mode == MockMetrics::Absent || version != VERSION {
        return not_found();
    }
    let (resource, ns, name) = match *rest {
        ["nodes"] => ("nodes", None, None),
        ["nodes", name] => ("nodes", None, Some(name)),
        ["pods"] => ("pods", None, None),
        ["namespaces", ns, "pods"] => ("pods", Some(ns), None),
        ["namespaces", ns, "pods", name] => ("pods", Some(ns), Some(name)),
        _ => return not_found(),
    };
    REQUESTS.fetch_add(1, Ordering::Relaxed);
    mock.requests.fetch_add(1, Ordering::Relaxed);
    let params = Params::parse(req.uri().query());
    if req.method() != Method::GET || params.watch {
        return method_not_allowed();
    }
    let verb = if name.is_some() { "get" } else { "list" };
    match mode {
        MockMetrics::Unavailable => {
            return status(
                503,
                "ServiceUnavailable",
                "the server is currently unable to handle the request",
                Value::Null,
            );
        }
        MockMetrics::Forbidden => return forbidden(verb, resource, ns),
        MockMetrics::ForbiddenClusterWide if ns.is_none() => return forbidden(verb, resource, None),
        _ => {}
    }
    if ns == Some(METRICS_FORBIDDEN_NAMESPACE) {
        return forbidden(verb, resource, ns);
    }
    let kind = if resource == "nodes" { K::Node } else { K::Pod };
    let selector = match Selector::parse(kind, params.labels.as_deref(), None) {
        Ok(selector) => selector,
        Err(message) => return bad_request(&message),
    };
    let seed = shared.world.cfg.seed;
    let now = mock.now();
    let bucket = now.div_euclid(BUCKET_SECS);

    if let Some(name) = name {
        let Some(obj) = shared.state().get(kind, ns.unwrap_or(""), name).cloned() else {
            return no_sample(if kind == K::Node { "nodemetrics" } else { "podmetrics" }, name);
        };
        let json = obj.json(&shared.world);
        let mut out = Vec::with_capacity(1024);
        if kind == K::Node {
            write_node(&mut out, seed, &obj, json, bucket, true);
        } else if has_sample(seed, &obj, json, now) {
            write_pod(&mut out, seed, &obj, json, bucket, true);
        } else {
            return no_sample("podmetrics", &format!("{}/{name}", obj.ns));
        }
        return ok(JSON, out);
    }

    let (objects, _) = shared.collect(kind as usize, ns);
    let list_kind = if kind == K::Node { "NodeMetricsList" } else { "PodMetricsList" };
    let mut out = Vec::with_capacity(64 + objects.len() * 512);
    push(
        &mut out,
        &format!("{{\"kind\":\"{list_kind}\",\"apiVersion\":\"{GROUP}/{VERSION}\",\"metadata\":{{}},\"items\":["),
    );
    let mut first = true;
    for obj in &objects {
        let json = obj.json(&shared.world);
        if !selector.matches(json) || (kind == K::Pod && !has_sample(seed, obj, json, now)) {
            continue;
        }
        if !first {
            push(&mut out, ",");
        }
        first = false;
        if kind == K::Node {
            write_node(&mut out, seed, obj, json, bucket, false);
        } else {
            write_pod(&mut out, seed, obj, json, bucket, false);
        }
    }
    push(&mut out, "]}");
    ok(JSON, out)
}
