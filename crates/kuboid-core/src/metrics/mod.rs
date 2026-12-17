//! Resource metrics: CPU and memory usage of pods and nodes from `metrics.k8s.io/v1beta1`.
//!
//! The API has no watch and no Table form, so usage is **polled** as plain JSON and kept apart
//! from the row model: a poll never touches a `TableModel`. What is polled is decided by
//! [`MetricsDemand`]s that panes hold through a [`MetricsSubscription`]; each distinct demand is
//! one request per interval, shared by everyone who asks for it, and nothing is requested
//! while nobody asks.
//!
//! * [`quantity`] — the quantity parser and the short forms shown in cells.
//! * `wire` — decoding `PodMetrics` / `NodeMetrics` into [`PodSamples`] / [`NodeSamples`].
//! * `store` — [`MetricsStore`]: state per demand, snapshots, history rings, subscriptions.
//! * `poll` — the one poller task of a session.
//! * `resources` — requests and limits ([`Budget`]), percentages, tones, the pod-spec cache.
//! * `view` — [`resolve`]: the numbers behind one line of a page's metrics section.
//!
//! See `docs/metrics.md`.

mod poll;
pub mod quantity;
mod resources;
mod store;
mod view;
mod wire;

use std::sync::Arc;
use std::time::Duration;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

pub use quantity::{format_cpu, format_memory, parse_cpu, parse_memory};
pub use resources::{
    Basis, Budget, NodeBudget, PodBudget, Rollup, fraction, node_budget, node_tone, pod_budget, rollup, tone,
};
pub use store::{MetricsStore, MetricsSubscription};
pub use view::{LineView, request_budgets, resolve};

use crate::types::{ApiError, ResourceType, encode_path_segment, percent_encode};

/// API group of the resource metrics API.
pub const METRICS_GROUP: &str = "metrics.k8s.io";
/// The only version this engine reads.
pub const METRICS_VERSION: &str = "v1beta1";
/// Samples kept per history series: 15 minutes at one sample every 15 s.
pub const HISTORY_LEN: usize = 60;
/// History series kept at most, over all subscribers.
pub const MAX_SERIES: usize = 512;
/// Pod budgets the spec cache holds at most.
pub const MAX_BUDGETS: usize = 5000;
/// A rollup over more pods than this shows usage only: their specs are not fetched.
pub const MAX_ROLLUP_BUDGETS: usize = 200;
/// A table with more namespaces selected than this asks for all pods at once.
pub const MAX_NAMESPACE_DEMANDS: usize = 8;

/// Which of the two resources a value is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Resource {
    Cpu,
    Memory,
}

/// A pod, by the only identity the metrics API gives it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PodKey {
    pub namespace: Arc<str>,
    pub name: Arc<str>,
}

impl PodKey {
    pub fn new(namespace: impl Into<Arc<str>>, name: impl Into<Arc<str>>) -> Self {
        Self { namespace: namespace.into(), name: name.into() }
    }
}

/// CPU in nanocores and memory in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Usage {
    pub cpu_nanos: u64,
    pub memory_bytes: u64,
}

impl Usage {
    pub fn of(&self, resource: Resource) -> u64 {
        match resource {
            Resource::Cpu => self.cpu_nanos,
            Resource::Memory => self.memory_bytes,
        }
    }

    pub(crate) fn add(&mut self, other: Usage) {
        self.cpu_nanos = self.cpu_nanos.saturating_add(other.cpu_nanos);
        self.memory_bytes = self.memory_bytes.saturating_add(other.memory_bytes);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerSample {
    pub name: Arc<str>,
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodSample {
    /// Sum of the containers.
    pub usage: Usage,
    pub containers: SmallVec<[ContainerSample; 2]>,
    /// Unix seconds of the sample's `timestamp` (0 when the server sent none).
    pub at: i64,
    /// Length of the window the usage was averaged over; 0 when unknown.
    pub window_ms: u32,
}

impl PodSample {
    pub fn container(&self, name: &str) -> Option<&ContainerSample> {
        self.containers.iter().find(|container| &*container.name == name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeSample {
    pub usage: Usage,
    pub at: i64,
    pub window_ms: u32,
}

/// The pods of one answer to one demand. Immutable; shared as `Arc<PodSamples>`.
#[derive(Debug, Default)]
pub struct PodSamples {
    pub(crate) by_namespace: FxHashMap<Arc<str>, FxHashMap<Arc<str>, PodSample>>,
    pub(crate) len: usize,
    pub(crate) containers: usize,
    pub(crate) generation: u64,
}

impl PodSamples {
    pub fn get(&self, namespace: &str, name: &str) -> Option<&PodSample> {
        self.by_namespace.get(namespace)?.get(name)
    }

    /// Pods with a sample.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Container samples over all pods.
    pub fn containers(&self) -> usize {
        self.containers
    }

    /// Distinct per store and per answer: two snapshots with the same generation are the same.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// `(namespace, name, sample)` in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str, &PodSample)> {
        self.by_namespace
            .iter()
            .flat_map(|(namespace, pods)| pods.iter().map(move |(name, sample)| (&**namespace, &**name, sample)))
    }
}

/// The nodes of one answer. Immutable; shared as `Arc<NodeSamples>`.
#[derive(Debug, Default)]
pub struct NodeSamples {
    pub(crate) by_name: FxHashMap<Arc<str>, NodeSample>,
    pub(crate) generation: u64,
}

impl NodeSamples {
    pub fn get(&self, name: &str) -> Option<&NodeSample> {
        self.by_name.get(name)
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &NodeSample)> {
        self.by_name.iter().map(|(name, sample)| (&**name, sample))
    }
}

/// One thing to poll. Each distinct demand is one request per interval, however many
/// subscribers hold it; a narrow demand is never folded into a wide one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MetricsDemand {
    AllNodes,
    Node(Arc<str>),
    AllPods,
    NamespacePods(Arc<str>),
    /// The pods a label selector matches, in one namespace or (`None`) in all.
    SelectedPods {
        namespace: Option<Arc<str>>,
        label_selector: Arc<str>,
    },
    Pod(PodKey),
}

impl MetricsDemand {
    /// Whether the answer is about nodes (otherwise pods).
    pub fn is_nodes(&self) -> bool {
        matches!(self, MetricsDemand::AllNodes | MetricsDemand::Node(_))
    }

    /// A list (as opposed to one object, whose 404 means "no sample", not "not served").
    pub fn is_collection(&self) -> bool {
        !matches!(self, MetricsDemand::Node(_) | MetricsDemand::Pod(_))
    }

    /// The request: `/apis/metrics.k8s.io/v1beta1/...`. `limit` is never sent.
    pub fn path(&self) -> String {
        let mut path = format!("/apis/{METRICS_GROUP}/{METRICS_VERSION}");
        let namespaced = |path: &mut String, namespace: &str| {
            path.push_str("/namespaces/");
            encode_path_segment(namespace, path);
        };
        match self {
            MetricsDemand::AllNodes => path.push_str("/nodes"),
            MetricsDemand::Node(name) => {
                path.push_str("/nodes/");
                encode_path_segment(name, &mut path);
            }
            MetricsDemand::AllPods => path.push_str("/pods"),
            MetricsDemand::NamespacePods(namespace) => {
                namespaced(&mut path, namespace);
                path.push_str("/pods");
            }
            MetricsDemand::SelectedPods { namespace, label_selector } => {
                if let Some(namespace) = namespace {
                    namespaced(&mut path, namespace);
                }
                path.push_str("/pods?labelSelector=");
                percent_encode(label_selector, &mut path);
            }
            MetricsDemand::Pod(key) => {
                namespaced(&mut path, &key.namespace);
                path.push_str("/pods/");
                encode_path_segment(&key.name, &mut path);
            }
        }
        path
    }

    /// Short text for logs, the probe and the debug HUD: `pods`, `pods team-a`,
    /// `pods team-a app=web`, `pod team-a/web-1`, `nodes`, `node ip-10-0-0-1`.
    pub fn label(&self) -> String {
        match self {
            MetricsDemand::AllNodes => "nodes".to_owned(),
            MetricsDemand::Node(name) => format!("node {name}"),
            MetricsDemand::AllPods => "pods".to_owned(),
            MetricsDemand::NamespacePods(namespace) => format!("pods {namespace}"),
            MetricsDemand::SelectedPods { namespace: Some(namespace), label_selector } => {
                format!("pods {namespace} {label_selector}")
            }
            MetricsDemand::SelectedPods { namespace: None, label_selector } => format!("pods * {label_selector}"),
            MetricsDemand::Pod(key) => format!("pod {}/{}", key.namespace, key.name),
        }
    }
}

/// What is known about one demand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetricsState {
    /// Discovery has not answered yet.
    Unknown,
    /// The API is not in discovery, or the collection answered 404. Not polled until
    /// [`MetricsStore::refresh`].
    Unsupported,
    /// 403 for this demand. Not polled until [`MetricsStore::refresh`].
    Forbidden,
    /// Served; the first answer is pending.
    Loading,
    /// The last poll succeeded. `at` is when it was answered (unix seconds, local clock).
    Ready { at: i64, window_ms: u32 },
    /// There are values, but the last poll failed (`error`) or they are older than 2.5
    /// intervals (`error` is `None`: nobody is asking). The values are still served.
    Stale { at: i64, error: Option<ApiError> },
    /// No values, and the last poll failed (503 from an unavailable APIService, network,
    /// timeout, decode, 401). Retried with backoff.
    Error(ApiError),
}

impl MetricsState {
    /// `Ready` or `Stale`: there is something to show.
    pub fn has_values(&self) -> bool {
        matches!(self, MetricsState::Ready { .. } | MetricsState::Stale { .. })
    }

    pub fn name(&self) -> &'static str {
        match self {
            MetricsState::Unknown => "unknown",
            MetricsState::Unsupported => "unsupported",
            MetricsState::Forbidden => "forbidden",
            MetricsState::Loading => "loading",
            MetricsState::Ready { .. } => "ready",
            MetricsState::Stale { .. } => "stale",
            MetricsState::Error(_) => "error",
        }
    }
}

/// Whether discovery offers one of the two collections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Support {
    /// Discovery has not answered yet.
    #[default]
    Unknown,
    Served,
    NotServed,
}

/// What discovery says about `metrics.k8s.io`; pods and nodes are tracked separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Availability {
    pub pods: Support,
    pub nodes: Support,
}

impl Availability {
    /// From a discovery result: the group must list the plural with `list` or `get`.
    pub fn from_types(types: &[ResourceType]) -> Self {
        let served = |plural: &str| {
            let found = types.iter().any(|ty| {
                &*ty.key.group == METRICS_GROUP
                    && &*ty.key.plural == plural
                    && (ty.verbs.is_empty() || ty.supports("list") || ty.supports("get"))
            });
            if found { Support::Served } else { Support::NotServed }
        };
        Availability { pods: served("pods"), nodes: served("nodes") }
    }

    pub fn of(&self, demand: &MetricsDemand) -> Support {
        if demand.is_nodes() { self.nodes } else { self.pods }
    }
}

/// Poll timing. The defaults are the product's; tests and the self-test shorten them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetricsIntervals {
    /// Base interval of every demand but `AllPods`.
    pub narrow: Duration,
    /// Base interval of `AllPods`.
    pub all_pods: Duration,
    /// Longest interval, adaptive or backed off.
    pub max: Duration,
    /// How long a demand keeps being polled after its last subscriber left or paused.
    pub linger: Duration,
    /// How long the last answer of a demand nobody asks for (and the history of a series
    /// nobody names) is kept.
    pub retain: Duration,
    /// How long one metrics request may take before it counts as failed. The session's
    /// client retries 429, 503 and 504 answers by itself for up to a minute, so this is also
    /// how soon an unavailable metrics API (which answers 503) is reported.
    pub timeout: Duration,
}

impl Default for MetricsIntervals {
    fn default() -> Self {
        Self {
            narrow: Duration::from_secs(15),
            all_pods: Duration::from_secs(30),
            max: Duration::from_secs(120),
            linger: Duration::from_secs(10),
            retain: Duration::from_secs(300),
            timeout: Duration::from_secs(20),
        }
    }
}

impl MetricsIntervals {
    /// Every duration scaled so that the narrow interval is `narrow`: what
    /// `KUBOID_METRICS_INTERVAL_MS` and tests want. The request timeout is scaled too, but
    /// never below one second.
    pub fn scaled_to(narrow: Duration) -> Self {
        let scale = narrow.as_secs_f64() / 15.0;
        let of = |secs: f64| Duration::from_secs_f64((secs * scale).max(0.001));
        Self {
            narrow,
            all_pods: of(30.0),
            max: of(120.0),
            linger: of(10.0),
            retain: of(300.0),
            timeout: of(20.0).max(Duration::from_secs(1)),
        }
    }

    pub fn base(&self, demand: &MetricsDemand) -> Duration {
        if matches!(demand, MetricsDemand::AllPods) { self.all_pods } else { self.narrow }
    }
}

/// Caller-chosen, stable name of a history series: `<object path>#total`,
/// `<object path>#c/<container>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SeriesId(pub Arc<str>);

impl SeriesId {
    pub fn new(id: impl Into<Arc<str>>) -> Self {
        Self(id.into())
    }
}

/// What a series (or a line of a page) adds up.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Members {
    Node(Arc<str>),
    Pod(PodKey),
    Container(PodKey, Arc<str>),
    /// The sum of these pods.
    Pods(Arc<[PodKey]>),
}

impl Members {
    /// Pods (or nodes) the value is made of.
    pub fn len(&self) -> usize {
        match self {
            Members::Pods(pods) => pods.len(),
            _ => 1,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeriesSpec {
    pub id: SeriesId,
    pub members: Members,
}

/// One point of a history series.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// Unix seconds of the newest member sample.
    pub at: i64,
    pub usage: Usage,
    /// Members that had a sample.
    pub reporting: u32,
}

/// Counters and timings, for the probe and the debug HUD.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetricsStats {
    /// Metrics requests sent (pod-spec requests are counted in `budget_requests`).
    pub requests: u64,
    /// Decompressed bytes of their answers.
    pub bytes: u64,
    pub errors: u64,
    /// Of the most recent answer, whatever the demand.
    pub last_request: Duration,
    pub last_decode: Duration,
    /// Over the snapshots held right now.
    pub pods_held: usize,
    pub containers_held: usize,
    pub nodes_held: usize,
    pub series: usize,
    pub budgets_cached: usize,
    pub budget_requests: u64,
    pub subscriptions: usize,
    pub demands: Vec<DemandStats>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DemandStats {
    pub demand: MetricsDemand,
    pub state: MetricsState,
    /// Subscriptions asking for it right now (paused ones do not count).
    pub subscribers: usize,
    pub requests: u64,
    pub last_bytes: u64,
    pub last_request: Duration,
    pub last_decode: Duration,
    /// The interval in force: the base, lengthened when answers are slow.
    pub interval: Duration,
    /// Since the last successful answer.
    pub age: Option<Duration>,
    /// Pods or nodes in the snapshot.
    pub samples: usize,
}
