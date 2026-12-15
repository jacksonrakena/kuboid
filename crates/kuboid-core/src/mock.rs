//! In-process fake Kubernetes API server (cargo feature `mock`).
//!
//! Used for hermetic engine tests, benchmarks at scale and the app's "Demo cluster" mode. It
//! speaks plain HTTP/1.1 on `127.0.0.1` and follows the real API server's wire behaviour:
//! legacy and aggregated discovery, paginated LIST with snapshot-consistent continue tokens,
//! label/field selectors, server-side `Table` and `PartialObjectMetadata` content negotiation,
//! WATCH with replay from a resourceVersion, bookmarks, `410 Expired` handling and `Status`
//! error bodies. Writes are not supported except `DELETE` of a single object.
//!
//! Layout of this file: configuration → resource kinds and printer columns → deterministic
//! world generator → rendering (typed JSON / Table) → selectors → state (objects + watch log)
//! → HTTP handlers → watch streams → churn → [`MockCluster`] control handle → [`MockProvider`].
//!
//! Generated objects are *lazy*: at start-up only `(namespace, name, resourceVersion)` is
//! stored per object, and the JSON body is produced on first use from a pure function of the
//! seed. That keeps start-up of 100k-object worlds in the tens of milliseconds.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::header::{ACCEPT, CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Map, Value, json};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::format::parse_rfc3339;
use crate::provider::{
    ClusterEntry, ClusterProvider, ConnectRequest, Connection, ConnectionCleanup, ProviderError, ProviderState,
    ProviderStatus,
};
use crate::types::TypeKey;

// ---------------------------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------------------------

/// Shape and behaviour of a mock cluster. All `*_per_namespace` counts apply to every namespace.
#[derive(Clone, Debug, PartialEq)]
pub struct MockConfig {
    /// Total namespaces, including `default`, `kube-system`, `kube-public`, `kube-node-lease`.
    pub namespaces: usize,
    pub nodes: usize,
    pub pods_per_namespace: usize,
    /// Each deployment also gets one ReplicaSet.
    pub deployments_per_namespace: usize,
    pub statefulsets_per_namespace: usize,
    pub daemonsets_per_namespace: usize,
    pub jobs_per_namespace: usize,
    pub cronjobs_per_namespace: usize,
    pub services_per_namespace: usize,
    pub configmaps_per_namespace: usize,
    pub secrets_per_namespace: usize,
    pub pvcs_per_namespace: usize,
    pub events_per_namespace: usize,
    /// Instances of the namespaced CRD `rollouts.argoproj.io`.
    pub rollouts_per_namespace: usize,
    /// Instances of the cluster-scoped CRD `clusterbackups.demo.kuboid.dev`.
    pub cluster_backups: usize,
    /// Background mutations per second (0 = static cluster).
    pub churn_per_second: f64,
    /// Seed for all generated data; equal seeds (and `base_time`) give identical clusters.
    pub seed: u64,
    /// Serve `apidiscovery.k8s.io/v2` (and `v2beta1`) documents when asked; otherwise answer
    /// aggregated-discovery requests with the legacy document, like a pre-1.27 server.
    pub aggregated_discovery: bool,
    /// Honour `as=Table` / `as=PartialObjectMetadata` Accept headers; when false they are
    /// ignored and typed JSON is returned, like an aggregated API without Table support.
    pub table_support: bool,
    /// Interval between BOOKMARK events on watches that set `allowWatchBookmarks`.
    pub bookmark_interval: Duration,
    /// Watch events retained per resource type; resuming from before that window yields 410.
    pub watch_history: usize,
    /// Watch duration when the client sends no `timeoutSeconds`.
    pub default_watch_timeout: Duration,
    /// Unix seconds treated as "now" when generating timestamps. `None` = wall clock at start.
    pub base_time: Option<i64>,
}

impl MockConfig {
    /// A tiny static cluster for fast tests: 4 namespaces, 48 pods.
    pub fn small() -> Self {
        Self {
            namespaces: 4,
            nodes: 3,
            pods_per_namespace: 12,
            deployments_per_namespace: 2,
            statefulsets_per_namespace: 1,
            daemonsets_per_namespace: 1,
            jobs_per_namespace: 1,
            cronjobs_per_namespace: 1,
            services_per_namespace: 2,
            configmaps_per_namespace: 2,
            secrets_per_namespace: 2,
            pvcs_per_namespace: 1,
            events_per_namespace: 5,
            rollouts_per_namespace: 1,
            cluster_backups: 2,
            churn_per_second: 0.0,
            seed: 1,
            aggregated_discovery: true,
            table_support: true,
            bookmark_interval: Duration::from_secs(10),
            watch_history: 4096,
            default_watch_timeout: Duration::from_secs(30 * 60),
            base_time: None,
        }
    }

    /// A big cluster: 300 namespaces, 200 nodes, about 20k pods and 45k objects in total.
    pub fn large() -> Self {
        Self {
            namespaces: 300,
            nodes: 200,
            pods_per_namespace: 68,
            deployments_per_namespace: 8,
            statefulsets_per_namespace: 1,
            daemonsets_per_namespace: 1,
            jobs_per_namespace: 2,
            cronjobs_per_namespace: 1,
            services_per_namespace: 8,
            configmaps_per_namespace: 10,
            secrets_per_namespace: 8,
            pvcs_per_namespace: 2,
            events_per_namespace: 30,
            rollouts_per_namespace: 2,
            cluster_backups: 12,
            churn_per_second: 5.0,
            seed: 42,
            ..Self::small()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Resource kinds and printer columns
// ---------------------------------------------------------------------------------------------

/// Every resource type the mock stores. The discriminant is the index into [`KINDS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum K {
    Namespace,
    Node,
    Pod,
    Service,
    ConfigMap,
    Secret,
    Pvc,
    Event,
    Deployment,
    ReplicaSet,
    DaemonSet,
    StatefulSet,
    Job,
    CronJob,
    Crd,
    Rollout,
    ClusterBackup,
}

/// A Table column. `path` is a JSON pointer and is only set for CRD printer columns.
struct Col {
    name: &'static str,
    ty: &'static str,
    format: &'static str,
    desc: &'static str,
    priority: i32,
    path: &'static str,
}

const fn col(name: &'static str, ty: &'static str, desc: &'static str) -> Col {
    Col { name, ty, format: "", desc, priority: 0, path: "" }
}

const fn wide(name: &'static str, ty: &'static str, desc: &'static str) -> Col {
    Col { name, ty, format: "", desc, priority: 1, path: "" }
}

/// A CRD `additionalPrinterColumns` entry.
const fn printer(name: &'static str, ty: &'static str, path: &'static str, priority: i32) -> Col {
    Col { name, ty, format: "", desc: "", priority, path }
}

const NAME: Col = Col {
    name: "Name",
    ty: "string",
    format: "name",
    desc: "Name must be unique within a namespace. Is required when creating resources, although some resources may allow a client to request the generation of an appropriate name automatically. Name is primarily intended for creation idempotence and configuration definition. Cannot be updated. More info: https://kubernetes.io/docs/concepts/overview/working-with-objects/names#names",
    priority: 0,
    path: "",
};
const AGE_DESC: &str = "CreationTimestamp is a timestamp representing the server time when this object was created. It is not guaranteed to be set in happens-before order across separate operations. Clients may not set this value. It is represented in RFC3339 form and is in UTC.\n\nPopulated by the system. Read-only. Null for lists. More info: https://git.k8s.io/community/contributors/devel/sig-architecture/api-conventions.md#metadata";
const AGE: Col = col("Age", "string", AGE_DESC);
const CONTAINERS: Col = wide("Containers", "string", "Names of each container in the template.");
const IMAGES: Col = wide("Images", "string", "Images referenced by each container in the template.");
const SELECTOR: Col = wide(
    "Selector",
    "string",
    "Label selector for pods. Existing ReplicaSets whose pods are selected by this will be the ones affected by this deployment.",
);

// Column sets mirror kubectl's server-side printers (pkg/printers/internalversion/printers.go).
static NAMESPACE_COLS: &[Col] = &[NAME, col("Status", "string", "The status of the namespace"), AGE];
static NODE_COLS: &[Col] = &[
    NAME,
    col("Status", "string", "The status of the node"),
    col("Roles", "string", "The roles of the node"),
    AGE,
    col("Version", "string", "Kubelet Version reported by the node."),
    wide("Internal-IP", "string", "List of addresses reachable to the node."),
    wide("External-IP", "string", "List of addresses reachable to the node."),
    wide(
        "OS-Image",
        "string",
        "OS Image reported by the node from /etc/os-release (e.g. Debian GNU/Linux 7 (wheezy)).",
    ),
    wide(
        "Kernel-Version",
        "string",
        "Kernel Version reported by the node from 'uname -r' (e.g. 3.16.0-0.bpo.4-amd64).",
    ),
    wide(
        "Container-Runtime",
        "string",
        "ContainerRuntime Version reported by the node through runtime remote API (e.g. containerd://1.4.2).",
    ),
];
static POD_COLS: &[Col] = &[
    NAME,
    col("Ready", "string", "The aggregate readiness state of this pod for accepting traffic."),
    col("Status", "string", "The aggregate status of the containers in this pod."),
    col(
        "Restarts",
        "string",
        "The number of times the containers in this pod have been restarted and when the last container in this pod has restarted.",
    ),
    AGE,
    wide(
        "IP",
        "string",
        "podIP address allocated to the pod. Routable at least within the cluster. Empty if not yet allocated.",
    ),
    wide("Node", "string", "NodeName indicates in which node this pod is scheduled."),
    wide("Nominated Node", "string", "nominatedNodeName is set only when this pod preempts other pods on the node."),
    wide("Readiness Gates", "string", "If specified, all readiness gates will be evaluated for pod readiness."),
];
static SERVICE_COLS: &[Col] = &[
    NAME,
    col("Type", "string", "type determines how the Service is exposed."),
    col("Cluster-IP", "string", "clusterIP is the IP address of the service."),
    col(
        "External-IP",
        "string",
        "externalIPs is a list of IP addresses for which nodes in the cluster will also accept traffic for this service.",
    ),
    col("Port(s)", "string", "The list of ports that are exposed by this service."),
    AGE,
    wide("Selector", "string", "Route service traffic to pods with label keys and values matching this selector."),
];
static CONFIGMAP_COLS: &[Col] = &[NAME, col("Data", "string", "Data contains the configuration data."), AGE];
static SECRET_COLS: &[Col] = &[
    NAME,
    col("Type", "string", "Used to facilitate programmatic handling of secret data."),
    col("Data", "string", "Data contains the secret data."),
    AGE,
];
static PVC_COLS: &[Col] = &[
    NAME,
    col("Status", "string", "phase represents the current phase of PersistentVolumeClaim."),
    col("Volume", "string", "volumeName is the binding reference to the PersistentVolume backing this claim."),
    col("Capacity", "string", "capacity represents the actual resources of the underlying volume."),
    col("Access Modes", "string", "accessModes contains the actual access modes the volume backing the PVC has."),
    col("StorageClass", "string", "storageClassName is the name of the StorageClass required by the claim."),
    col(
        "VolumeAttributesClass",
        "string",
        "volumeAttributesClassName may be used to set the VolumeAttributesClass used by this claim.",
    ),
    AGE,
    wide("VolumeMode", "string", "volumeMode defines what type of volume is required by the claim."),
];
static EVENT_COLS: &[Col] = &[
    col("Last Seen", "string", "The time at which the most recent occurrence of this event was recorded."),
    col("Type", "string", "Type of this event (Normal, Warning), new types could be added in the future"),
    col(
        "Reason",
        "string",
        "This should be a short, machine understandable string that gives the reason for the transition into the object's current status.",
    ),
    col("Object", "string", "The object that this event is about."),
    wide(
        "Subobject",
        "string",
        "If referring to a piece of an object instead of an entire object, this string should contain a valid JSON/Go field access statement.",
    ),
    wide("Source", "string", "The component reporting this event. Should be a short machine understandable string."),
    col("Message", "string", "A human-readable description of the status of this operation."),
    wide(
        "First Seen",
        "string",
        "The time at which the event was first recorded. (Time of server receipt is in TypeMeta.)",
    ),
    wide("Count", "string", "The number of times this event has occurred."),
    wide("Name", "string", NAME.desc),
];
static DEPLOYMENT_COLS: &[Col] = &[
    NAME,
    col("Ready", "string", "Number of the pod with ready state"),
    col(
        "Up-to-date",
        "string",
        "Total number of non-terminated pods targeted by this deployment that have the desired template spec.",
    ),
    col(
        "Available",
        "string",
        "Total number of available pods (ready for at least minReadySeconds) targeted by this deployment.",
    ),
    AGE,
    CONTAINERS,
    IMAGES,
    SELECTOR,
];
static REPLICASET_COLS: &[Col] = &[
    NAME,
    col("Desired", "integer", "Replicas is the number of desired replicas."),
    col("Current", "integer", "Replicas is the most recently observed number of replicas."),
    col("Ready", "integer", "readyReplicas is the number of pods targeted by this ReplicaSet with a Ready Condition."),
    AGE,
    CONTAINERS,
    IMAGES,
    SELECTOR,
];
static DAEMONSET_COLS: &[Col] = &[
    NAME,
    col(
        "Desired",
        "integer",
        "The total number of nodes that should be running the daemon pod (including nodes correctly running the daemon pod).",
    ),
    col(
        "Current",
        "integer",
        "The number of nodes that are running at least 1 daemon pod and are supposed to run the daemon pod.",
    ),
    col(
        "Ready",
        "integer",
        "numberReady is the number of nodes that should be running the daemon pod and have one or more of the daemon pod running with a Ready Condition.",
    ),
    col("Up-to-date", "integer", "The total number of nodes that are running updated daemon pod"),
    col(
        "Available",
        "integer",
        "The number of nodes that should be running the daemon pod and have one or more of the daemon pod running and available (ready for at least spec.minReadySeconds)",
    ),
    col("Node Selector", "string", "NodeSelector is a selector which must be true for the pod to fit on a node."),
    AGE,
    CONTAINERS,
    IMAGES,
    SELECTOR,
];
static STATEFULSET_COLS: &[Col] =
    &[NAME, col("Ready", "string", "Number of the pod with ready state"), AGE, CONTAINERS, IMAGES];
static JOB_COLS: &[Col] = &[
    NAME,
    col("Status", "string", "Status of the job."),
    col(
        "Completions",
        "string",
        "Specifies the desired number of successfully finished pods the job should be run with.",
    ),
    col("Duration", "string", "Time required to complete the job."),
    AGE,
    CONTAINERS,
    IMAGES,
    SELECTOR,
];
static CRONJOB_COLS: &[Col] = &[
    NAME,
    col("Schedule", "string", "The schedule in Cron format, see https://en.wikipedia.org/wiki/Cron."),
    col("Timezone", "string", "The time zone name for the given schedule."),
    col(
        "Suspend",
        "boolean",
        "This flag tells the controller to suspend subsequent executions, it does not apply to already started executions.",
    ),
    col("Active", "integer", "A list of pointers to currently running jobs."),
    col("Last Schedule", "string", "Information when was the last time the job was successfully scheduled."),
    AGE,
    CONTAINERS,
    IMAGES,
    SELECTOR,
];
static CRD_COLS: &[Col] = &[
    NAME,
    Col {
        name: "Created At",
        ty: "date",
        format: "",
        desc: AGE_DESC,
        priority: 0,
        path: "/metadata/creationTimestamp",
    },
];
// For custom resources: Name, then the CRD's additionalPrinterColumns verbatim.
static ROLLOUT_COLS: &[Col] = &[
    NAME,
    printer("Desired", "integer", "/spec/replicas", 0),
    printer("Current", "integer", "/status/replicas", 0),
    printer("Up-to-date", "integer", "/status/updatedReplicas", 0),
    printer("Available", "integer", "/status/availableReplicas", 0),
    printer("Phase", "string", "/status/phase", 1),
    printer("Age", "date", "/metadata/creationTimestamp", 0),
];
static CLUSTERBACKUP_COLS: &[Col] = &[
    NAME,
    printer("Schedule", "string", "/spec/schedule", 0),
    printer("Phase", "string", "/status/phase", 0),
    printer("Last Backup", "date", "/status/lastBackupTime", 0),
    printer("Size", "integer", "/status/sizeBytes", 1),
    printer("Age", "date", "/metadata/creationTimestamp", 0),
];

struct KindDef {
    k: K,
    group: &'static str,
    version: &'static str,
    plural: &'static str,
    singular: &'static str,
    kind: &'static str,
    namespaced: bool,
    short_names: &'static [&'static str],
    /// Member of kubectl's `all` category.
    all: bool,
    columns: &'static [Col],
}

impl KindDef {
    fn api_version(&self) -> String {
        if self.group.is_empty() { self.version.to_owned() } else { format!("{}/{}", self.group, self.version) }
    }

    /// `pods`, `deployments.apps`: the form used in Status messages.
    fn qualified(&self) -> String {
        if self.group.is_empty() { self.plural.to_owned() } else { format!("{}.{}", self.plural, self.group) }
    }

    /// Custom resources keep `kind`/`apiVersion` on list items and print via JSON paths.
    fn custom(&self) -> bool {
        matches!(self.k, K::Rollout | K::ClusterBackup)
    }

    /// `(subresource, response kind, verbs)` advertised by discovery (none are served).
    fn subresources(&self) -> &'static [(&'static str, &'static str, &'static [&'static str])] {
        const STATUS: &[&str] = &["get", "patch", "update"];
        match self.k {
            K::Pod => &[("log", "Pod", &["get"]), ("status", "Pod", STATUS)],
            K::Node => &[("status", "Node", STATUS)],
            K::Deployment => &[("scale", "Scale", STATUS), ("status", "Deployment", STATUS)],
            K::StatefulSet => &[("scale", "Scale", STATUS), ("status", "StatefulSet", STATUS)],
            K::Rollout => &[("status", "Rollout", STATUS)],
            _ => &[],
        }
    }
}

#[allow(clippy::too_many_arguments)]
const fn kind(
    k: K,
    group: &'static str,
    version: &'static str,
    plural: &'static str,
    singular: &'static str,
    kind: &'static str,
    namespaced: bool,
    short_names: &'static [&'static str],
    all: bool,
    columns: &'static [Col],
) -> KindDef {
    KindDef { k, group, version, plural, singular, kind, namespaced, short_names, all, columns }
}

/// Indexed by `K as usize`.
static KINDS: [KindDef; 17] = [
    kind(K::Namespace, "", "v1", "namespaces", "namespace", "Namespace", false, &["ns"], false, NAMESPACE_COLS),
    kind(K::Node, "", "v1", "nodes", "node", "Node", false, &["no"], false, NODE_COLS),
    kind(K::Pod, "", "v1", "pods", "pod", "Pod", true, &["po"], true, POD_COLS),
    kind(K::Service, "", "v1", "services", "service", "Service", true, &["svc"], true, SERVICE_COLS),
    kind(K::ConfigMap, "", "v1", "configmaps", "configmap", "ConfigMap", true, &["cm"], false, CONFIGMAP_COLS),
    kind(K::Secret, "", "v1", "secrets", "secret", "Secret", true, &[], false, SECRET_COLS),
    kind(
        K::Pvc,
        "",
        "v1",
        "persistentvolumeclaims",
        "persistentvolumeclaim",
        "PersistentVolumeClaim",
        true,
        &["pvc"],
        false,
        PVC_COLS,
    ),
    kind(K::Event, "", "v1", "events", "event", "Event", true, &["ev"], false, EVENT_COLS),
    kind(
        K::Deployment,
        "apps",
        "v1",
        "deployments",
        "deployment",
        "Deployment",
        true,
        &["deploy"],
        true,
        DEPLOYMENT_COLS,
    ),
    kind(K::ReplicaSet, "apps", "v1", "replicasets", "replicaset", "ReplicaSet", true, &["rs"], true, REPLICASET_COLS),
    kind(K::DaemonSet, "apps", "v1", "daemonsets", "daemonset", "DaemonSet", true, &["ds"], true, DAEMONSET_COLS),
    kind(
        K::StatefulSet,
        "apps",
        "v1",
        "statefulsets",
        "statefulset",
        "StatefulSet",
        true,
        &["sts"],
        true,
        STATEFULSET_COLS,
    ),
    kind(K::Job, "batch", "v1", "jobs", "job", "Job", true, &[], true, JOB_COLS),
    kind(K::CronJob, "batch", "v1", "cronjobs", "cronjob", "CronJob", true, &["cj"], true, CRONJOB_COLS),
    kind(
        K::Crd,
        "apiextensions.k8s.io",
        "v1",
        "customresourcedefinitions",
        "customresourcedefinition",
        "CustomResourceDefinition",
        false,
        &["crd", "crds"],
        false,
        CRD_COLS,
    ),
    kind(K::Rollout, "argoproj.io", "v1alpha1", "rollouts", "rollout", "Rollout", true, &["ro"], true, ROLLOUT_COLS),
    kind(
        K::ClusterBackup,
        "demo.kuboid.dev",
        "v1",
        "clusterbackups",
        "clusterbackup",
        "ClusterBackup",
        false,
        &["cb"],
        false,
        CLUSTERBACKUP_COLS,
    ),
];

const VERBS: &[&str] = &["create", "delete", "deletecollection", "get", "list", "patch", "update", "watch"];

/// Discovery-only resources that cannot be listed: `(group, version, plural, singular, kind,
/// namespaced)`, all create-only. They exist so clients are exercised on filtering them out.
const EXTRA: &[(&str, &str, &str, &str, &str, bool)] = &[
    ("", "v1", "bindings", "binding", "Binding", true),
    (
        "authorization.k8s.io",
        "v1",
        "selfsubjectaccessreviews",
        "selfsubjectaccessreview",
        "SelfSubjectAccessReview",
        false,
    ),
];

fn def(k: K) -> &'static KindDef {
    &KINDS[k as usize]
}

fn kind_index(group: &str, version: &str, plural: &str) -> Option<usize> {
    KINDS.iter().position(|d| d.group == group && d.version == version && d.plural == plural)
}

/// Distinct `(group, version)` pairs in first-seen order.
fn group_versions() -> Vec<(&'static str, &'static str)> {
    let mut out: Vec<(&str, &str)> = Vec::new();
    let all = KINDS.iter().map(|d| (d.group, d.version)).chain(EXTRA.iter().map(|e| (e.0, e.1)));
    for gv in all {
        if !out.contains(&gv) {
            out.push(gv);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Small utilities: hashing, RNG, time
// ---------------------------------------------------------------------------------------------

/// splitmix64 finaliser: a cheap, well-distributed 64-bit hash step.
fn mix(x: u64) -> u64 {
    let x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn fnv(seed: u64, parts: &[&str]) -> u64 {
    let mut x = seed ^ 0xCBF2_9CE4_8422_2325;
    for part in parts {
        for b in part.bytes().chain([0xFF]) {
            x = (x ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    mix(x)
}

/// xorshift64* generator used by the churn task.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(mix(seed) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `0..n` (0 when `n == 0`).
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { ((self.next() >> 11) % n as u64) as usize }
    }
}

/// The alphabet of `k8s.io/apimachinery/pkg/util/rand.String`.
const ALPHA: &[u8; 27] = b"bcdfghjklmnpqrstvwxz2456789";

/// `random` hash-derived characters, followed (when `ord` is given) by `ord` in base 27 padded
/// to two digits, which makes suffixes unique per ordinal.
fn suffix(mut h: u64, ord: Option<usize>, random: usize) -> String {
    let mut out = String::with_capacity(random + 2);
    for _ in 0..random {
        out.push(ALPHA[(h % 27) as usize] as char);
        h /= 27;
    }
    if let Some(mut ord) = ord {
        let mut digits = Vec::new();
        while ord > 0 || digits.len() < 2 {
            digits.push(ALPHA[ord % 27] as char);
            ord /= 27;
        }
        out.extend(digits.iter().rev());
    }
    out
}

const DAY: i64 = 86_400;

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Unix seconds → `2006-01-02T15:04:05Z` (Howard Hinnant's civil-from-days).
fn rfc3339(t: i64) -> String {
    let (days, secs) = (t.div_euclid(DAY), t.rem_euclid(DAY));
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

/// `k8s.io/apimachinery/pkg/util/duration.HumanDuration`.
fn human_duration(secs: i64) -> String {
    let (minutes, hours) = (secs / 60, secs / 3600);
    if secs < -1 {
        "<invalid>".to_owned()
    } else if secs < 0 {
        "0s".to_owned()
    } else if secs < 120 {
        format!("{secs}s")
    } else if minutes < 10 {
        if secs % 60 == 0 { format!("{minutes}m") } else { format!("{minutes}m{}s", secs % 60) }
    } else if minutes < 180 {
        format!("{minutes}m")
    } else if hours < 8 {
        if minutes % 60 == 0 { format!("{hours}h") } else { format!("{hours}h{}m", minutes % 60) }
    } else if hours < 48 {
        format!("{hours}h")
    } else if hours < 24 * 8 {
        if hours % 24 == 0 { format!("{}d", hours / 24) } else { format!("{}d{}h", hours / 24, hours % 24) }
    } else if hours < 24 * 365 * 2 {
        format!("{}d", hours / 24)
    } else if hours < 24 * 365 * 8 {
        let days = hours / 24 % 365;
        if days == 0 { format!("{}y", hours / 24 / 365) } else { format!("{}y{days}d", hours / 24 / 365) }
    } else {
        format!("{}y", hours / 24 / 365)
    }
}

/// String at a JSON pointer, or `""`.
fn gs<'a>(v: &'a Value, pointer: &str) -> &'a str {
    v.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

/// Integer at a JSON pointer, or 0.
fn gi(v: &Value, pointer: &str) -> i64 {
    v.pointer(pointer).and_then(Value::as_i64).unwrap_or(0)
}

/// Overwrites the value at an existing JSON pointer (no-op when the path is absent).
fn set(v: &mut Value, pointer: &str, value: impl Into<Value>) {
    if let Some(slot) = v.pointer_mut(pointer) {
        *slot = value.into();
    }
}

fn meta_mut(v: &mut Value) -> Option<&mut Map<String, Value>> {
    v.get_mut("metadata").and_then(Value::as_object_mut)
}

// ---------------------------------------------------------------------------------------------
// World: pure, seed-driven generation of every initial object
// ---------------------------------------------------------------------------------------------

const SYSTEM_NAMESPACES: [&str; 4] = ["default", "kube-system", "kube-public", "kube-node-lease"];
const TEAMS: [&str; 30] = [
    "payments",
    "checkout",
    "search",
    "identity",
    "billing",
    "catalog",
    "inventory",
    "shipping",
    "notifications",
    "analytics",
    "growth",
    "platform",
    "observability",
    "ingest",
    "media",
    "recommendations",
    "fraud",
    "ledger",
    "onboarding",
    "support",
    "marketplace",
    "pricing",
    "reporting",
    "gateway",
    "sessions",
    "webhooks",
    "exports",
    "scheduler",
    "audit",
    "experiments",
];
const ENVS: [&str; 5] = ["dev", "staging", "prod", "perf", "sandbox"];
const APPS: &[&str] = &[
    "api-gateway",
    "auth-service",
    "cart",
    "catalog-api",
    "checkout-web",
    "config-server",
    "email-worker",
    "feature-flags",
    "frontend",
    "graphql-router",
    "image-resizer",
    "ingest-worker",
    "invoice-renderer",
    "ledger-api",
    "metrics-relay",
    "notification-hub",
    "order-processor",
    "payment-router",
    "profile-service",
    "rate-limiter",
    "recommendation-engine",
    "search-indexer",
    "session-store",
    "shipping-estimator",
    "sso-proxy",
    "stream-consumer",
    "tax-calculator",
    "thumbnailer",
    "user-directory",
    "webhook-dispatcher",
];
const STATEFUL_APPS: &[&str] =
    &["postgres", "redis", "kafka", "zookeeper", "elasticsearch", "rabbitmq", "etcd", "minio"];
const DAEMON_APPS: &[&str] =
    &["node-exporter", "fluent-bit", "datadog-agent", "cilium", "csi-node-driver", "kube-proxy"];
const CRON_APPS: &[&str] =
    &["db-backup", "report-generator", "cache-warmer", "session-cleanup", "reindex", "cert-rotator"];
const JOB_APPS: &[&str] = &["db-migrate", "data-import", "schema-check", "smoke-test"];
const NAME_LABEL: &str = "app.kubernetes.io/name";
/// `(type, reason, message)` for generated events.
const EVENT_REASONS: &[(&str, &str, &str)] = &[
    ("Normal", "Scheduled", "Successfully assigned pod to node"),
    ("Normal", "Pulling", "Pulling image"),
    ("Normal", "Pulled", "Successfully pulled image in 1.87s (1.87s including waiting)"),
    ("Normal", "Created", "Created container"),
    ("Normal", "Started", "Started container"),
    ("Normal", "Killing", "Stopping container"),
    ("Warning", "BackOff", "Back-off restarting failed container"),
    ("Warning", "Unhealthy", "Readiness probe failed: HTTP probe failed with statuscode: 503"),
    ("Warning", "FailedScheduling", "0/3 nodes are available: 3 Insufficient memory."),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PodState {
    Running,
    Pending,
    CrashLoop,
    ImagePull,
    Terminating,
    Completed,
    Error,
}

struct World {
    cfg: MockConfig,
    /// "Now" for generated timestamps.
    base: i64,
}

impl World {
    fn new(cfg: MockConfig) -> Self {
        let base = cfg.base_time.unwrap_or_else(now_secs);
        Self { cfg, base }
    }

    fn h(&self, k: K, ns: usize, i: usize) -> u64 {
        mix(mix(mix(self.cfg.seed ^ ((k as u64 + 1) << 48)) ^ ns as u64) ^ i as u64)
    }

    /// Deterministic RFC 4122-shaped uid. `salt` is 0 for generated objects (so owner
    /// references can be computed without a lookup) and a resourceVersion for later additions.
    fn uid(&self, k: K, ns: &str, name: &str, salt: u64) -> String {
        let a = fnv(self.cfg.seed ^ salt.rotate_left(17), &[def(k).plural, ns, name]);
        let b = mix(a);
        format!(
            "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
            a >> 32,
            (a >> 16) & 0xFFFF,
            a & 0xFFF,
            0x8000 | ((b >> 48) & 0x3FFF),
            b & 0xFFFF_FFFF_FFFF
        )
    }

    /// Objects per namespace for namespaced kinds, total for cluster-scoped ones.
    fn count(&self, k: K) -> usize {
        let c = &self.cfg;
        match k {
            K::Namespace => c.namespaces,
            K::Node => c.nodes,
            K::Pod => c.pods_per_namespace,
            K::Service => c.services_per_namespace,
            K::ConfigMap => c.configmaps_per_namespace,
            K::Secret => c.secrets_per_namespace,
            K::Pvc => c.pvcs_per_namespace,
            K::Event => c.events_per_namespace,
            K::Deployment | K::ReplicaSet => c.deployments_per_namespace,
            K::DaemonSet => c.daemonsets_per_namespace,
            K::StatefulSet => c.statefulsets_per_namespace,
            K::Job => c.jobs_per_namespace,
            K::CronJob => c.cronjobs_per_namespace,
            K::Crd => 2,
            K::Rollout => c.rollouts_per_namespace,
            K::ClusterBackup => c.cluster_backups,
        }
    }

    fn ns_name(&self, i: usize) -> String {
        if let Some(name) = SYSTEM_NAMESPACES.get(i) {
            return (*name).to_owned();
        }
        let i = i - SYSTEM_NAMESPACES.len();
        let (team, env) = (TEAMS[i % TEAMS.len()], ENVS[i / TEAMS.len() % ENVS.len()]);
        match i / (TEAMS.len() * ENVS.len()) {
            0 => format!("{team}-{env}"),
            round => format!("{team}-{env}-{round}"),
        }
    }

    /// `(name, internal IP)` of node `i`.
    fn node(&self, i: usize) -> (String, String) {
        let ip = format!("10.{}.{}.{}", 16 + i % 3, i / 3 / 250, i / 3 % 250 + 4);
        (format!("ip-{}.us-west-2.compute.internal", ip.replace('.', "-")), ip)
    }

    /// The `i`-th name from `list` for namespace `ns`, unique in `i`.
    fn app(&self, list: &[&'static str], ns: usize, i: usize) -> String {
        let base = list[(ns * 7 + i) % list.len()];
        match i / list.len() {
            0 => base.to_owned(),
            round => format!("{base}-{round}"),
        }
    }

    fn workloads(&self) -> usize {
        let c = &self.cfg;
        c.deployments_per_namespace + c.statefulsets_per_namespace + c.daemonsets_per_namespace + c.jobs_per_namespace
    }

    /// Pods are dealt round-robin to the namespace's workloads: `(owner kind, owner index,
    /// ordinal among that owner's pods)`. `None` when the namespace has no workloads.
    fn pod_owner(&self, j: usize) -> Option<(K, usize, usize)> {
        let c = &self.cfg;
        let w = self.workloads();
        if w == 0 {
            return None;
        }
        let (slot, ord) = (j % w, j / w);
        let (d, s, ds) = (c.deployments_per_namespace, c.statefulsets_per_namespace, c.daemonsets_per_namespace);
        Some(if slot < d {
            (K::ReplicaSet, slot, ord)
        } else if slot < d + s {
            (K::StatefulSet, slot - d, ord)
        } else if slot < d + s + ds {
            (K::DaemonSet, slot - d - s, ord)
        } else {
            (K::Job, slot - d - s - ds, ord)
        })
    }

    /// `(desired, ready)` pod counts of workload `i` of kind `k` (inverse of [`Self::pod_owner`]).
    fn replicas(&self, ns: usize, k: K, i: usize) -> (i64, i64) {
        let c = &self.cfg;
        let slot = i + match k {
            K::StatefulSet => c.deployments_per_namespace,
            K::DaemonSet => c.deployments_per_namespace + c.statefulsets_per_namespace,
            K::Job => c.deployments_per_namespace + c.statefulsets_per_namespace + c.daemonsets_per_namespace,
            _ => 0,
        };
        let pods = (slot..c.pods_per_namespace).step_by(self.workloads().max(1));
        let (mut total, mut ready) = (0, 0);
        for j in pods {
            total += 1;
            ready += i64::from(self.pod_state(ns, j) == PodState::Running);
        }
        (total, ready)
    }

    fn pod_state(&self, ns: usize, j: usize) -> PodState {
        let r = (self.h(K::Pod, ns, j) >> 40) % 100;
        if matches!(self.pod_owner(j), Some((K::Job, ..))) {
            return match r {
                0..85 => PodState::Completed,
                85..93 => PodState::Running,
                _ => PodState::Error,
            };
        }
        match r {
            0..86 => PodState::Running,
            86..90 => PodState::Pending,
            90..94 => PodState::CrashLoop,
            94..96 => PodState::ImagePull,
            96..98 => PodState::Terminating,
            _ => PodState::Error,
        }
    }

    /// Hash that decides a workload's pod template; a ReplicaSet shares its Deployment's.
    fn template_hash(&self, k: K, ns: usize, i: usize) -> u64 {
        self.h(if k == K::ReplicaSet { K::Deployment } else { k }, ns, i)
    }

    /// The pod an event is about, or the namespace itself when there are no pods.
    fn event_target(&self, ns: usize, i: usize) -> (K, String) {
        match self.cfg.pods_per_namespace {
            0 => (K::Namespace, self.ns_name(ns)),
            pods => (K::Pod, self.name(K::Pod, ns, (self.h(K::Event, ns, i) >> 8) as usize % pods)),
        }
    }

    fn name(&self, k: K, ns: usize, i: usize) -> String {
        let c = &self.cfg;
        match k {
            K::Namespace => self.ns_name(i),
            K::Node => self.node(i).0,
            K::Deployment => self.app(APPS, ns, i),
            K::ReplicaSet => format!("{}-{}", self.app(APPS, ns, i), suffix(self.h(K::ReplicaSet, ns, i), None, 10)),
            K::StatefulSet => self.app(STATEFUL_APPS, ns, i),
            K::DaemonSet => self.app(DAEMON_APPS, ns, i),
            K::CronJob => self.app(CRON_APPS, ns, i),
            K::Job => match c.cronjobs_per_namespace {
                0 => format!("{}-{i}", self.app(JOB_APPS, ns, i)),
                cj => format!("{}-{}", self.name(K::CronJob, ns, i % cj), self.created(K::Job, ns, i) / 60),
            },
            K::Pod => match self.pod_owner(i) {
                None => format!("pod-{i}"),
                Some((K::StatefulSet, owner, ord)) => format!("{}-{ord}", self.name(K::StatefulSet, ns, owner)),
                Some((owner_kind, owner, ord)) => {
                    format!("{}-{}", self.name(owner_kind, ns, owner), suffix(self.h(K::Pod, ns, i), Some(ord), 3))
                }
            },
            K::Service if i < c.deployments_per_namespace => self.app(APPS, ns, i),
            K::Service => format!("{}-internal", self.app(APPS, ns, i)),
            K::ConfigMap if i == 0 => "kube-root-ca.crt".to_owned(),
            K::ConfigMap => format!("{}-config", self.app(APPS, ns, i - 1)),
            K::Secret => format!("{}-{}", self.app(APPS, ns, i), ["tls", "credentials", "token"][i % 3]),
            K::Pvc => match c.statefulsets_per_namespace {
                0 => format!("data-{i}"),
                s => format!("data-{}-{}", self.name(K::StatefulSet, ns, i % s), i / s),
            },
            K::Event => format!("{}.{:016x}", self.event_target(ns, i).1, self.h(K::Event, ns, i)),
            K::Crd => ["rollouts.argoproj.io", "clusterbackups.demo.kuboid.dev"][i % 2].to_owned(),
            K::Rollout => format!("{}-canary", self.app(APPS, ns, i)),
            K::ClusterBackup => format!("{}-{i:03}", ["daily", "hourly", "weekly"][i % 3]),
        }
    }

    /// Creation time (unix seconds), skewed towards recent.
    fn created(&self, k: K, ns: usize, i: usize) -> i64 {
        let (min, max) = match k {
            K::Namespace | K::Crd => (30 * DAY, 700 * DAY),
            K::Node => (DAY, 120 * DAY),
            K::Pod => (120, 45 * DAY),
            K::Event => (5, 3600),
            // One job per cron job per hour, on the minute (the name embeds the minute).
            K::Job => return (self.base - 3600 * (i / self.cfg.cronjobs_per_namespace.max(1) + 1) as i64) / 60 * 60,
            _ => (DAY, 400 * DAY),
        };
        let r = ((self.h(k, ns, i) >> 13) % 1000) as i64;
        self.base - min - (max - min) * r * r / 1_000_000
    }

    fn meta(&self, o: &Obj, labels: Value) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("name".to_owned(), Value::from(&*o.name));
        if def(o.k).namespaced {
            m.insert("namespace".to_owned(), Value::from(&*o.ns));
        }
        m.insert("uid".to_owned(), self.uid(o.k, &o.ns, &o.name, 0).into());
        m.insert("resourceVersion".to_owned(), o.rv.to_string().into());
        m.insert("creationTimestamp".to_owned(), rfc3339(o.created).into());
        if !labels.is_null() {
            m.insert("labels".to_owned(), labels);
        }
        m
    }

    fn owner_refs(&self, k: K, ns: &str, name: &str) -> Value {
        json!([{
            "apiVersion": def(k).api_version(), "kind": def(k).kind, "name": name,
            "uid": self.uid(k, ns, name, 0), "controller": true, "blockOwnerDeletion": true,
        }])
    }

    fn app_labels(app: &str, h: u64) -> Value {
        json!({
            NAME_LABEL: app,
            "app.kubernetes.io/instance": app,
            "app.kubernetes.io/managed-by": "Helm",
            "tier": (["frontend", "backend", "data"][(h >> 5) as usize % 3]),
        })
    }

    fn containers(app: &str, h: u64) -> Value {
        let version = format!("v{}.{}.{}", 1 + h % 4, (h >> 8) % 30, (h >> 16) % 20);
        let (cpu, memory) =
            [("100m", "128Mi"), ("250m", "256Mi"), ("500m", "512Mi"), ("1", "1Gi")][(h >> 28) as usize % 4];
        let mut containers = vec![json!({
            "name": app,
            "image": format!("ghcr.io/acme/{app}:{version}"),
            "imagePullPolicy": "IfNotPresent",
            "ports": [{"name": "http", "containerPort": 8080, "protocol": "TCP"}],
            "env": [{"name": "LOG_LEVEL", "value": "info"}],
            "resources": {"requests": {"cpu": cpu, "memory": memory}, "limits": {"memory": memory}},
        })];
        if (h >> 24).is_multiple_of(5) {
            containers.push(json!({
                "name": "istio-proxy",
                "image": "docker.io/istio/proxyv2:1.24.2",
                "imagePullPolicy": "IfNotPresent",
                "resources": {"requests": {"cpu": "50m", "memory": "64Mi"}},
            }));
        }
        Value::Array(containers)
    }

    fn pod_spec(app: &str, h: u64, restart_policy: &str) -> Value {
        json!({
            "containers": Self::containers(app, h),
            "restartPolicy": restart_policy,
            "serviceAccountName": app,
            "terminationGracePeriodSeconds": 30,
            "dnsPolicy": "ClusterFirst",
            "schedulerName": "default-scheduler",
        })
    }

    fn template(app: &str, h: u64, restart_policy: &str) -> Value {
        json!({"metadata": {"labels": Self::app_labels(app, h)}, "spec": Self::pod_spec(app, h, restart_policy)})
    }

    /// Builds the full JSON of generated object `i` of namespace `ns` (0 for cluster-scoped).
    fn generate(&self, o: &Obj, ns: usize, i: usize) -> Value {
        let h = self.h(o.k, ns, i);
        let name = &*o.name;
        let api_version = def(o.k).api_version();
        let kind = def(o.k).kind;
        let selector = json!({"matchLabels": {NAME_LABEL: name}});
        let (spec_key, spec, status, meta) = match o.k {
            K::Namespace => {
                let meta = self.meta(o, json!({"kubernetes.io/metadata.name": name}));
                ("spec", json!({"finalizers": ["kubernetes"]}), json!({"phase": "Active"}), meta)
            }
            K::Node => return self.node_json(o, i, h),
            K::Pod => return self.pod_json(o, ns, i, h),
            K::Event => {
                let (target_kind, target) = self.event_target(ns, i);
                let uid = self.uid(target_kind, if target_kind == K::Pod { &o.ns } else { "" }, &target, 0);
                let last = o.created + (self.base - o.created) * ((h >> 20) % 100) as i64 / 100;
                return self.event_json(
                    &o.ns,
                    name,
                    o.rv,
                    (target_kind, &target, &uid),
                    h,
                    o.created,
                    last,
                    1 + (h >> 30) % 12,
                );
            }
            K::Service => {
                let headless = i >= self.cfg.deployments_per_namespace && h.is_multiple_of(3);
                let ty = if headless {
                    "ClusterIP"
                } else {
                    ["ClusterIP", "ClusterIP", "ClusterIP", "NodePort", "LoadBalancer"][(h >> 9) as usize % 5]
                };
                let cluster_ip = if headless {
                    "None".to_owned()
                } else {
                    format!("172.20.{}.{}", (h >> 16) % 256, 1 + (h >> 24) % 254)
                };
                let mut port = json!({"name": "http", "port": 80, "targetPort": 8080, "protocol": "TCP"});
                if ty != "ClusterIP" {
                    port["nodePort"] = (30_000 + (h >> 34) % 2768).into();
                }
                let ingress = match ty {
                    "LoadBalancer" if !h.is_multiple_of(7) => {
                        json!({"ingress": [{"hostname": format!("a{:016x}.elb.us-west-2.amazonaws.com", mix(h))}]})
                    }
                    _ => json!({}),
                };
                let app = name.trim_end_matches("-internal");
                let spec = json!({
                    "type": ty, "clusterIP": cluster_ip, "clusterIPs": [cluster_ip], "ports": [port],
                    "selector": {NAME_LABEL: app}, "sessionAffinity": "None", "ipFamilies": ["IPv4"],
                    "ipFamilyPolicy": "SingleStack", "internalTrafficPolicy": "Cluster",
                });
                ("spec", spec, json!({"loadBalancer": ingress}), self.meta(o, Self::app_labels(app, h)))
            }
            K::ConfigMap => {
                let data = if i == 0 {
                    json!({"ca.crt": "-----BEGIN CERTIFICATE-----\nMIIDemoOnly\n-----END CERTIFICATE-----\n"})
                } else {
                    json!({
                        "application.yaml": format!("server:\n  port: 8080\nlogging:\n  level: {}\n", ["info", "debug", "warn"][h as usize % 3]),
                        "LOG_FORMAT": "json",
                        "FEATURE_FLAGS": format!("flag-{:x}", h & 0xFFFF),
                    })
                };
                let mut out = json!({"apiVersion": api_version, "kind": kind, "metadata": self.meta(o, Value::Null)});
                out["data"] = data;
                return out;
            }
            K::Secret => {
                let (ty, data) = match i % 3 {
                    0 => ("kubernetes.io/tls", json!({"tls.crt": "cmVkYWN0ZWQ=", "tls.key": "cmVkYWN0ZWQ="})),
                    1 => ("Opaque", json!({"username": "ZGVtbw==", "password": "cmVkYWN0ZWQ="})),
                    _ => ("Opaque", json!({"token": "cmVkYWN0ZWQ="})),
                };
                let mut out = json!({"apiVersion": api_version, "kind": kind, "metadata": self.meta(o, Value::Null)});
                out["type"] = ty.into();
                out["data"] = data;
                return out;
            }
            K::Pvc => {
                let size = ["10Gi", "20Gi", "50Gi", "100Gi"][h as usize % 4];
                let bound = !h.is_multiple_of(20);
                let spec = json!({
                    "accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": size}},
                    "storageClassName": "gp3", "volumeMode": "Filesystem",
                    "volumeName": if bound { format!("pvc-{}", self.uid(K::Pvc, &o.ns, name, 0)) } else { String::new() },
                });
                let status = if bound {
                    json!({"phase": "Bound", "accessModes": ["ReadWriteOnce"], "capacity": {"storage": size}})
                } else {
                    json!({"phase": "Pending"})
                };
                ("spec", spec, status, self.meta(o, Value::Null))
            }
            K::Deployment => {
                let (replicas, ready) = self.replicas(ns, K::ReplicaSet, i);
                let generation = 1 + h % 9;
                let mut meta = self.meta(o, Self::app_labels(name, h));
                meta.insert("generation".to_owned(), generation.into());
                meta.insert(
                    "annotations".to_owned(),
                    json!({"deployment.kubernetes.io/revision": generation.to_string()}),
                );
                let spec = json!({
                    "replicas": replicas, "selector": selector,
                    "strategy": {"type": "RollingUpdate", "rollingUpdate": {"maxSurge": "25%", "maxUnavailable": "25%"}},
                    "revisionHistoryLimit": 10, "progressDeadlineSeconds": 600,
                    "template": Self::template(name, h, "Always"),
                });
                let available = if ready == replicas { "True" } else { "False" };
                let status = json!({
                    "observedGeneration": generation, "replicas": replicas, "updatedReplicas": replicas,
                    "readyReplicas": ready, "availableReplicas": ready,
                    "conditions": [
                        {"type": "Available", "status": available, "reason": "MinimumReplicasAvailable", "lastTransitionTime": rfc3339(o.created + 60)},
                        {"type": "Progressing", "status": "True", "reason": "NewReplicaSetAvailable", "lastTransitionTime": rfc3339(o.created + 60)},
                    ],
                });
                ("spec", spec, status, meta)
            }
            K::ReplicaSet => {
                let app = self.name(K::Deployment, ns, i);
                let th = self.template_hash(K::ReplicaSet, ns, i);
                let hash = suffix(h, None, 10);
                let (replicas, ready) = self.replicas(ns, K::ReplicaSet, i);
                let mut labels = Self::app_labels(&app, th);
                labels["pod-template-hash"] = hash.as_str().into();
                let mut template = Self::template(&app, th, "Always");
                template["metadata"]["labels"] = labels.clone();
                let mut meta = self.meta(o, labels);
                meta.insert("ownerReferences".to_owned(), self.owner_refs(K::Deployment, &o.ns, &app));
                meta.insert("generation".to_owned(), 1.into());
                let spec = json!({
                    "replicas": replicas,
                    "selector": {"matchLabels": {NAME_LABEL: app, "pod-template-hash": hash}},
                    "template": template,
                });
                let status = json!({
                    "observedGeneration": 1, "replicas": replicas, "fullyLabeledReplicas": replicas,
                    "readyReplicas": ready, "availableReplicas": ready,
                });
                ("spec", spec, status, meta)
            }
            K::DaemonSet => {
                let (desired, ready) = self.replicas(ns, K::DaemonSet, i);
                let spec = json!({
                    "selector": selector, "template": Self::template(name, h, "Always"),
                    "updateStrategy": {"type": "RollingUpdate", "rollingUpdate": {"maxSurge": 0, "maxUnavailable": 1}},
                    "revisionHistoryLimit": 10,
                });
                let status = json!({
                    "desiredNumberScheduled": desired, "currentNumberScheduled": desired, "numberReady": ready,
                    "updatedNumberScheduled": desired, "numberAvailable": ready, "numberMisscheduled": 0,
                    "observedGeneration": 1,
                });
                ("spec", spec, status, self.meta(o, Self::app_labels(name, h)))
            }
            K::StatefulSet => {
                let (replicas, ready) = self.replicas(ns, K::StatefulSet, i);
                let spec = json!({
                    "replicas": replicas, "serviceName": name, "selector": selector,
                    "template": Self::template(name, h, "Always"), "podManagementPolicy": "OrderedReady",
                    "updateStrategy": {"type": "RollingUpdate"},
                });
                let status = json!({
                    "observedGeneration": 1, "replicas": replicas, "readyReplicas": ready,
                    "currentReplicas": replicas, "updatedReplicas": replicas, "availableReplicas": ready,
                });
                ("spec", spec, status, self.meta(o, Self::app_labels(name, h)))
            }
            K::Job => {
                let (pods, _) = self.replicas(ns, K::Job, i);
                let done = pods == 0
                    || (0..pods as usize).all(|ord| {
                        let slot = self.workloads() - self.cfg.jobs_per_namespace + i;
                        self.pod_state(ns, slot + ord * self.workloads()) == PodState::Completed
                    });
                let mut meta = self.meta(o, json!({"job-name": name}));
                if self.cfg.cronjobs_per_namespace > 0 {
                    let owner = self.name(K::CronJob, ns, i % self.cfg.cronjobs_per_namespace);
                    meta.insert("ownerReferences".to_owned(), self.owner_refs(K::CronJob, &o.ns, &owner));
                }
                let spec = json!({
                    "completions": 1, "parallelism": 1, "backoffLimit": 6,
                    "selector": {"matchLabels": {"batch.kubernetes.io/job-name": name}},
                    "template": Self::template(name, h, "Never"),
                });
                let status = if done {
                    json!({
                        "startTime": rfc3339(o.created), "completionTime": rfc3339(o.created + 20 + (h % 600) as i64),
                        "succeeded": 1,
                        "conditions": [{"type": "Complete", "status": "True", "lastTransitionTime": rfc3339(o.created + 20)}],
                    })
                } else {
                    json!({"startTime": rfc3339(o.created), "active": 1})
                };
                ("spec", spec, status, meta)
            }
            K::CronJob => {
                let spec = json!({
                    "schedule": (["0 * * * *", "*/15 * * * *", "30 2 * * *", "0 */6 * * *"][h as usize % 4]),
                    "concurrencyPolicy": "Forbid", "suspend": h.is_multiple_of(11),
                    "successfulJobsHistoryLimit": 3, "failedJobsHistoryLimit": 1,
                    "jobTemplate": {"spec": {"template": Self::template(name, h, "OnFailure")}},
                });
                let last = self.base / 3600 * 3600;
                let status = json!({"lastScheduleTime": rfc3339(last), "lastSuccessfulTime": rfc3339(last + 42)});
                ("spec", spec, status, self.meta(o, Self::app_labels(name, h)))
            }
            K::Crd => return self.crd_json(o, if i.is_multiple_of(2) { K::Rollout } else { K::ClusterBackup }),
            K::Rollout => {
                let replicas = 1 + h % 6;
                let available = replicas - u64::from(h.is_multiple_of(9));
                let spec = json!({
                    "replicas": replicas, "selector": selector, "template": Self::template(name, h, "Always"),
                    "strategy": {"canary": {"steps": [{"setWeight": 20}, {"pause": {"duration": "5m"}}, {"setWeight": 100}]}},
                });
                let status = json!({
                    "replicas": replicas, "updatedReplicas": replicas, "availableReplicas": available,
                    "phase": if available == replicas { "Healthy" } else { "Progressing" },
                    "currentPodHash": suffix(h, None, 10),
                });
                ("spec", spec, status, self.meta(o, Self::app_labels(name, h)))
            }
            K::ClusterBackup => {
                let spec = json!({
                    "schedule": (["0 3 * * *", "0 * * * *", "0 4 * * 0"][i % 3]), "retention": "30d",
                    "target": format!("s3://backups-{}/cluster", ENVS[h as usize % ENVS.len()]),
                });
                let status = match h % 8 {
                    0 => json!({"phase": "Pending"}),
                    _ => json!({
                        "phase": if h % 8 == 1 { "Failed" } else { "Completed" },
                        "lastBackupTime": rfc3339(self.base - 60 - (h >> 12) as i64 % DAY),
                        "sizeBytes": 1_000_000 + (h >> 20) % 50_000_000_000,
                    }),
                };
                ("spec", spec, status, self.meta(o, Value::Null))
            }
        };
        let mut out = json!({"apiVersion": api_version, "kind": kind, "metadata": meta});
        out[spec_key] = spec;
        out["status"] = status;
        out
    }

    fn node_json(&self, o: &Obj, i: usize, h: u64) -> Value {
        let (name, ip) = self.node(i);
        let zone = ["us-west-2a", "us-west-2b", "us-west-2c"][i % 3];
        let instance = ["m6i.2xlarge", "m6i.4xlarge", "c6i.4xlarge", "r6i.2xlarge"][(h >> 4) as usize % 4];
        let role = if i < 3 { "control-plane" } else { "worker" };
        let ready = h % 50 != 7;
        let heartbeat = rfc3339(self.base - (h >> 9) as i64 % 60);
        let transition = rfc3339(o.created + 30);
        let condition = |ty: &str, status: &str, reason: &str| json!({"type": ty, "status": status, "reason": reason, "lastHeartbeatTime": heartbeat, "lastTransitionTime": transition});
        let mut labels = json!({
            "kubernetes.io/hostname": name, "kubernetes.io/arch": "amd64", "kubernetes.io/os": "linux",
            "topology.kubernetes.io/region": "us-west-2", "topology.kubernetes.io/zone": zone,
            "node.kubernetes.io/instance-type": instance,
        });
        labels[format!("node-role.kubernetes.io/{role}")] = "".into();
        let mut spec = json!({"providerID": format!("aws:///{zone}/i-{:017x}", h >> 4), "podCIDR": format!("10.{}.{}.0/24", 32 + i / 256 % 64, i % 256)});
        if h % 40 == 1 {
            spec["unschedulable"] = true.into();
            spec["taints"] = json!([{"key": "node.kubernetes.io/unschedulable", "effect": "NoSchedule"}]);
        }
        let mut addresses =
            vec![json!({"type": "InternalIP", "address": ip}), json!({"type": "Hostname", "address": name})];
        if h.is_multiple_of(4) {
            addresses.push(json!({"type": "ExternalIP", "address": format!("54.{}.{}.{}", (h >> 8) % 256, (h >> 16) % 256, 1 + (h >> 24) % 254)}));
        }
        let resources = json!({"cpu": "16", "memory": "64291740Ki", "pods": "110", "ephemeral-storage": "104845292Ki"});
        json!({
            "apiVersion": "v1", "kind": "Node", "metadata": self.meta(o, labels), "spec": spec,
            "status": {
                "capacity": resources, "allocatable": resources,
                "conditions": [
                    condition("MemoryPressure", "False", "KubeletHasSufficientMemory"),
                    condition("DiskPressure", "False", "KubeletHasNoDiskPressure"),
                    condition("PIDPressure", "False", "KubeletHasSufficientPID"),
                    condition("Ready", if ready { "True" } else { "Unknown" }, if ready { "KubeletReady" } else { "NodeStatusUnknown" }),
                ],
                "addresses": addresses,
                "nodeInfo": {
                    "kubeletVersion": "v1.35.0", "kubeProxyVersion": "v1.35.0", "osImage": "Bottlerocket OS 1.42.0 (aws-k8s-1.35)",
                    "kernelVersion": "6.12.37", "containerRuntimeVersion": "containerd://2.1.4+bottlerocket",
                    "architecture": "amd64", "operatingSystem": "linux",
                    "machineID": format!("{:032x}", u128::from(h) << 64 | u128::from(mix(h))),
                    "systemUUID": self.uid(K::Node, "", &name, 1), "bootID": self.uid(K::Node, "", &name, 2),
                },
            },
        })
    }

    fn pod_json(&self, o: &Obj, ns: usize, j: usize, h: u64) -> Value {
        let state = self.pod_state(ns, j);
        let (app, th, restart_policy, mut labels, owner) = match self.pod_owner(j) {
            None => ("app".to_owned(), h, "Always", Self::app_labels("app", h), None),
            Some((kind, owner, _)) => {
                let owner_name = self.name(kind, ns, owner);
                let app = if kind == K::ReplicaSet { self.name(K::Deployment, ns, owner) } else { owner_name.clone() };
                let th = self.template_hash(kind, ns, owner);
                let mut labels = Self::app_labels(&app, th);
                match kind {
                    K::ReplicaSet => {
                        labels["pod-template-hash"] = suffix(self.h(K::ReplicaSet, ns, owner), None, 10).into()
                    }
                    K::StatefulSet => labels["statefulset.kubernetes.io/pod-name"] = Value::from(&*o.name),
                    K::DaemonSet => labels["controller-revision-hash"] = suffix(th, None, 10).into(),
                    _ => {
                        labels = json!({"job-name": owner_name, "batch.kubernetes.io/job-name": owner_name});
                    }
                }
                (app, th, if kind == K::Job { "Never" } else { "Always" }, labels, Some((kind, owner_name)))
            }
        };
        if h.is_multiple_of(6) {
            labels["version"] = format!("v{}", 1 + h % 4).into();
        }
        let mut meta = self.meta(o, labels);
        meta.insert("annotations".to_owned(), json!({"kubectl.kubernetes.io/default-container": app}));
        if let Some((kind, owner_name)) = &owner {
            if *kind != K::StatefulSet {
                meta.insert("generateName".to_owned(), format!("{owner_name}-").into());
            }
            meta.insert("ownerReferences".to_owned(), self.owner_refs(*kind, &o.ns, owner_name));
        }
        let mut pod = json!({
            "apiVersion": "v1", "kind": "Pod", "metadata": meta,
            "spec": Self::pod_spec(&app, th, restart_policy), "status": {},
        });
        let restarts = match state {
            PodState::CrashLoop => 5 + (h >> 44) % 300,
            PodState::Running | PodState::Terminating if h % 10 >= 7 => 1 + (h >> 44) % 6,
            _ => 0,
        };
        let node = self.node((h >> 20) as usize % self.cfg.nodes.max(1));
        let last_exit = o.created + (self.base - o.created) * ((h >> 50) % 100) as i64 / 100;
        apply_pod_state(&mut pod, state, restarts as i64, &node, last_exit, self.base);
        pod
    }

    /// `target` is `(kind, name, uid)` of the involved object.
    #[allow(clippy::too_many_arguments)]
    fn event_json(
        &self,
        ns: &str,
        name: &str,
        rv: u64,
        target: (K, &str, &str),
        h: u64,
        first: i64,
        last: i64,
        count: u64,
    ) -> Value {
        let (ty, reason, message) = EVENT_REASONS[h as usize % EVENT_REASONS.len()];
        let (target_kind, target_name, target_uid) = target;
        let host = self.node((h >> 36) as usize % self.cfg.nodes.max(1)).0;
        let mut involved =
            json!({"kind": def(target_kind).kind, "name": target_name, "uid": target_uid, "apiVersion": "v1"});
        if target_kind == K::Pod {
            involved["namespace"] = ns.into();
            involved["fieldPath"] = "spec.containers{app}".into();
        }
        json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {
                "name": name, "namespace": ns, "uid": self.uid(K::Event, ns, name, 0),
                "resourceVersion": rv.to_string(), "creationTimestamp": rfc3339(first),
            },
            "involvedObject": involved, "reason": reason, "message": message,
            "source": {"component": "kubelet", "host": host},
            "firstTimestamp": rfc3339(first), "lastTimestamp": rfc3339(last), "count": count, "type": ty,
            "eventTime": null, "reportingComponent": "kubelet", "reportingInstance": host,
        })
    }

    /// The CustomResourceDefinition object describing custom kind `target`.
    fn crd_json(&self, o: &Obj, target: K) -> Value {
        let d = def(target);
        let columns: Vec<Value> = d.columns[1..]
            .iter()
            .map(|c| {
                let mut column = json!({"name": c.name, "type": c.ty, "jsonPath": c.path.replace('/', ".")});
                if c.priority != 0 {
                    column["priority"] = c.priority.into();
                }
                column
            })
            .collect();
        let names = json!({
            "plural": d.plural, "singular": d.singular, "kind": d.kind, "listKind": format!("{}List", d.kind),
            "shortNames": d.short_names,
        });
        let transition = rfc3339(o.created + 1);
        json!({
            "apiVersion": "apiextensions.k8s.io/v1", "kind": "CustomResourceDefinition",
            "metadata": self.meta(o, Value::Null),
            "spec": {
                "group": d.group, "names": names, "scope": if d.namespaced { "Namespaced" } else { "Cluster" },
                "conversion": {"strategy": "None"},
                "versions": [{
                    "name": d.version, "served": true, "storage": true,
                    "schema": {"openAPIV3Schema": {"type": "object", "x-kubernetes-preserve-unknown-fields": true}},
                    "subresources": {"status": {}},
                    "additionalPrinterColumns": columns,
                }],
            },
            "status": {
                "acceptedNames": names, "storedVersions": [d.version],
                "conditions": [
                    {"type": "NamesAccepted", "status": "True", "reason": "NoConflicts", "message": "no conflicts found", "lastTransitionTime": transition},
                    {"type": "Established", "status": "True", "reason": "InitialNamesAccepted", "message": "the initial names have been accepted", "lastTransitionTime": transition},
                ],
            },
        })
    }
}

/// Rewrites a pod's status (and the spec/metadata fields that go with it) for `state`.
/// `node` is `(name, host IP)`; `last_exit` is when the main container last died.
fn apply_pod_state(pod: &mut Value, state: PodState, restarts: i64, node: &(String, String), last_exit: i64, now: i64) {
    let created = parse_rfc3339(gs(pod, "/metadata/creationTimestamp")).unwrap_or(now);
    let started = rfc3339(created + 3);
    let name = gs(pod, "/metadata/name").to_owned();
    let uid_hash = fnv(0, &[gs(pod, "/metadata/uid")]);
    let pod_ip = match gs(pod, "/status/podIP") {
        "" => format!("10.{}.{}.{}", 32 + (uid_hash >> 8) % 64, (uid_hash >> 16) % 256, 1 + (uid_hash >> 24) % 254),
        ip => ip.to_owned(),
    };
    let containers: Vec<(String, String)> = pod
        .pointer("/spec/containers")
        .and_then(Value::as_array)
        .map(|cs| cs.iter().map(|c| (gs(c, "/name").to_owned(), gs(c, "/image").to_owned())).collect())
        .unwrap_or_default();

    if let Some(meta) = meta_mut(pod) {
        if state == PodState::Terminating {
            meta.insert("deletionTimestamp".to_owned(), rfc3339(now).into());
            meta.insert("deletionGracePeriodSeconds".to_owned(), 30.into());
        } else {
            meta.remove("deletionTimestamp");
            meta.remove("deletionGracePeriodSeconds");
        }
    }
    let scheduled = state != PodState::Pending;
    if let Some(spec) = pod.get_mut("spec").and_then(Value::as_object_mut) {
        if scheduled {
            spec.insert("nodeName".to_owned(), node.0.as_str().into());
        } else {
            spec.remove("nodeName");
        }
    }
    let condition = |ty: &str, ok: bool, reason: &str| {
        let mut c = json!({"type": ty, "status": if ok { "True" } else { "False" }, "lastTransitionTime": started});
        if !ok {
            c["reason"] = reason.into();
        }
        c
    };
    let status = if !scheduled {
        let mut unschedulable = condition("PodScheduled", false, "Unschedulable");
        unschedulable["message"] = "0/3 nodes are available: 3 Insufficient cpu. preemption: 0/3 nodes are available: 3 No preemption victims found for incoming pod.".into();
        json!({"phase": "Pending", "conditions": [unschedulable], "qosClass": "Burstable"})
    } else {
        let died = json!({"terminated": {
            "exitCode": 1, "reason": "Error", "startedAt": rfc3339(last_exit - 40), "finishedAt": rfc3339(last_exit),
        }});
        let mut all_ready = true;
        let statuses: Vec<Value> = containers
            .iter()
            .enumerate()
            .map(|(i, (cname, image))| {
                // Sidecars stay healthy while the main container misbehaves.
                let effective = match state {
                    PodState::Completed => state,
                    _ if i > 0 => PodState::Running,
                    _ => state,
                };
                let (ready, container_state, last_state) = match effective {
                    PodState::Running | PodState::Terminating => {
                        (true, json!({"running": {"startedAt": started}}), if i == 0 && restarts > 0 { died.clone() } else { json!({}) })
                    }
                    PodState::CrashLoop => {
                        let message = format!("back-off 5m0s restarting failed container={cname} pod={name}");
                        (false, json!({"waiting": {"reason": "CrashLoopBackOff", "message": message}}), died.clone())
                    }
                    PodState::Completed => {
                        let done = json!({"exitCode": 0, "reason": "Completed", "startedAt": started, "finishedAt": rfc3339(created + 45)});
                        (false, json!({"terminated": done}), json!({}))
                    }
                    PodState::Error => {
                        let failed = json!({"exitCode": 1, "reason": "Error", "startedAt": started, "finishedAt": rfc3339(created + 45)});
                        (false, json!({"terminated": failed}), json!({}))
                    }
                    PodState::ImagePull | PodState::Pending => {
                        let message = format!("Back-off pulling image \"{image}\"");
                        (false, json!({"waiting": {"reason": "ImagePullBackOff", "message": message}}), json!({}))
                    }
                };
                all_ready &= ready;
                let id = fnv(uid_hash, &[cname]);
                json!({
                    "name": cname, "image": image, "imageID": format!("{image}@sha256:{:016x}{:016x}{:016x}{:016x}", id, mix(id), mix(id ^ 1), mix(id ^ 2)),
                    "containerID": format!("containerd://{:016x}{:016x}{:016x}{:016x}", mix(id ^ 3), mix(id ^ 4), mix(id ^ 5), mix(id ^ 6)),
                    "ready": ready, "started": ready, "restartCount": if i == 0 { restarts } else { 0 },
                    "state": container_state, "lastState": last_state,
                })
            })
            .collect();
        let phase = match state {
            PodState::Completed => "Succeeded",
            PodState::Error => "Failed",
            PodState::ImagePull => "Pending",
            _ => "Running",
        };
        let not_ready = if state == PodState::Completed { "PodCompleted" } else { "ContainersNotReady" };
        json!({
            "phase": phase,
            "conditions": [
                condition("Initialized", true, ""),
                condition("Ready", all_ready, not_ready),
                condition("ContainersReady", all_ready, not_ready),
                condition("PodScheduled", true, ""),
            ],
            "hostIP": node.1, "hostIPs": [{"ip": node.1}], "podIP": pod_ip, "podIPs": [{"ip": pod_ip}],
            "startTime": started, "containerStatuses": statuses, "qosClass": "Burstable",
        })
    };
    if let Some(root) = pod.as_object_mut() {
        root.insert("status".to_owned(), status);
    }
}

/// Inverse of [`apply_pod_state`], used by churn to pick the next transition.
fn pod_state_of(pod: &Value) -> PodState {
    if pod.pointer("/metadata/deletionTimestamp").is_some() {
        return PodState::Terminating;
    }
    match (gs(pod, "/status/phase"), gs(pod, "/status/containerStatuses/0/state/waiting/reason")) {
        (_, "CrashLoopBackOff") => PodState::CrashLoop,
        (_, "ImagePullBackOff") => PodState::ImagePull,
        ("Pending", _) => PodState::Pending,
        ("Succeeded", _) => PodState::Completed,
        ("Failed", _) => PodState::Error,
        _ => PodState::Running,
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering: typed JSON, PartialObjectMetadata and Table
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Include {
    None,
    Metadata,
    Object,
}

/// Negotiated response representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Json,
    Meta,
    Table(Include),
}

fn push(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(s.as_bytes());
}

/// Appends `v` as JSON. Serialising strings and `Value`s into a `Vec` cannot fail; `null` is
/// written if it somehow does so the output stays well-formed.
fn put<T: serde::Serialize + ?Sized>(out: &mut Vec<u8>, v: &T) {
    let start = out.len();
    if serde_json::to_writer(&mut *out, v).is_err() {
        out.truncate(start);
        push(out, "null");
    }
}

/// Writes one JSON array of Table cells.
struct Cells<'a> {
    out: &'a mut Vec<u8>,
    n: usize,
}

impl Cells<'_> {
    fn sep(&mut self) {
        self.out.push(if self.n == 0 { b'[' } else { b',' });
        self.n += 1;
    }

    fn s(&mut self, v: &str) {
        self.sep();
        put(self.out, v);
    }

    fn i(&mut self, v: i64) {
        self.sep();
        push(self.out, &v.to_string());
    }

    fn b(&mut self, v: bool) {
        self.sep();
        push(self.out, if v { "true" } else { "false" });
    }

    /// The raw JSON value, or `null` when absent (what the apiserver does for CRD columns).
    fn raw(&mut self, v: Option<&Value>) {
        self.sep();
        match v {
            Some(v) => put(self.out, v),
            None => push(self.out, "null"),
        }
    }

    fn or_none(&mut self, v: &str) {
        self.s(if v.is_empty() { "<none>" } else { v });
    }

    fn finish(mut self) {
        if self.n == 0 {
            self.sep();
        }
        self.out.push(b']');
    }
}

/// Humanised time since the timestamp at `pointer`, like kubectl's `translateTimestampSince`.
fn since(v: &Value, pointer: &str, now: i64) -> String {
    match parse_rfc3339(gs(v, pointer)) {
        Some(t) => human_duration(now - t),
        None => "<unknown>".to_owned(),
    }
}

/// `k=v,k2=v2` for a label map, `<none>` when empty.
fn label_string(v: Option<&Value>) -> String {
    let pairs: Vec<String> = v
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or(""))).collect())
        .unwrap_or_default();
    if pairs.is_empty() { "<none>".to_owned() } else { pairs.join(",") }
}

fn array<'a>(v: &'a Value, pointer: &str) -> &'a [Value] {
    v.pointer(pointer).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// Writes the wide Containers and Images cells for the pod template at `pointer`.
fn template_cells(c: &mut Cells<'_>, v: &Value, pointer: &str) {
    let containers = array(v, pointer);
    c.s(&containers.iter().map(|x| gs(x, "/name")).collect::<Vec<_>>().join(","));
    c.s(&containers.iter().map(|x| gs(x, "/image")).collect::<Vec<_>>().join(","));
}

const TEMPLATE: &str = "/spec/template/spec/containers";

/// Writes the Table cells for `v`, in the order of `d.columns`.
fn write_cells(out: &mut Vec<u8>, d: &KindDef, v: &Value, now: i64) {
    let mut c = Cells { out, n: 0 };
    let name = gs(v, "/metadata/name");
    let age = since(v, "/metadata/creationTimestamp", now);
    match d.k {
        K::Namespace => {
            c.s(name);
            c.s(gs(v, "/status/phase"));
            c.s(&age);
        }
        K::Node => {
            let conditions = array(v, "/status/conditions");
            let ready = conditions.iter().find(|x| gs(x, "/type") == "Ready").map(|x| gs(x, "/status"));
            let mut status = match ready {
                Some("True") => "Ready",
                Some(_) => "NotReady",
                None => "Unknown",
            }
            .to_owned();
            if v.pointer("/spec/unschedulable").and_then(Value::as_bool) == Some(true) {
                status.push_str(",SchedulingDisabled");
            }
            let mut roles: Vec<&str> = v
                .pointer("/metadata/labels")
                .and_then(Value::as_object)
                .map(|m| m.keys().filter_map(|k| k.strip_prefix("node-role.kubernetes.io/")).collect())
                .unwrap_or_default();
            roles.sort_unstable();
            let address = |ty: &str| {
                array(v, "/status/addresses")
                    .iter()
                    .find(|a| gs(a, "/type") == ty)
                    .map(|a| gs(a, "/address"))
                    .unwrap_or("")
            };
            c.s(name);
            c.s(&status);
            c.or_none(&roles.join(","));
            c.s(&age);
            c.s(gs(v, "/status/nodeInfo/kubeletVersion"));
            c.or_none(address("InternalIP"));
            c.or_none(address("ExternalIP"));
            c.s(gs(v, "/status/nodeInfo/osImage"));
            c.s(gs(v, "/status/nodeInfo/kernelVersion"));
            c.s(gs(v, "/status/nodeInfo/containerRuntimeVersion"));
        }
        K::Pod => {
            // Mirrors printPod: the first container's state wins (statuses are scanned last to first).
            let statuses = array(v, "/status/containerStatuses");
            let mut reason = match gs(v, "/status/reason") {
                "" => gs(v, "/status/phase"),
                r => r,
            }
            .to_owned();
            let (mut ready, mut restarts, mut last_restart, mut has_running) = (0, 0, None::<i64>, false);
            for s in statuses.iter().rev() {
                restarts += gi(s, "/restartCount");
                if let Some(t) = parse_rfc3339(gs(s, "/lastState/terminated/finishedAt")) {
                    last_restart = Some(last_restart.map_or(t, |l| l.max(t)));
                }
                let (waiting, terminated) = (gs(s, "/state/waiting/reason"), s.pointer("/state/terminated"));
                if !waiting.is_empty() {
                    reason = waiting.to_owned();
                } else if let Some(t) = terminated {
                    reason = match gs(t, "/reason") {
                        "" => format!("ExitCode:{}", gi(t, "/exitCode")),
                        r => r.to_owned(),
                    };
                } else if s.pointer("/ready").and_then(Value::as_bool) == Some(true)
                    && s.pointer("/state/running").is_some()
                {
                    has_running = true;
                    ready += 1;
                }
            }
            if reason == "Completed" && has_running {
                let pod_ready = array(v, "/status/conditions")
                    .iter()
                    .any(|x| gs(x, "/type") == "Ready" && gs(x, "/status") == "True");
                reason = if pod_ready { "Running" } else { "NotReady" }.to_owned();
            }
            if v.pointer("/metadata/deletionTimestamp").is_some() {
                reason = if gs(v, "/status/reason") == "NodeLost" { "Unknown" } else { "Terminating" }.to_owned();
            }
            c.s(name);
            c.s(&format!("{ready}/{}", array(v, "/spec/containers").len()));
            c.s(&reason);
            match last_restart {
                Some(t) if restarts > 0 => c.s(&format!("{restarts} ({} ago)", human_duration(now - t))),
                _ => c.s(&restarts.to_string()),
            }
            c.s(&age);
            c.or_none(gs(v, "/status/podIP"));
            c.or_none(gs(v, "/spec/nodeName"));
            c.or_none(gs(v, "/status/nominatedNodeName"));
            c.s("<none>");
        }
        K::Service => {
            let ty = gs(v, "/spec/type");
            let external = match ty {
                "LoadBalancer" => {
                    let ingress: Vec<&str> = array(v, "/status/loadBalancer/ingress")
                        .iter()
                        .map(|x| match gs(x, "/ip") {
                            "" => gs(x, "/hostname"),
                            ip => ip,
                        })
                        .collect();
                    if ingress.is_empty() { "<pending>".to_owned() } else { ingress.join(",") }
                }
                "ExternalName" => gs(v, "/spec/externalName").to_owned(),
                _ => "<none>".to_owned(),
            };
            let ports: Vec<String> = array(v, "/spec/ports")
                .iter()
                .map(|p| match p.pointer("/nodePort").and_then(Value::as_i64) {
                    Some(node_port) => format!("{}:{node_port}/{}", gi(p, "/port"), gs(p, "/protocol")),
                    None => format!("{}/{}", gi(p, "/port"), gs(p, "/protocol")),
                })
                .collect();
            c.s(name);
            c.s(ty);
            c.or_none(gs(v, "/spec/clusterIP"));
            c.s(&external);
            c.or_none(&ports.join(","));
            c.s(&age);
            c.s(&label_string(v.pointer("/spec/selector")));
        }
        K::ConfigMap | K::Secret => {
            let len = |p: &str| v.pointer(p).and_then(Value::as_object).map_or(0, Map::len) as i64;
            c.s(name);
            if d.k == K::Secret {
                c.s(gs(v, "/type"));
            }
            c.i(len("/data") + len("/binaryData"));
            c.s(&age);
        }
        K::Pvc => {
            c.s(name);
            c.s(gs(v, "/status/phase"));
            c.s(gs(v, "/spec/volumeName"));
            c.s(gs(v, "/status/capacity/storage"));
            let modes: Vec<&str> = array(v, "/status/accessModes")
                .iter()
                .map(|m| match m.as_str() {
                    Some("ReadWriteOnce") => "RWO",
                    Some("ReadOnlyMany") => "ROX",
                    Some("ReadWriteMany") => "RWX",
                    Some("ReadWriteOncePod") => "RWOP",
                    _ => "",
                })
                .collect();
            c.s(&modes.join(","));
            c.s(gs(v, "/spec/storageClassName"));
            c.s("<unset>");
            c.s(&age);
            c.s(gs(v, "/spec/volumeMode"));
        }
        K::Event => {
            let last_seen = ["/lastTimestamp", "/eventTime", "/firstTimestamp"]
                .iter()
                .find_map(|p| parse_rfc3339(gs(v, p)))
                .map_or_else(|| "<unknown>".to_owned(), |t| human_duration(now - t));
            let source = match (gs(v, "/source/component"), gs(v, "/source/host")) {
                (component, "") => component.to_owned(),
                (component, host) => format!("{component}, {host}"),
            };
            c.s(&last_seen);
            c.s(gs(v, "/type"));
            c.s(gs(v, "/reason"));
            c.s(&format!("{}/{}", gs(v, "/involvedObject/kind").to_lowercase(), gs(v, "/involvedObject/name")));
            c.s(gs(v, "/involvedObject/fieldPath"));
            c.s(&source);
            c.s(gs(v, "/message").trim());
            c.s(&since(v, "/firstTimestamp", now));
            c.i(gi(v, "/count"));
            c.s(name);
        }
        K::Deployment => {
            c.s(name);
            c.s(&format!("{}/{}", gi(v, "/status/readyReplicas"), gi(v, "/spec/replicas")));
            c.i(gi(v, "/status/updatedReplicas"));
            c.i(gi(v, "/status/availableReplicas"));
            c.s(&age);
            template_cells(&mut c, v, TEMPLATE);
            c.s(&label_string(v.pointer("/spec/selector/matchLabels")));
        }
        K::ReplicaSet => {
            c.s(name);
            c.i(gi(v, "/spec/replicas"));
            c.i(gi(v, "/status/replicas"));
            c.i(gi(v, "/status/readyReplicas"));
            c.s(&age);
            template_cells(&mut c, v, TEMPLATE);
            c.s(&label_string(v.pointer("/spec/selector/matchLabels")));
        }
        K::DaemonSet => {
            c.s(name);
            c.i(gi(v, "/status/desiredNumberScheduled"));
            c.i(gi(v, "/status/currentNumberScheduled"));
            c.i(gi(v, "/status/numberReady"));
            c.i(gi(v, "/status/updatedNumberScheduled"));
            c.i(gi(v, "/status/numberAvailable"));
            c.s(&label_string(v.pointer("/spec/template/spec/nodeSelector")));
            c.s(&age);
            template_cells(&mut c, v, TEMPLATE);
            c.s(&label_string(v.pointer("/spec/selector/matchLabels")));
        }
        K::StatefulSet => {
            c.s(name);
            c.s(&format!("{}/{}", gi(v, "/status/readyReplicas"), gi(v, "/spec/replicas")));
            c.s(&age);
            template_cells(&mut c, v, TEMPLATE);
        }
        K::Job => {
            let conditions = array(v, "/status/conditions");
            let is = |ty: &str| conditions.iter().any(|x| gs(x, "/type") == ty && gs(x, "/status") == "True");
            let status = if is("Complete") {
                "Complete"
            } else if is("Failed") {
                "Failed"
            } else if is("Suspended") {
                "Suspended"
            } else {
                "Running"
            };
            let completions = match v.pointer("/spec/completions").and_then(Value::as_i64) {
                Some(n) => format!("{}/{n}", gi(v, "/status/succeeded")),
                None => format!("{}/1", gi(v, "/status/succeeded")),
            };
            let duration =
                match (parse_rfc3339(gs(v, "/status/startTime")), parse_rfc3339(gs(v, "/status/completionTime"))) {
                    (Some(start), Some(end)) => human_duration(end - start),
                    (Some(start), None) => human_duration(now - start),
                    _ => String::new(),
                };
            c.s(name);
            c.s(status);
            c.s(&completions);
            c.s(&duration);
            c.s(&age);
            template_cells(&mut c, v, TEMPLATE);
            c.s(&label_string(v.pointer("/spec/selector/matchLabels")));
        }
        K::CronJob => {
            c.s(name);
            c.s(gs(v, "/spec/schedule"));
            c.or_none(gs(v, "/spec/timeZone"));
            c.b(v.pointer("/spec/suspend").and_then(Value::as_bool).unwrap_or(false));
            c.i(array(v, "/status/active").len() as i64);
            match parse_rfc3339(gs(v, "/status/lastScheduleTime")) {
                Some(t) => c.s(&human_duration(now - t)),
                None => c.s("<none>"),
            }
            c.s(&age);
            template_cells(&mut c, v, "/spec/jobTemplate/spec/template/spec/containers");
            c.s(&label_string(v.pointer("/spec/jobTemplate/spec/selector/matchLabels")));
        }
        K::Crd | K::Rollout | K::ClusterBackup => {
            c.s(name);
            for column in &d.columns[1..] {
                c.raw(v.pointer(column.path));
            }
        }
    }
    c.finish();
}

fn write_columns(out: &mut Vec<u8>, d: &KindDef) {
    out.push(b'[');
    for (i, c) in d.columns.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        put(
            out,
            &json!({"name": c.name, "type": c.ty, "format": c.format, "description": c.desc, "priority": c.priority}),
        );
    }
    out.push(b']');
}

fn write_partial(out: &mut Vec<u8>, v: &Value) {
    push(out, r#"{"kind":"PartialObjectMetadata","apiVersion":"meta.k8s.io/v1","metadata":"#);
    put(out, v.get("metadata").unwrap_or(&Value::Null));
    out.push(b'}');
}

fn write_row(out: &mut Vec<u8>, d: &KindDef, v: &Value, include: Include, now: i64) {
    push(out, r#"{"cells":"#);
    write_cells(out, d, v, now);
    match include {
        Include::None => {}
        Include::Metadata => {
            push(out, r#","object":"#);
            write_partial(out, v);
        }
        Include::Object => {
            push(out, r#","object":"#);
            put(out, v);
        }
    }
    out.push(b'}');
}

/// A Table holding exactly one row: the shape of single GETs and of every watch event.
fn write_single_table(out: &mut Vec<u8>, d: &KindDef, v: &Value, include: Include, now: i64, columns: bool) {
    push(out, r#"{"kind":"Table","apiVersion":"meta.k8s.io/v1","metadata":{"resourceVersion":"#);
    put(out, gs(v, "/metadata/resourceVersion"));
    out.push(b'}');
    if columns {
        push(out, r#","columnDefinitions":"#);
        write_columns(out, d);
    }
    push(out, r#","rows":["#);
    write_row(out, d, v, include, now);
    push(out, "]}");
}

/// One object in the negotiated representation (single GET / DELETE response).
fn write_single(out: &mut Vec<u8>, d: &KindDef, v: &Value, format: Format, now: i64) {
    match format {
        Format::Json => put(out, v),
        Format::Meta => write_partial(out, v),
        Format::Table(include) => write_single_table(out, d, v, include, now, true),
    }
}

/// A list item. Like the real server, built-in kinds omit `kind`/`apiVersion` on typed items.
fn write_item(out: &mut Vec<u8>, d: &KindDef, v: &Value, format: Format, now: i64) {
    match (format, v.as_object()) {
        (Format::Json, Some(map)) if !d.custom() => {
            out.push(b'{');
            let mut first = true;
            for (key, value) in map.iter().filter(|(key, _)| *key != "kind" && *key != "apiVersion") {
                if !std::mem::take(&mut first) {
                    out.push(b',');
                }
                put(out, key);
                out.push(b':');
                put(out, value);
            }
            out.push(b'}');
        }
        (Format::Json, _) => put(out, v),
        (Format::Meta, _) => write_partial(out, v),
        (Format::Table(include), _) => write_row(out, d, v, include, now),
    }
}

fn render_list(
    world: &World,
    d: &KindDef,
    format: Format,
    items: &[Arc<Obj>],
    rv: u64,
    token: Option<&str>,
    remaining: Option<usize>,
) -> Vec<u8> {
    let now = now_secs();
    let mut out = Vec::with_capacity(256 + items.len() * if format == Format::Json { 2048 } else { 512 });
    match format {
        Format::Json => {
            push(&mut out, &format!(r#"{{"kind":"{}List","apiVersion":"{}","metadata":"#, d.kind, d.api_version()))
        }
        Format::Meta => {
            push(&mut out, r#"{"kind":"PartialObjectMetadataList","apiVersion":"meta.k8s.io/v1","metadata":"#)
        }
        Format::Table(_) => push(&mut out, r#"{"kind":"Table","apiVersion":"meta.k8s.io/v1","metadata":"#),
    }
    let mut meta = json!({"resourceVersion": rv.to_string()});
    if let Some(token) = token {
        meta["continue"] = token.into();
    }
    if let Some(remaining) = remaining {
        meta["remainingItemCount"] = remaining.into();
    }
    put(&mut out, &meta);
    if matches!(format, Format::Table(_)) {
        push(&mut out, r#","columnDefinitions":"#);
        write_columns(&mut out, d);
        push(&mut out, r#","rows":["#);
    } else {
        push(&mut out, r#","items":["#);
    }
    for (i, obj) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        write_item(&mut out, d, obj.json(world), format, now);
    }
    push(&mut out, "]}");
    out
}

/// One watch event line. `columns` is cleared after the first Table event, as the real server
/// only sends `columnDefinitions` once per stream.
fn write_event(out: &mut Vec<u8>, ty: &str, d: &KindDef, v: &Value, format: Format, columns: &mut bool) {
    push(out, &format!(r#"{{"type":"{ty}","object":"#));
    match format {
        Format::Json => put(out, v),
        Format::Meta => write_partial(out, v),
        Format::Table(include) => write_single_table(out, d, v, include, now_secs(), std::mem::take(columns)),
    }
    push(out, "}\n");
}

fn write_bookmark(out: &mut Vec<u8>, d: &KindDef, format: Format, rv: u64) {
    let (kind, api_version) = match format {
        Format::Json => (d.kind, d.api_version()),
        Format::Meta => ("PartialObjectMetadata", "meta.k8s.io/v1".to_owned()),
        Format::Table(_) => ("Table", "meta.k8s.io/v1".to_owned()),
    };
    push(
        out,
        &format!(
            r#"{{"type":"BOOKMARK","object":{{"kind":"{kind}","apiVersion":"{api_version}","metadata":{{"resourceVersion":"{rv}"}}}}}}"#
        ),
    );
    out.push(b'\n');
}

// ---------------------------------------------------------------------------------------------
// Selectors
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Exists,
    Absent,
}

/// One requirement. `key` is a label key, or a JSON pointer for field selectors.
#[derive(Debug)]
struct Requirement {
    key: String,
    op: Op,
    value: String,
}

#[derive(Debug, Default)]
struct Selector {
    labels: Vec<Requirement>,
    fields: Vec<Requirement>,
}

/// Splits `key=value`, `key==value` or `key!=value`.
fn split_requirement(part: &str) -> Option<(&str, Op, &str)> {
    if let Some((k, v)) = part.split_once("!=") {
        Some((k.trim(), Op::Ne, v.trim()))
    } else if let Some((k, v)) = part.split_once("==") {
        Some((k.trim(), Op::Eq, v.trim()))
    } else {
        part.split_once('=').map(|(k, v)| (k.trim(), Op::Eq, v.trim()))
    }
}

/// Field selectors the real server supports for each kind.
fn field_supported(k: K, field: &str) -> bool {
    match field {
        "metadata.name" => true,
        "metadata.namespace" => def(k).namespaced,
        "spec.nodeName"
        | "status.phase"
        | "status.podIP"
        | "spec.restartPolicy"
        | "spec.schedulerName"
        | "spec.serviceAccountName" => k == K::Pod,
        "involvedObject.kind"
        | "involvedObject.namespace"
        | "involvedObject.name"
        | "involvedObject.uid"
        | "involvedObject.apiVersion"
        | "involvedObject.fieldPath"
        | "reason"
        | "reportingComponent" => k == K::Event,
        "type" => matches!(k, K::Event | K::Secret),
        _ => false,
    }
}

impl Selector {
    /// Parses equality-based selectors; the error is the message for a 400 Status.
    fn parse(k: K, labels: Option<&str>, fields: Option<&str>) -> Result<Self, String> {
        let mut selector = Self::default();
        for part in labels.unwrap_or("").split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, op, value) = match split_requirement(part) {
                Some(req) => req,
                None if part.contains([' ', '(']) => {
                    return Err(format!(
                        "unable to parse requirement: set-based selector {part:?} is not supported by the mock server"
                    ));
                }
                None => match part.strip_prefix('!') {
                    Some(key) => (key, Op::Absent, ""),
                    None => (part, Op::Exists, ""),
                },
            };
            selector.labels.push(Requirement { key: key.to_owned(), op, value: value.to_owned() });
        }
        for part in fields.unwrap_or("").split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let Some((key, op, value)) = split_requirement(part) else {
                return Err(format!("invalid field selector: {part:?}"));
            };
            if !field_supported(k, key) {
                return Err(format!("field label not supported: {key}"));
            }
            selector.fields.push(Requirement {
                key: format!("/{}", key.replace('.', "/")),
                op,
                value: value.to_owned(),
            });
        }
        Ok(selector)
    }

    fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.fields.is_empty()
    }

    fn matches(&self, v: &Value) -> bool {
        let labels = v.pointer("/metadata/labels").and_then(Value::as_object);
        let label_ok = |r: &Requirement| {
            let actual = labels.and_then(|m| m.get(&r.key)).and_then(Value::as_str);
            match r.op {
                Op::Eq => actual == Some(r.value.as_str()),
                Op::Ne => actual != Some(r.value.as_str()),
                Op::Exists => actual.is_some(),
                Op::Absent => actual.is_none(),
            }
        };
        let field_ok = |r: &Requirement| {
            let equal = match v.pointer(&r.key) {
                Some(Value::String(s)) => *s == r.value,
                Some(Value::Null) | None => r.value.is_empty(),
                Some(other) => *other == r.value,
            };
            equal == (r.op == Op::Eq)
        };
        self.labels.iter().all(label_ok) && self.fields.iter().all(field_ok)
    }
}

// ---------------------------------------------------------------------------------------------
// State: objects, watch log, list snapshots, faults, counters
// ---------------------------------------------------------------------------------------------

/// One stored object version. Immutable; a modification replaces the `Arc`.
struct Obj {
    k: K,
    /// Empty for cluster-scoped objects.
    ns: Arc<str>,
    name: Arc<str>,
    rv: u64,
    created: i64,
    /// `(namespace index, index)` for generated objects whose body is built on demand.
    origin: Option<(u32, u32)>,
    body: OnceLock<Value>,
}

impl Obj {
    fn json(&self, world: &World) -> &Value {
        self.body.get_or_init(|| match self.origin {
            Some((ns, i)) => world.generate(self, ns as usize, i as usize),
            None => Value::Null,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone)]
struct LogEntry {
    rv: u64,
    change: Change,
    /// The object after the change (for deletions: its final state at the deletion's rv).
    obj: Arc<Obj>,
    /// The version it replaced; needed to tell whether a selector-filtered watch saw it before.
    prev: Option<Arc<Obj>>,
}

type Key = (Arc<str>, Arc<str>);

#[derive(Default)]
struct Store {
    /// Ordered by `(namespace, name)`, the order etcd returns.
    objects: BTreeMap<Key, Arc<Obj>>,
    /// Retained watch events, ascending by rv.
    log: VecDeque<LogEntry>,
    /// Every change with `rv > floor` is still in `log`; watches from below it get 410.
    floor: u64,
    list_faults: VecDeque<Fault>,
    watch_faults: VecDeque<Fault>,
    lists: u64,
    watches: u64,
}

impl Store {
    fn in_namespace<'a>(&'a self, ns: &'a str) -> impl Iterator<Item = &'a Arc<Obj>> {
        let from: Key = (Arc::from(ns), Arc::from(""));
        self.objects.range(from..).take_while(move |((n, _), _)| **n == *ns).map(|(_, o)| o)
    }

    fn record(&mut self, entry: LogEntry, history: usize) {
        self.log.push_back(entry);
        while self.log.len() > history {
            if let Some(dropped) = self.log.pop_front() {
                self.floor = dropped.rv;
            }
        }
    }
}

/// The frozen result of the first page of a paginated LIST; later pages read from it, which
/// gives the same consistent-snapshot behaviour as etcd's MVCC reads.
struct Snapshot {
    k: usize,
    rv: u64,
    items: Vec<Arc<Obj>>,
    /// Built with selectors: the real server then omits `remainingItemCount`.
    selective: bool,
}

const MAX_SNAPSHOTS: usize = 64;

struct State {
    rv: u64,
    stores: Vec<Store>,
    snapshots: VecDeque<(u64, Arc<Snapshot>)>,
    next_snapshot: u64,
    requests: HashMap<String, u64>,
    total_requests: u64,
    delay: Duration,
    fail_all: Option<Fault>,
}

impl State {
    fn seed(world: &World) -> Self {
        let mut state = Self {
            rv: 0,
            stores: KINDS.iter().map(|_| Store::default()).collect(),
            snapshots: VecDeque::new(),
            next_snapshot: 0,
            requests: HashMap::new(),
            total_requests: 0,
            delay: Duration::ZERO,
            fail_all: None,
        };
        for d in &KINDS {
            let namespaces = if d.namespaced { world.cfg.namespaces } else { 1 };
            for ns in 0..namespaces {
                let ns_name: Arc<str> = if d.namespaced { world.ns_name(ns).into() } else { "".into() };
                for i in 0..world.count(d.k) {
                    state.insert_generated(world, d.k, ns, &ns_name, i, world.created(d.k, ns, i), false);
                }
            }
        }
        for store in &mut state.stores {
            store.floor = state.rv;
        }
        state
    }

    /// Adds generated object `i` of namespace index `ns` without building its body.
    #[allow(clippy::too_many_arguments)]
    fn insert_generated(
        &mut self,
        world: &World,
        k: K,
        ns: usize,
        ns_name: &Arc<str>,
        i: usize,
        created: i64,
        log: bool,
    ) {
        self.rv += 1;
        let name: Arc<str> = world.name(k, ns, i).into();
        let obj = Arc::new(Obj {
            k,
            ns: ns_name.clone(),
            name: name.clone(),
            rv: self.rv,
            created,
            origin: Some((ns as u32, i as u32)),
            body: OnceLock::new(),
        });
        let store = &mut self.stores[k as usize];
        let prev = store.objects.insert((ns_name.clone(), name), obj.clone());
        if log {
            let change = if prev.is_some() { Change::Modified } else { Change::Added };
            store.record(LogEntry { rv: self.rv, change, obj, prev }, world.cfg.watch_history);
        }
    }

    fn get(&self, k: K, ns: &str, name: &str) -> Option<&Arc<Obj>> {
        self.stores[k as usize].objects.get(&(Arc::from(ns), Arc::from(name)))
    }

    /// Stores `json` (which must carry `metadata.name`) as the new version of its object and
    /// logs ADDED or MODIFIED. Returns the new resourceVersion.
    fn put(&mut self, world: &World, k: K, mut json: Value) -> u64 {
        self.rv += 1;
        let rv = self.rv;
        if let Some(meta) = meta_mut(&mut json) {
            meta.insert("resourceVersion".to_owned(), rv.to_string().into());
        }
        let ns: Arc<str> = if def(k).namespaced { gs(&json, "/metadata/namespace").into() } else { "".into() };
        let name: Arc<str> = gs(&json, "/metadata/name").into();
        let created = parse_rfc3339(gs(&json, "/metadata/creationTimestamp")).unwrap_or(0);
        let obj = Arc::new(Obj {
            k,
            ns: ns.clone(),
            name: name.clone(),
            rv,
            created,
            origin: None,
            body: OnceLock::from(json),
        });
        let store = &mut self.stores[k as usize];
        let prev = store.objects.insert((ns, name), obj.clone());
        let change = if prev.is_some() { Change::Modified } else { Change::Added };
        store.record(LogEntry { rv, change, obj, prev }, world.cfg.watch_history);
        rv
    }

    /// Removes an object and logs DELETED. Returns the object's final state.
    fn remove(&mut self, world: &World, k: K, ns: &str, name: &str) -> Option<Arc<Obj>> {
        let prev = self.stores[k as usize].objects.remove(&(Arc::from(ns), Arc::from(name)))?;
        self.rv += 1;
        let rv = self.rv;
        let mut json = prev.json(world).clone();
        if let Some(meta) = meta_mut(&mut json) {
            meta.insert("resourceVersion".to_owned(), rv.to_string().into());
        }
        let obj = Arc::new(Obj {
            k,
            ns: prev.ns.clone(),
            name: prev.name.clone(),
            rv,
            created: prev.created,
            origin: None,
            body: OnceLock::from(json),
        });
        let entry = LogEntry { rv, change: Change::Deleted, obj: obj.clone(), prev: Some(prev) };
        self.stores[k as usize].record(entry, world.cfg.watch_history);
        Some(obj)
    }

    /// A pseudo-random object of kind `k` in namespace `ns` (`""` for cluster-scoped kinds).
    fn pick(&self, k: K, ns: &str, rng: &mut Rng) -> Option<Arc<Obj>> {
        let mut objects = self.stores[k as usize].in_namespace(ns);
        let first = objects.next()?;
        Some(objects.take(rng.below(256)).last().unwrap_or(first).clone())
    }

    /// Applies `f` to a pseudo-random object of kind `k` in `ns` and stores the result.
    fn modify_random(&mut self, world: &World, k: K, ns: &str, rng: &mut Rng, f: impl FnOnce(&mut Value, &mut Rng)) {
        if let Some(obj) = self.pick(k, ns, rng) {
            let mut json = obj.json(world).clone();
            f(&mut json, rng);
            self.put(world, k, json);
        }
    }

    fn retain_snapshot(&mut self, snapshot: Arc<Snapshot>) -> u64 {
        self.next_snapshot += 1;
        // Scrambled so tokens are opaque and not guessable from one another.
        let id = mix(self.next_snapshot ^ snapshot.rv.rotate_left(32));
        self.snapshots.push_back((id, snapshot));
        while self.snapshots.len() > MAX_SNAPSHOTS {
            self.snapshots.pop_front();
        }
        id
    }

    fn snapshot(&self, id: u64) -> Option<Arc<Snapshot>> {
        self.snapshots.iter().find(|(i, _)| *i == id).map(|(_, s)| s.clone())
    }
}

struct Shared {
    world: World,
    state: Mutex<State>,
    /// Latest resourceVersion; wakes watch streams.
    changed: watch::Sender<u64>,
    /// Bumped to make every open watch abort its connection.
    drop_watches: watch::Sender<u64>,
    active_watches: AtomicUsize,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock cannot leave the maps half-updated in a way that
        // matters for a mock, so poisoning is ignored.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs a mutation and wakes watchers.
    fn mutate<T>(&self, f: impl FnOnce(&mut State, &World) -> T) -> T {
        let (out, rv) = {
            let mut state = self.state();
            let out = f(&mut state, &self.world);
            (out, state.rv)
        };
        self.changed.send_replace(rv);
        out
    }

    /// Current objects of a kind (optionally one namespace) and the resourceVersion they are
    /// consistent with.
    fn collect(&self, k: usize, ns: Option<&str>) -> (Vec<Arc<Obj>>, u64) {
        let state = self.state();
        let store = &state.stores[k];
        let items = match ns {
            Some(ns) => store.in_namespace(ns).cloned().collect(),
            None => store.objects.values().cloned().collect(),
        };
        (items, state.rv)
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------------------------

/// Response body: a complete buffer, or a channel fed by a watch task.
enum Body {
    Full(Option<Bytes>),
    Stream(mpsc::Receiver<io::Result<Bytes>>),
}

impl hyper::body::Body for Body {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.get_mut() {
            Body::Full(bytes) => Poll::Ready(bytes.take().map(|b| Ok(Frame::data(b)))),
            Body::Stream(rx) => rx.poll_recv(cx).map(|item| item.map(|chunk| chunk.map(Frame::data))),
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(self, Body::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Body::Full(bytes) => SizeHint::with_exact(bytes.as_ref().map_or(0, |b| b.len() as u64)),
            Body::Stream(_) => SizeHint::default(),
        }
    }
}

const JSON: &str = "application/json";
const TABLE_JSON: &str = "application/json;as=Table;v=v1;g=meta.k8s.io";
const AGGREGATED_V2: &str = "application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList";
const AGGREGATED_V2BETA1: &str = "application/json;g=apidiscovery.k8s.io;v=v2beta1;as=APIGroupDiscoveryList";

fn respond(status: StatusCode, content_type: &'static str, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn ok(content_type: &'static str, body: Vec<u8>) -> Response<Body> {
    respond(StatusCode::OK, content_type, Body::Full(Some(body.into())))
}

fn ok_json(value: &Value) -> Response<Body> {
    ok(JSON, value.to_string().into_bytes())
}

fn content_type(format: Format) -> &'static str {
    if matches!(format, Format::Table(_)) { TABLE_JSON } else { JSON }
}

/// A `metav1.Status` failure object.
fn status_value(code: u16, reason: &str, message: &str, details: Value) -> Value {
    let mut status = json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure", "message": message, "reason": reason});
    if !details.is_null() {
        status["details"] = details;
    }
    status["code"] = code.into();
    status
}

fn status(code: u16, reason: &str, message: &str, details: Value) -> Response<Body> {
    let body = status_value(code, reason, message, details).to_string().into_bytes();
    respond(
        StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        JSON,
        Body::Full(Some(body.into())),
    )
}

fn not_found() -> Response<Body> {
    status(404, "NotFound", "the server could not find the requested resource", json!({}))
}

fn method_not_allowed() -> Response<Body> {
    status(405, "MethodNotAllowed", "the server does not allow this method on the requested resource", json!({}))
}

fn bad_request(message: &str) -> Response<Body> {
    status(400, "BadRequest", message, Value::Null)
}

const EXPIRED_CONTINUE: &str = "The provided continue parameter is too old to display a consistent list result. You can start a new list without the continue parameter.";

/// An injected failure for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// HTTP 401, reason `Unauthorized`.
    Unauthorized,
    /// HTTP 403, reason `Forbidden`.
    Forbidden,
    /// HTTP 410, reason `Expired`.
    Gone,
    /// HTTP 500, reason `InternalError`.
    ServerError,
}

impl Fault {
    /// The response for this fault on `verb` against `d` (`None` for non-resource requests).
    fn response(self, d: Option<&KindDef>, verb: &str, ns: Option<&str>) -> Response<Body> {
        let details = d.map_or(Value::Null, |d| json!({"group": d.group, "kind": d.plural}));
        match self {
            Fault::Unauthorized => status(401, "Unauthorized", "Unauthorized", Value::Null),
            Fault::Forbidden => {
                let message = match d {
                    Some(d) => {
                        let scope = ns.map_or_else(
                            || "at the cluster scope".to_owned(),
                            |ns| format!("in the namespace \"{ns}\""),
                        );
                        format!(
                            "{} is forbidden: User \"system:serviceaccount:demo:kuboid\" cannot {verb} resource \"{}\" in API group \"{}\" {scope}",
                            d.qualified(),
                            d.plural,
                            d.group
                        )
                    }
                    None => "forbidden: User \"system:serviceaccount:demo:kuboid\" cannot get path".to_owned(),
                };
                status(403, "Forbidden", &message, details)
            }
            Fault::Gone => status(410, "Expired", EXPIRED_CONTINUE, Value::Null),
            Fault::ServerError => status(
                500,
                "InternalError",
                "Internal error occurred: injected fault",
                json!({"causes": [{"message": "injected fault"}]}),
            ),
        }
    }
}

/// Query parameters the mock understands.
#[derive(Default)]
struct Params {
    limit: usize,
    cont: Option<String>,
    labels: Option<String>,
    fields: Option<String>,
    watch: bool,
    rv: Option<String>,
    bookmarks: bool,
    timeout: Option<u64>,
    include: Option<String>,
}

impl Params {
    fn parse(query: Option<&str>) -> Self {
        let mut p = Self::default();
        for (key, value) in form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
            let truthy = matches!(&*value, "true" | "1");
            match &*key {
                "limit" => p.limit = value.parse().unwrap_or(0),
                "continue" if !value.is_empty() => p.cont = Some(value.into_owned()),
                "labelSelector" => p.labels = Some(value.into_owned()),
                "fieldSelector" => p.fields = Some(value.into_owned()),
                "watch" => p.watch = truthy,
                "resourceVersion" if !value.is_empty() => p.rv = Some(value.into_owned()),
                "allowWatchBookmarks" => p.bookmarks = truthy,
                "timeoutSeconds" => p.timeout = value.parse().ok(),
                "includeObject" => p.include = Some(value.into_owned()),
                _ => {}
            }
        }
        p
    }
}

/// One clause of an Accept header: `(media type, as, g, v)`.
fn accept_clauses(accept: &str) -> impl Iterator<Item = (&str, &str, &str, &str)> {
    accept.split(',').map(|clause| {
        let mut parts = clause.split(';').map(str::trim);
        let media = parts.next().unwrap_or("");
        let (mut as_, mut g, mut v) = ("", "", "");
        for param in parts {
            match param.split_once('=') {
                Some(("as", value)) => as_ = value,
                Some(("g", value)) => g = value,
                Some(("v", value)) => v = value,
                _ => {}
            }
        }
        (media, as_, g, v)
    })
}

fn is_json(media: &str) -> bool {
    matches!(media, "application/json" | "application/*" | "*/*")
}

/// Picks the representation for a resource request; `Err` is the 406/400 response.
fn negotiate(accept: Option<&str>, table_support: bool, include: Option<&str>) -> Result<Format, Response<Body>> {
    let accept = accept.unwrap_or("").trim();
    if accept.is_empty() {
        return Ok(Format::Json);
    }
    let mut ignored_transform = false;
    for (media, as_, g, v) in accept_clauses(accept) {
        if !is_json(media) {
            continue;
        }
        let transform = match as_ {
            "" => return Ok(Format::Json),
            "Table" => Format::Table(Include::Metadata),
            "PartialObjectMetadata" | "PartialObjectMetadataList" => Format::Meta,
            _ => continue,
        };
        if g != "meta.k8s.io" || v != "v1" {
            continue;
        }
        if !table_support {
            ignored_transform = true;
            continue;
        }
        return match (transform, include.unwrap_or("")) {
            (Format::Table(_), "None") => Ok(Format::Table(Include::None)),
            (Format::Table(_), "Object") => Ok(Format::Table(Include::Object)),
            (Format::Table(_), "" | "Metadata") | (Format::Meta, _) => Ok(transform),
            (_, other) => Err(bad_request(&format!("unrecognized includeObject value {other:?}"))),
        };
    }
    if ignored_transform {
        return Ok(Format::Json);
    }
    Err(status(406, "NotAcceptable", "only the following media types are accepted: application/json", Value::Null))
}

/// Whether the client asked for aggregated discovery, and in which version.
fn negotiate_aggregated(accept: Option<&str>) -> Option<&'static str> {
    for (media, as_, g, v) in accept_clauses(accept.unwrap_or("")) {
        match (is_json(media), as_, g, v) {
            (true, "APIGroupDiscoveryList", "apidiscovery.k8s.io", "v2") => return Some("v2"),
            (true, "APIGroupDiscoveryList", "apidiscovery.k8s.io", "v2beta1") => return Some("v2beta1"),
            (true, "", ..) => return None,
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Discovery documents
// ---------------------------------------------------------------------------------------------

fn group_version_json(group: &str, version: &str) -> Value {
    json!({"groupVersion": format!("{group}/{version}"), "version": version})
}

/// Legacy `APIGroup` for one group (`None` for unknown or core).
fn api_group(group: &str) -> Option<Value> {
    let versions: Vec<Value> =
        group_versions().iter().filter(|(g, _)| *g == group).map(|(g, v)| group_version_json(g, v)).collect();
    let preferred = versions.first()?.clone();
    (!group.is_empty()).then(|| json!({"name": group, "versions": versions, "preferredVersion": preferred}))
}

/// Legacy `APIResourceList` for one group-version.
fn api_resource_list(group: &str, version: &str) -> Option<Value> {
    if !group_versions().contains(&(group, version)) {
        return None;
    }
    let mut resources = Vec::new();
    for d in KINDS.iter().filter(|d| d.group == group && d.version == version) {
        let mut resource = json!({"name": d.plural, "singularName": d.singular, "namespaced": d.namespaced, "kind": d.kind, "verbs": VERBS});
        if !d.short_names.is_empty() {
            resource["shortNames"] = json!(d.short_names);
        }
        if d.all {
            resource["categories"] = json!(["all"]);
        }
        resources.push(resource);
        for (sub, kind, verbs) in d.subresources() {
            resources.push(json!({"name": format!("{}/{sub}", d.plural), "singularName": "", "namespaced": d.namespaced, "kind": kind, "verbs": verbs}));
        }
    }
    for e in EXTRA.iter().filter(|e| e.0 == group && e.1 == version) {
        resources.push(json!({"name": e.2, "singularName": e.3, "namespaced": e.5, "kind": e.4, "verbs": ["create"]}));
    }
    let group_version = if group.is_empty() { version.to_owned() } else { format!("{group}/{version}") };
    Some(json!({"kind": "APIResourceList", "apiVersion": "v1", "groupVersion": group_version, "resources": resources}))
}

/// `APIGroupDiscoveryList` for `/api` (`core`) or `/apis`.
fn aggregated_discovery(core: bool, api_version: &str) -> Value {
    let scope = |namespaced: bool| if namespaced { "Namespaced" } else { "Cluster" };
    let mut groups: Vec<Value> = Vec::new();
    for (group, version) in group_versions().into_iter().filter(|(g, _)| g.is_empty() == core) {
        let response_kind = |kind: &str| json!({"group": group, "version": version, "kind": kind});
        let mut resources = Vec::new();
        for d in KINDS.iter().filter(|d| d.group == group && d.version == version) {
            let mut resource = json!({
                "resource": d.plural, "responseKind": response_kind(d.kind), "scope": scope(d.namespaced),
                "singularResource": d.singular, "verbs": VERBS,
            });
            if !d.short_names.is_empty() {
                resource["shortNames"] = json!(d.short_names);
            }
            if d.all {
                resource["categories"] = json!(["all"]);
            }
            let subresources: Vec<Value> = d
                .subresources()
                .iter()
                .map(|(sub, kind, verbs)| json!({"subresource": sub, "responseKind": response_kind(kind), "verbs": verbs}))
                .collect();
            if !subresources.is_empty() {
                resource["subresources"] = subresources.into();
            }
            resources.push(resource);
        }
        for e in EXTRA.iter().filter(|e| e.0 == group && e.1 == version) {
            resources.push(json!({
                "resource": e.2, "responseKind": response_kind(e.4), "scope": scope(e.5),
                "singularResource": e.3, "verbs": ["create"],
            }));
        }
        let entry = json!({"version": version, "resources": resources, "freshness": "Current"});
        match groups.iter_mut().find(|g| g["metadata"]["name"] == group) {
            Some(existing) => {
                if let Some(versions) = existing["versions"].as_array_mut() {
                    versions.push(entry);
                }
            }
            None => groups.push(json!({"metadata": {"name": group}, "versions": [entry]})),
        }
    }
    if core {
        // The core group is unnamed in the real document.
        for group in &mut groups {
            group["metadata"] = json!({});
        }
    }
    json!({"kind": "APIGroupDiscoveryList", "apiVersion": format!("apidiscovery.k8s.io/{api_version}"), "metadata": {}, "items": groups})
}

/// `/api` and `/apis`.
fn discovery_root(shared: &Shared, core: bool, accept: Option<&str>, addr: SocketAddr) -> Response<Body> {
    if shared.world.cfg.aggregated_discovery
        && let Some(version) = negotiate_aggregated(accept)
    {
        let body = aggregated_discovery(core, version).to_string().into_bytes();
        return ok(if version == "v2" { AGGREGATED_V2 } else { AGGREGATED_V2BETA1 }, body);
    }
    if core {
        return ok_json(&json!({
            "kind": "APIVersions", "versions": ["v1"],
            "serverAddressByClientCIDRs": [{"clientCIDR": "0.0.0.0/0", "serverAddress": addr.to_string()}],
        }));
    }
    let mut groups: Vec<Value> = Vec::new();
    for (group, _) in group_versions() {
        if !groups.iter().any(|g| g["name"] == group)
            && let Some(g) = api_group(group)
        {
            groups.push(g);
        }
    }
    ok_json(&json!({"kind": "APIGroupList", "apiVersion": "v1", "groups": groups}))
}

// ---------------------------------------------------------------------------------------------
// Request handling
// ---------------------------------------------------------------------------------------------

async fn serve(listener: tokio::net::TcpListener, shared: Arc<Shared>, addr: SocketAddr) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    // Watch events are small and latency-sensitive.
                    let _ = stream.set_nodelay(true);
                    let shared = shared.clone();
                    connections.spawn(async move {
                        let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                            let shared = shared.clone();
                            async move { Ok::<_, Infallible>(handle(shared, req, addr).await) }
                        });
                        let io = hyper_util::rt::TokioIo::new(stream);
                        // Errors here are clients going away mid-request; nothing to do.
                        let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, service).await;
                    });
                }
                // E.g. EMFILE: back off instead of spinning.
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

async fn handle(shared: Arc<Shared>, req: Request<Incoming>, addr: SocketAddr) -> Response<Body> {
    let (delay, fault) = {
        let mut state = shared.state();
        *state.requests.entry(req.uri().path().to_owned()).or_default() += 1;
        state.total_requests += 1;
        (state.delay, state.fail_all)
    };
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    if let Some(fault) = fault {
        return fault.response(None, "get", None);
    }
    route(&shared, &req, addr)
}

/// Percent-decodes one path segment; malformed escapes are kept as they are.
fn decode_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let hex = |byte: u8| char::from(byte).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at..] {
            [b'%', high, low, ..] if hex(high).is_some() && hex(low).is_some() => {
                let value = hex(high).unwrap_or(0) * 16 + hex(low).unwrap_or(0);
                out.push(u8::try_from(value).unwrap_or(b'?'));
                at += 3;
            }
            _ => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn route(shared: &Arc<Shared>, req: &Request<Incoming>, addr: SocketAddr) -> Response<Body> {
    // Like a real API server: split first, then percent-decode each segment (names of some
    // kinds may hold characters that have to be escaped in a URL).
    let decoded: Vec<String> = req.uri().path().split('/').filter(|s| !s.is_empty()).map(decode_segment).collect();
    let segments: Vec<&str> = decoded.iter().map(String::as_str).collect();
    let accept = req.headers().get(ACCEPT).and_then(|v| v.to_str().ok());
    let get = req.method() == Method::GET;
    match *segments.as_slice() {
        ["api", version, ref rest @ ..] if !rest.is_empty() => resource(shared, req, accept, "", version, rest),
        ["apis", group, version, ref rest @ ..] if !rest.is_empty() => {
            resource(shared, req, accept, group, version, rest)
        }
        _ if !get => method_not_allowed(),
        ["version"] => ok_json(&json!({
            "major": "1", "minor": "35", "gitVersion": "v1.35.0", "gitCommit": "0000000000000000000000000000000000000000",
            "gitTreeState": "clean", "buildDate": "2025-12-17T12:00:00Z", "goVersion": "go1.25.5", "compiler": "gc",
            "platform": "linux/amd64",
        })),
        ["healthz" | "livez" | "readyz"] => ok("text/plain; charset=utf-8", b"ok".to_vec()),
        ["api"] => discovery_root(shared, true, accept, addr),
        ["apis"] => discovery_root(shared, false, accept, addr),
        ["api", version] => api_resource_list("", version).map_or_else(not_found, |list| ok_json(&list)),
        ["apis", group] => api_group(group).map_or_else(not_found, |mut g| {
            g["kind"] = "APIGroup".into();
            g["apiVersion"] = "v1".into();
            ok_json(&g)
        }),
        ["apis", group, version] => api_resource_list(group, version).map_or_else(not_found, |list| ok_json(&list)),
        _ => not_found(),
    }
}

/// Everything below a group-version: collections and single objects.
fn resource(
    shared: &Arc<Shared>,
    req: &Request<Incoming>,
    accept: Option<&str>,
    group: &str,
    version: &str,
    rest: &[&str],
) -> Response<Body> {
    let (ns, plural, name) = match *rest {
        [plural] => (None, plural, None),
        [plural, name] => (None, plural, Some(name)),
        ["namespaces", ns, plural] => (Some(ns), plural, None),
        ["namespaces", ns, plural, name] => (Some(ns), plural, Some(name)),
        _ => return not_found(),
    };
    let Some(k) = kind_index(group, version, plural) else {
        let create_only = EXTRA.iter().any(|e| e.0 == group && e.1 == version && e.2 == plural);
        return if create_only { method_not_allowed() } else { not_found() };
    };
    let d = &KINDS[k];
    if (ns.is_some() && !d.namespaced) || (name.is_some() && d.namespaced && ns.is_none()) {
        return not_found();
    }
    let params = Params::parse(req.uri().query());
    let format = match negotiate(accept, shared.world.cfg.table_support, params.include.as_deref()) {
        Ok(format) => format,
        Err(response) => return response,
    };
    match (req.method(), name) {
        (&Method::GET, None) if params.watch => start_watch(shared, k, ns, &params, format),
        (&Method::GET, None) => list(shared, k, ns, &params, format),
        (&Method::GET, Some(name)) => {
            let found = shared.state().get(d.k, ns.unwrap_or(""), name).cloned();
            match found {
                Some(obj) => single(shared, d, &obj, format),
                None => object_not_found(d, name),
            }
        }
        (&Method::DELETE, Some(name)) => {
            let removed = shared.mutate(|state, world| state.remove(world, d.k, ns.unwrap_or(""), name));
            match removed {
                Some(obj) => single(shared, d, &obj, format),
                None => object_not_found(d, name),
            }
        }
        _ => method_not_allowed(),
    }
}

fn single(shared: &Shared, d: &KindDef, obj: &Obj, format: Format) -> Response<Body> {
    let mut out = Vec::with_capacity(2048);
    write_single(&mut out, d, obj.json(&shared.world), format, now_secs());
    ok(content_type(format), out)
}

fn object_not_found(d: &KindDef, name: &str) -> Response<Body> {
    let message = format!("{} \"{name}\" not found", d.qualified());
    status(404, "NotFound", &message, json!({"name": name, "group": d.group, "kind": d.plural}))
}

fn continue_token(id: u64, offset: usize) -> String {
    format!("{id:016x}g{offset:x}")
}

fn parse_continue(token: &str) -> Option<(u64, usize)> {
    let (id, offset) = token.split_once('g')?;
    Some((u64::from_str_radix(id, 16).ok()?, usize::from_str_radix(offset, 16).ok()?))
}

fn list(shared: &Shared, k: usize, ns: Option<&str>, params: &Params, format: Format) -> Response<Body> {
    let d = &KINDS[k];
    let fault = {
        let mut state = shared.state();
        state.stores[k].lists += 1;
        state.stores[k].list_faults.pop_front()
    };
    if let Some(fault) = fault {
        return fault.response(Some(d), "list", ns);
    }
    let (snapshot, offset, id) = match &params.cont {
        Some(token) => {
            let Some((id, offset)) = parse_continue(token) else {
                return bad_request("continue key is not valid: unable to decode");
            };
            let snapshot = shared.state().snapshot(id).filter(|s| s.k == k);
            match snapshot {
                Some(snapshot) => (snapshot, offset, Some(id)),
                None => return status(410, "Expired", EXPIRED_CONTINUE, Value::Null),
            }
        }
        None => {
            let selector = match Selector::parse(d.k, params.labels.as_deref(), params.fields.as_deref()) {
                Ok(selector) => selector,
                Err(message) => return bad_request(&message),
            };
            let (mut items, rv) = shared.collect(k, ns);
            if !selector.is_empty() {
                items.retain(|o| selector.matches(o.json(&shared.world)));
            }
            (Arc::new(Snapshot { k, rv, items, selective: !selector.is_empty() }), 0, None)
        }
    };
    let len = snapshot.items.len();
    let start = offset.min(len);
    let end = if params.limit == 0 { len } else { start.saturating_add(params.limit).min(len) };
    let token = (end < len).then(|| {
        let id = id.unwrap_or_else(|| shared.state().retain_snapshot(snapshot.clone()));
        continue_token(id, end)
    });
    let remaining = (token.is_some() && !snapshot.selective).then(|| len - end);
    let body =
        render_list(&shared.world, d, format, &snapshot.items[start..end], snapshot.rv, token.as_deref(), remaining);
    ok(content_type(format), body)
}

// ---------------------------------------------------------------------------------------------
// Watch
// ---------------------------------------------------------------------------------------------

struct WatchRequest {
    k: usize,
    ns: Option<Arc<str>>,
    selector: Selector,
    format: Format,
    /// `None` (or 0): start with synthetic ADDED events for the current state.
    from: Option<u64>,
    bookmarks: bool,
    timeout: Duration,
}

fn start_watch(shared: &Arc<Shared>, k: usize, ns: Option<&str>, params: &Params, format: Format) -> Response<Body> {
    let d = &KINDS[k];
    let fault = {
        let mut state = shared.state();
        state.stores[k].watches += 1;
        state.stores[k].watch_faults.pop_front()
    };
    if let Some(fault) = fault {
        return fault.response(Some(d), "watch", ns);
    }
    let selector = match Selector::parse(d.k, params.labels.as_deref(), params.fields.as_deref()) {
        Ok(selector) => selector,
        Err(message) => return bad_request(&message),
    };
    let from = match params.rv.as_deref().map(str::parse::<u64>) {
        None => None,
        Some(Ok(rv)) => Some(rv).filter(|rv| *rv > 0),
        Some(Err(_)) => return bad_request("invalid resourceVersion: must be a non-negative integer"),
    };
    let timeout = match params.timeout {
        Some(secs) if secs > 0 => Duration::from_secs(secs),
        _ => shared.world.cfg.default_watch_timeout,
    };
    let request =
        WatchRequest { k, ns: ns.map(Arc::from), selector, format, from, bookmarks: params.bookmarks, timeout };
    let (tx, rx) = mpsc::channel(8);
    // Counted before the response goes out, so a client that sees the stream open is counted.
    shared.active_watches.fetch_add(1, Ordering::Relaxed);
    tokio::spawn(run_watch(WatchGuard(shared.clone()), request, tx));
    respond(StatusCode::OK, content_type(format), Body::Stream(rx))
}

/// Decrements the active-watch gauge when a watch task ends, however it ends.
struct WatchGuard(Arc<Shared>);

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.0.active_watches.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Sends the buffered lines as one chunk. False when the client is gone.
async fn flush(tx: &mpsc::Sender<io::Result<Bytes>>, buf: &mut Vec<u8>) -> bool {
    buf.is_empty() || tx.send(Ok(Bytes::from(std::mem::take(buf)))).await.is_ok()
}

/// Flush threshold while replaying many events, to bound memory per stream.
const WATCH_CHUNK: usize = 64 * 1024;

async fn run_watch(guard: WatchGuard, w: WatchRequest, tx: mpsc::Sender<io::Result<Bytes>>) {
    let shared = &guard.0;
    let d = &KINDS[w.k];
    let world = &shared.world;
    let mut changed = shared.changed.subscribe();
    let mut dropped = shared.drop_watches.subscribe();
    let deadline = Instant::now() + w.timeout;
    let interval = world.cfg.bookmark_interval;
    let mut next_bookmark = Instant::now() + interval;
    let mut columns = true;
    let mut buf = Vec::new();

    let mut cursor = match w.from {
        Some(rv) => rv,
        None => {
            let (items, rv) = shared.collect(w.k, w.ns.as_deref());
            for obj in items {
                let json = obj.json(world);
                if w.selector.matches(json) {
                    write_event(&mut buf, "ADDED", d, json, w.format, &mut columns);
                    if buf.len() >= WATCH_CHUNK && !flush(&tx, &mut buf).await {
                        return;
                    }
                }
            }
            rv
        }
    };

    loop {
        // Everything for this type up to `head` is either in `batch` or was sent earlier, so
        // the cursor (and any bookmark) can safely advance to `head` afterwards.
        let (batch, head, floor) = {
            let state = shared.state();
            let store = &state.stores[w.k];
            let start = store.log.partition_point(|e| e.rv <= cursor);
            let batch: Vec<LogEntry> =
                if cursor < store.floor { Vec::new() } else { store.log.iter().skip(start).cloned().collect() };
            (batch, state.rv, store.floor)
        };
        if cursor < floor {
            let message = format!("too old resource version: {cursor} ({floor})");
            push(&mut buf, r#"{"type":"ERROR","object":"#);
            put(&mut buf, &status_value(410, "Expired", &message, Value::Null));
            push(&mut buf, "}\n");
            flush(&tx, &mut buf).await;
            return;
        }
        for entry in &batch {
            if w.ns.as_ref().is_some_and(|ns| *entry.obj.ns != **ns) {
                continue;
            }
            let json = entry.obj.json(world);
            let matches = w.selector.matches(json);
            let ty = match entry.change {
                Change::Added => matches.then_some("ADDED"),
                Change::Deleted => matches.then_some("DELETED"),
                Change::Modified => {
                    let matched_before =
                        w.selector.is_empty() || entry.prev.as_ref().is_some_and(|p| w.selector.matches(p.json(world)));
                    match (matched_before, matches) {
                        (true, true) => Some("MODIFIED"),
                        (false, true) => Some("ADDED"),
                        (true, false) => Some("DELETED"),
                        (false, false) => None,
                    }
                }
            };
            if let Some(ty) = ty {
                write_event(&mut buf, ty, d, json, w.format, &mut columns);
                if buf.len() >= WATCH_CHUNK && !flush(&tx, &mut buf).await {
                    return;
                }
            }
        }
        cursor = cursor.max(head);
        let now = Instant::now();
        let closing = now >= deadline;
        if w.bookmarks && (closing || now >= next_bookmark) {
            write_bookmark(&mut buf, d, w.format, cursor);
            next_bookmark = now + interval;
        }
        if !flush(&tx, &mut buf).await || closing {
            // Dropping `tx` ends the chunked body cleanly.
            return;
        }
        let wake_at = if w.bookmarks { deadline.min(next_bookmark) } else { deadline };
        tokio::select! {
            _ = changed.changed() => {}
            _ = dropped.changed() => {
                // An error mid-body makes hyper reset the connection without the final chunk.
                let _ = tx.send(Err(io::Error::new(io::ErrorKind::ConnectionAborted, "watch dropped by fault injection"))).await;
                return;
            }
            _ = tokio::time::sleep_until(wake_at) => {}
            _ = tx.closed() => return,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Churn
// ---------------------------------------------------------------------------------------------

/// Namespaces the churn task may add on top of the configured ones.
const MAX_CHURN_NAMESPACES: usize = 25;

async fn churn(shared: Arc<Shared>) {
    let rate = shared.world.cfg.churn_per_second;
    if !rate.is_finite() || rate <= 0.0 {
        return;
    }
    let period = Duration::from_secs_f64((1.0 / rate).clamp(0.01, 1.0));
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut rng = Rng::new(shared.world.cfg.seed ^ 0xC0FF_EE00);
    let (mut budget, mut extra_namespaces) = (0.0_f64, 0_usize);
    loop {
        tick.tick().await;
        budget += rate * period.as_secs_f64();
        let ops = budget as usize;
        budget -= ops as f64;
        if ops > 0 {
            shared.mutate(|state, world| {
                for _ in 0..ops {
                    churn_once(state, world, &mut rng, &mut extra_namespaces);
                }
            });
        }
    }
}

/// One background mutation: mostly pod lifecycle, sometimes other kinds, rarely a new namespace.
fn churn_once(state: &mut State, world: &World, rng: &mut Rng, extra_namespaces: &mut usize) {
    let namespaces = world.cfg.namespaces + *extra_namespaces;
    if namespaces == 0 {
        return;
    }
    let ns = world.ns_name(rng.below(namespaces));
    let now = now_secs();
    match rng.below(100) {
        0..60 => churn_pod(state, world, rng, &ns, now),
        60..75 => churn_event(state, world, rng, &ns, now),
        75..85 => state.modify_random(world, K::Deployment, &ns, rng, |v, rng| {
            let ready = (gi(v, "/spec/replicas") - rng.below(2) as i64).max(0);
            set(v, "/status/readyReplicas", ready);
            set(v, "/status/availableReplicas", ready);
        }),
        85..93 => state.modify_random(world, K::ConfigMap, &ns, rng, |v, _| {
            if let Some(data) = v.get_mut("data").and_then(Value::as_object_mut) {
                data.insert("updated-at".to_owned(), rfc3339(now).into());
            }
        }),
        93..96 => state.modify_random(world, K::Rollout, &ns, rng, |v, rng| {
            let available = (gi(v, "/spec/replicas") - rng.below(2) as i64).max(0);
            set(v, "/status/phase", if available == gi(v, "/spec/replicas") { "Healthy" } else { "Progressing" });
            set(v, "/status/availableReplicas", available);
        }),
        96..99 => state.modify_random(world, K::Node, "", rng, |v, _| {
            if let Some(conditions) = v.pointer_mut("/status/conditions").and_then(Value::as_array_mut) {
                for condition in conditions {
                    set(condition, "/lastHeartbeatTime", rfc3339(now));
                }
            }
        }),
        _ if *extra_namespaces < MAX_CHURN_NAMESPACES => {
            let index = world.cfg.namespaces + *extra_namespaces;
            *extra_namespaces += 1;
            state.insert_generated(world, K::Namespace, 0, &Arc::from(""), index, now, true);
            let ns_name: Arc<str> = world.ns_name(index).into();
            for d in KINDS.iter().filter(|d| d.namespaced) {
                for i in 0..world.count(d.k) {
                    state.insert_generated(world, d.k, index, &ns_name, i, now, true);
                }
            }
        }
        _ => churn_event(state, world, rng, &ns, now),
    }
}

fn churn_pod(state: &mut State, world: &World, rng: &mut Rng, ns: &str, now: i64) {
    let Some(obj) = state.pick(K::Pod, ns, rng) else { return };
    let mut pod = obj.json(world).clone();
    let restarts = gi(&pod, "/status/containerStatuses/0/restartCount");
    let node = match gs(&pod, "/spec/nodeName") {
        "" => world.node(rng.below(world.cfg.nodes.max(1))),
        name => (name.to_owned(), gs(&pod, "/status/hostIP").to_owned()),
    };
    let (next, restarts) = match pod_state_of(&pod) {
        PodState::Terminating => {
            // The pod goes away and its controller creates a replacement.
            state.remove(world, K::Pod, ns, &obj.name);
            let name = match gs(&pod, "/metadata/generateName") {
                "" => obj.name.to_string(),
                prefix => format!("{prefix}{}", suffix(rng.next(), None, 5)),
            };
            let uid = world.uid(K::Pod, ns, &name, state.rv + 1);
            if let Some(meta) = meta_mut(&mut pod) {
                meta.insert("name".to_owned(), name.into());
                meta.insert("uid".to_owned(), uid.into());
                meta.insert("creationTimestamp".to_owned(), rfc3339(now).into());
            }
            if let Some(status) = pod.get_mut("status").and_then(Value::as_object_mut) {
                status.remove("podIP");
            }
            (PodState::Pending, 0)
        }
        PodState::Pending | PodState::ImagePull => (PodState::Running, restarts),
        PodState::Running => match rng.below(100) {
            0..55 => (PodState::Running, restarts + 1),
            55..80 => (PodState::CrashLoop, restarts + 1),
            _ => (PodState::Terminating, restarts),
        },
        PodState::CrashLoop | PodState::Error if rng.below(10) < 7 => (PodState::Running, restarts),
        PodState::CrashLoop | PodState::Error => (PodState::CrashLoop, restarts + 1),
        PodState::Completed => return,
    };
    apply_pod_state(&mut pod, next, restarts, &node, now, now);
    state.put(world, K::Pod, pod);
}

fn churn_event(state: &mut State, world: &World, rng: &mut Rng, ns: &str, now: i64) {
    match rng.below(10) {
        0..5 => state.modify_random(world, K::Event, ns, rng, |v, _| {
            let count = gi(v, "/count") + 1;
            set(v, "/count", count);
            set(v, "/lastTimestamp", rfc3339(now));
        }),
        5..8 => {
            let Some(pod) = state.pick(K::Pod, ns, rng) else { return };
            let h = rng.next();
            let name = format!("{}.{h:016x}", pod.name);
            let uid = gs(pod.json(world), "/metadata/uid").to_owned();
            let event = world.event_json(ns, &name, 0, (K::Pod, &pod.name, &uid), h, now, now, 1);
            state.put(world, K::Event, event);
        }
        _ => {
            if let Some(event) = state.pick(K::Event, ns, rng) {
                state.remove(world, K::Event, ns, &event.name);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Public control handle
// ---------------------------------------------------------------------------------------------

/// Why a [`MockCluster`] object operation was rejected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MockError {
    #[error("the mock cluster does not serve resource type {0}")]
    UnknownType(String),
    #[error("invalid object: {0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0} already exists")]
    AlreadyExists(String),
}

/// A running mock API server. Serves until dropped.
///
/// All object, fault and counter methods are synchronous, cheap and callable from any thread.
/// Resource types are addressed by [`TypeKey`], e.g. `TypeKey::new("", "v1", "pods")`.
pub struct MockCluster {
    shared: Arc<Shared>,
    addr: SocketAddr,
    url: http::Uri,
    server: JoinHandle<()>,
    churn: Option<JoinHandle<()>>,
}

impl MockCluster {
    /// Generates the cluster described by `config`, binds `127.0.0.1:0` and starts serving (and
    /// churning, if configured) on `rt`. Does not block on IO; safe to call from any thread.
    pub fn start(config: MockConfig, rt: &Handle) -> io::Result<Self> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let url: http::Uri = format!("http://{addr}").parse().map_err(io::Error::other)?;
        let world = World::new(config);
        let state = State::seed(&world);
        let shared = Arc::new(Shared {
            changed: watch::Sender::new(state.rv),
            drop_watches: watch::Sender::new(0),
            state: Mutex::new(state),
            world,
            active_watches: AtomicUsize::new(0),
        });
        let _runtime = rt.enter();
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let server = rt.spawn(serve(listener, shared.clone(), addr));
        let churn = (shared.world.cfg.churn_per_second > 0.0).then(|| rt.spawn(churn(shared.clone())));
        Ok(Self { shared, addr, url, server, churn })
    }

    /// The listening address (always on 127.0.0.1).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Client configuration for this server: plain HTTP, no credentials.
    pub fn kube_config(&self) -> kube::Config {
        kube::Config::new(self.url.clone())
    }

    pub fn config(&self) -> &MockConfig {
        &self.shared.world.cfg
    }

    /// Stops the background churn for good (no-op when none was configured), so a test or
    /// benchmark can let the cluster settle and compare final states.
    pub fn stop_churn(&self) {
        if let Some(churn) = &self.churn {
            churn.abort();
        }
    }

    /// The cluster-wide resourceVersion (the rv of the latest change).
    pub fn resource_version(&self) -> u64 {
        self.shared.state().rv
    }

    fn kind(ty: &TypeKey) -> Result<&'static KindDef, MockError> {
        kind_index(&ty.group, &ty.version, &ty.plural)
            .map(|k| &KINDS[k])
            .ok_or_else(|| MockError::UnknownType(ty.to_string()))
    }

    /// Number of objects of a type across all namespaces (0 for unknown types).
    pub fn object_count(&self, ty: &TypeKey) -> usize {
        Self::kind(ty).map_or(0, |d| self.shared.state().stores[d.k as usize].objects.len())
    }

    /// Full JSON of one object. `namespace` is ignored for cluster-scoped types.
    pub fn object(&self, ty: &TypeKey, namespace: Option<&str>, name: &str) -> Option<Value> {
        let d = Self::kind(ty).ok()?;
        let obj = self
            .shared
            .state()
            .get(d.k, if d.namespaced { namespace.unwrap_or("default") } else { "" }, name)
            .cloned()?;
        Some(obj.json(&self.shared.world).clone())
    }

    /// Creates an object and emits ADDED. `metadata.name` is required; `apiVersion`, `kind`,
    /// `metadata.namespace` (default `default`), `uid` and `creationTimestamp` are filled in
    /// when missing. Returns the new resourceVersion.
    pub fn add_object(&self, ty: &TypeKey, mut object: Value) -> Result<u64, MockError> {
        let d = Self::kind(ty)?;
        let root = object.as_object_mut().ok_or_else(|| MockError::Invalid("not a JSON object".to_owned()))?;
        root.insert("apiVersion".to_owned(), d.api_version().into());
        root.insert("kind".to_owned(), d.kind.into());
        let meta = root
            .entry("metadata")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| MockError::Invalid("metadata is not an object".to_owned()))?;
        let name = match meta.get("name").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => return Err(MockError::Invalid("metadata.name is required".to_owned())),
        };
        let ns = match (d.namespaced, meta.get("namespace").and_then(Value::as_str)) {
            (false, _) => {
                meta.remove("namespace");
                String::new()
            }
            (true, Some(ns)) if !ns.is_empty() => ns.to_owned(),
            (true, _) => {
                meta.insert("namespace".to_owned(), "default".into());
                "default".to_owned()
            }
        };
        self.shared.mutate(|state, world| {
            if state.get(d.k, &ns, &name).is_some() {
                return Err(MockError::AlreadyExists(format!("{} {ns}/{name}", d.qualified())));
            }
            if let Some(meta) = meta_mut(&mut object) {
                meta.entry("uid").or_insert_with(|| world.uid(d.k, &ns, &name, state.rv + 1).into());
                meta.entry("creationTimestamp").or_insert_with(|| rfc3339(now_secs()).into());
            }
            Ok(state.put(world, d.k, object))
        })
    }

    /// Applies `f` to an object's JSON and emits MODIFIED. Identity fields (`name`,
    /// `namespace`, `uid`) are restored if `f` changes them. Returns the new resourceVersion.
    pub fn modify_object(
        &self,
        ty: &TypeKey,
        namespace: Option<&str>,
        name: &str,
        f: impl FnOnce(&mut Value),
    ) -> Result<u64, MockError> {
        let d = Self::kind(ty)?;
        let ns = if d.namespaced { namespace.unwrap_or("default") } else { "" };
        self.shared.mutate(|state, world| {
            let current = state
                .get(d.k, ns, name)
                .cloned()
                .ok_or_else(|| MockError::NotFound(format!("{} {ns}/{name}", d.qualified())))?;
            let original = current.json(world);
            let mut json = original.clone();
            f(&mut json);
            if !json.get("metadata").is_some_and(Value::is_object) {
                return Err(MockError::Invalid("metadata is not an object".to_owned()));
            }
            for field in ["/metadata/name", "/metadata/namespace", "/metadata/uid"] {
                if let (Some(value), Some(meta)) = (original.pointer(field), meta_mut(&mut json)) {
                    meta.insert(field.rsplit('/').next().unwrap_or_default().to_owned(), value.clone());
                }
            }
            Ok(state.put(world, d.k, json))
        })
    }

    /// Deletes an object and emits DELETED. Returns the deletion's resourceVersion.
    pub fn delete_object(&self, ty: &TypeKey, namespace: Option<&str>, name: &str) -> Result<u64, MockError> {
        let d = Self::kind(ty)?;
        let ns = if d.namespaced { namespace.unwrap_or("default") } else { "" };
        self.shared
            .mutate(|state, world| state.remove(world, d.k, ns, name))
            .map(|obj| obj.rv)
            .ok_or_else(|| MockError::NotFound(format!("{} {ns}/{name}", d.qualified())))
    }

    /// Makes the next LIST of `ty` (any namespace, any page) fail with `fault`. Calls queue up.
    pub fn fail_next_list(&self, ty: &TypeKey, fault: Fault) -> Result<(), MockError> {
        let d = Self::kind(ty)?;
        self.shared.state().stores[d.k as usize].list_faults.push_back(fault);
        Ok(())
    }

    /// Makes the next WATCH request of `ty` fail with an HTTP error. Calls queue up.
    pub fn fail_next_watch(&self, ty: &TypeKey, fault: Fault) -> Result<(), MockError> {
        let d = Self::kind(ty)?;
        self.shared.state().stores[d.k as usize].watch_faults.push_back(fault);
        Ok(())
    }

    /// While `Some`, every request (including discovery) fails with the fault, e.g. to simulate
    /// expired credentials with [`Fault::Unauthorized`].
    pub fn fail_all_requests(&self, fault: Option<Fault>) {
        self.shared.state().fail_all = fault;
    }

    /// Abruptly resets every open watch connection (clients see a truncated body).
    pub fn drop_watches(&self) {
        self.shared.drop_watches.send_modify(|generation| *generation += 1);
    }

    /// Forgets all watch history and list snapshots: watches resumed from any earlier
    /// resourceVersion get an ERROR event with a 410 Status, and outstanding continue tokens
    /// get HTTP 410. Open watches that are already caught up are unaffected.
    pub fn expire_resource_versions(&self) {
        self.shared.mutate(|state, _| {
            // Advance the rv so even a client that is fully caught up holds a stale version.
            state.rv += 1;
            let rv = state.rv;
            for store in &mut state.stores {
                store.log.clear();
                store.floor = rv;
            }
            state.snapshots.clear();
        });
    }

    /// Delays every response by `delay` (zero to disable).
    pub fn set_response_delay(&self, delay: Duration) {
        self.shared.state().delay = delay;
    }

    /// Requests received for an exact URL path (query string excluded), e.g. `/api/v1/pods`.
    pub fn request_count(&self, path: &str) -> u64 {
        self.shared.state().requests.get(path).copied().unwrap_or(0)
    }

    /// LIST requests (each page counts) received for a type, across all namespaces.
    pub fn list_count(&self, ty: &TypeKey) -> u64 {
        Self::kind(ty).map_or(0, |d| self.shared.state().stores[d.k as usize].lists)
    }

    /// WATCH requests received for a type, across all namespaces.
    pub fn watch_count(&self, ty: &TypeKey) -> u64 {
        Self::kind(ty).map_or(0, |d| self.shared.state().stores[d.k as usize].watches)
    }

    pub fn total_requests(&self) -> u64 {
        self.shared.state().total_requests
    }

    /// Watch streams currently open.
    pub fn active_watches(&self) -> usize {
        self.shared.active_watches.load(Ordering::Relaxed)
    }

    pub fn reset_counters(&self) {
        let mut state = self.shared.state();
        state.requests.clear();
        state.total_requests = 0;
        for store in &mut state.stores {
            store.lists = 0;
            store.watches = 0;
        }
    }
}

impl Drop for MockCluster {
    fn drop(&mut self) {
        // Aborting the accept loop drops its JoinSet, which aborts every connection; watch
        // tasks then see their channel close and exit.
        self.server.abort();
        if let Some(churn) = &self.churn {
            churn.abort();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------------------------

/// The "Demo" provider: offers a few in-process mock clusters so the app can be used and
/// demonstrated with no real cluster. Each `connect` starts a fresh [`MockCluster`] that lives
/// until the connection's cleanup runs (or the `Connection` is dropped).
pub struct MockProvider {
    rt: Handle,
}

/// `(id, title, config)` of the offered clusters.
fn demo_clusters() -> [(&'static str, &'static str, MockConfig); 3] {
    [
        ("demo-small", "Demo (small)", MockConfig { churn_per_second: 0.5, ..MockConfig::small() }),
        ("demo-large", "Demo (large)", MockConfig::large()),
        (
            "demo-churn",
            "Demo (busy)",
            MockConfig {
                namespaces: 24,
                nodes: 12,
                pods_per_namespace: 40,
                deployments_per_namespace: 5,
                churn_per_second: 50.0,
                seed: 7,
                ..MockConfig::small()
            },
        ),
    ]
}

impl MockProvider {
    /// `rt` is the tokio runtime the mock servers run on.
    pub fn new(rt: Handle) -> Self {
        Self { rt }
    }

    /// The configuration behind one of the offered cluster ids.
    pub fn config_for(id: &str) -> Option<MockConfig> {
        demo_clusters().into_iter().find(|(cluster, ..)| *cluster == id).map(|(.., config)| config)
    }
}

struct MockCleanup(Mutex<Option<MockCluster>>);

#[async_trait]
impl ConnectionCleanup for MockCleanup {
    async fn cleanup(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

#[async_trait]
impl ClusterProvider for MockProvider {
    fn id(&self) -> &'static str {
        "demo"
    }

    fn name(&self) -> &'static str {
        "Demo"
    }

    fn description(&self) -> &'static str {
        "Simulated clusters running inside Kuboid: no network, no credentials"
    }

    async fn status(&self) -> ProviderStatus {
        ProviderStatus {
            state: ProviderState::Ready { detail: "In-process simulated clusters".into() },
            actions: Vec::new(),
        }
    }

    async fn list(&self) -> Result<Vec<ClusterEntry>, ProviderError> {
        let entries = demo_clusters().into_iter().map(|(id, title, c)| {
            let churn = if c.churn_per_second > 0.0 {
                format!("{} changes/s", c.churn_per_second)
            } else {
                "static".to_owned()
            };
            ClusterEntry {
                id: id.into(),
                title: title.into(),
                subtitle: format!(
                    "{} namespaces · {} pods · {churn}",
                    c.namespaces,
                    c.namespaces * c.pods_per_namespace
                )
                .into(),
                group: "".into(),
                tags: vec!["demo".into()],
                search_text: format!("{id} demo mock simulated").into(),
            }
        });
        Ok(entries.collect())
    }

    async fn connect(&self, entry: &ClusterEntry, _request: &ConnectRequest) -> Result<Connection, ProviderError> {
        let config = Self::config_for(&entry.id)
            .ok_or_else(|| ProviderError::Other(format!("unknown demo cluster: {}", entry.id)))?;
        let rt = self.rt.clone();
        // Generation is CPU work; keep it off the caller's (UI) executor.
        let cluster = self
            .rt
            .spawn_blocking(move || MockCluster::start(config, &rt))
            .await
            .map_err(|e| ProviderError::Other(format!("demo cluster failed to start: {e}")))?
            .map_err(|e| ProviderError::Unavailable(format!("demo cluster could not listen on localhost: {e}")))?;
        Ok(Connection {
            config: cluster.kube_config(),
            display_name: entry.title.clone(),
            detail: entry.subtitle.clone(),
            default_namespace: Some("default".into()),
            cleanup: Some(Arc::new(MockCleanup(Mutex::new(Some(cluster))))),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use futures::{AsyncBufRead, AsyncBufReadExt, StreamExt};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::APIResourceList;
    use kube::Client;

    use super::*;

    const TABLE: &str = "application/json;as=Table;v=v1;g=meta.k8s.io,application/json";
    type Lines = futures::io::Lines<Pin<Box<dyn AsyncBufRead + Send>>>;

    fn pods() -> TypeKey {
        TypeKey::new("", "v1", "pods")
    }

    fn start(config: MockConfig) -> (MockCluster, Client) {
        let cluster = MockCluster::start(config, &Handle::current()).expect("mock cluster starts");
        let client = Client::try_from(cluster.kube_config()).expect("client");
        (cluster, client)
    }

    fn request(path: &str, accept: &str) -> http::Request<Vec<u8>> {
        http::Request::get(path).header(ACCEPT, accept).body(Vec::new()).expect("valid request")
    }

    async fn get(client: &Client, path: &str, accept: &str) -> Value {
        let text = client.request_text(request(path, accept)).await.unwrap_or_else(|e| panic!("GET {path}: {e}"));
        serde_json::from_str(&text).expect("JSON body")
    }

    /// The Status of a failed request.
    async fn get_err(client: &Client, path: &str) -> kube::core::Status {
        match client.request_text(request(path, JSON)).await {
            Err(kube::Error::Api(status)) => *status,
            other => panic!("expected an API error for {path}, got {other:?}"),
        }
    }

    async fn open_watch(client: &Client, path: &str, accept: &str) -> Lines {
        let stream = client.request_stream(request(path, accept)).await.expect("watch opens");
        (Box::pin(stream) as Pin<Box<dyn AsyncBufRead + Send>>).lines()
    }

    /// Next watch event; `None` when the stream ended cleanly.
    async fn next_event(lines: &mut Lines) -> Option<Value> {
        let line =
            tokio::time::timeout(Duration::from_secs(10), lines.next()).await.expect("watch event within 10s")?;
        Some(serde_json::from_str(&line.expect("watch stream intact")).expect("JSON event"))
    }

    fn rv_of(v: &Value) -> u64 {
        gs(v, "/metadata/resourceVersion").parse().expect("numeric resourceVersion")
    }

    fn names(list: &Value, key: &str) -> Vec<String> {
        let pointer = if key == "rows" { "/object/metadata" } else { "/metadata" };
        array(list, &format!("/{key}"))
            .iter()
            .map(|item| {
                format!("{}/{}", gs(item, &format!("{pointer}/namespace")), gs(item, &format!("{pointer}/name")))
            })
            .collect()
    }

    fn test_pod(name: &str, labels: Value) -> Value {
        json!({
            "metadata": {"name": name, "namespace": "default", "labels": labels},
            "spec": {"containers": [{"name": "main", "image": "example/test:1"}]},
            "status": {"phase": "Pending"},
        })
    }

    #[test]
    fn kind_table_matches_enum_order() {
        for (i, d) in KINDS.iter().enumerate() {
            assert_eq!(d.k as usize, i, "{}", d.plural);
        }
    }

    #[test]
    fn time_helpers_round_trip() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_709_210_096), "2024-02-29T12:34:56Z");
        for t in [0, 951_782_400, 1_709_210_096, 1_797_292_800, 4_102_444_799] {
            assert_eq!(parse_rfc3339(&rfc3339(t)), Some(t));
        }
        assert_eq!(parse_rfc3339("2024-02-29T12:34:56.123456Z"), Some(1_709_210_096));
        assert_eq!(parse_rfc3339("garbage"), None);
        let cases = [
            (5, "5s"),
            (119, "119s"),
            (125, "2m5s"),
            (700, "11m"),
            (3 * 3600 + 120, "3h2m"),
            (30 * 3600, "30h"),
            (3 * DAY + 3600, "3d1h"),
            (40 * DAY, "40d"),
            (800 * DAY, "2y70d"),
        ];
        for (secs, expected) in cases {
            assert_eq!(human_duration(secs), expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn discovery_documents_parse_into_k8s_types() {
        let (_cluster, client) = start(MockConfig::small());

        let version = client.apiserver_version().await.expect("version");
        assert_eq!((version.major.as_str(), version.minor.as_str()), ("1", "35"));
        assert_eq!(client.list_core_api_versions().await.expect("APIVersions").versions, ["v1"]);

        let groups = client.list_api_groups().await.expect("APIGroupList").groups;
        let group_names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            group_names,
            ["apps", "batch", "apiextensions.k8s.io", "argoproj.io", "demo.kuboid.dev", "authorization.k8s.io"]
        );
        assert_eq!(groups[0].preferred_version.as_ref().map(|v| v.group_version.as_str()), Some("apps/v1"));

        let core = client.list_core_api_resources("v1").await.expect("core resources");
        assert_eq!(core.group_version, "v1");
        let pods = core.resources.iter().find(|r| r.name == "pods").expect("pods");
        assert!(pods.namespaced && pods.kind == "Pod" && pods.verbs.iter().any(|v| v == "watch"));
        assert_eq!(pods.short_names.as_deref(), Some(&["po".to_owned()][..]));
        assert_eq!(pods.categories.as_deref(), Some(&["all".to_owned()][..]));
        assert!(core.resources.iter().any(|r| r.name == "pods/log"), "subresources are advertised");
        let bindings = core.resources.iter().find(|r| r.name == "bindings").expect("bindings");
        assert_eq!(bindings.verbs, ["create"]);
        assert!(!core.resources.iter().find(|r| r.name == "nodes").expect("nodes").namespaced);

        let apps = client.list_api_group_resources("apps/v1").await.expect("apps resources");
        assert!(apps.resources.iter().any(|r| r.name == "deployments" && r.kind == "Deployment"));
        let custom = client.list_api_group_resources("argoproj.io/v1alpha1").await.expect("custom resources");
        assert_eq!(custom.resources[0].name, "rollouts");

        let aggregated = client.list_api_groups_aggregated().await.expect("aggregated /apis");
        let apps = aggregated
            .items
            .iter()
            .find(|g| g.metadata.as_ref().and_then(|m| m.name.as_deref()) == Some("apps"))
            .expect("apps group");
        let deployments = apps.versions[0]
            .resources
            .iter()
            .find(|r| r.resource.as_deref() == Some("deployments"))
            .expect("deployments");
        assert_eq!(deployments.scope.as_deref(), Some("Namespaced"));
        assert!(deployments.verbs.iter().any(|v| v == "list"));
        assert!(deployments.subresources.iter().any(|s| s.subresource.as_deref() == Some("scale")));
        let core = client.list_core_api_versions_aggregated().await.expect("aggregated /api");
        assert_eq!(core.items.len(), 1);
        assert!(
            core.items[0].versions[0]
                .resources
                .iter()
                .any(|r| r.resource.as_deref() == Some("namespaces") && r.scope.as_deref() == Some("Cluster"))
        );

        let v2beta1 = "application/json;g=apidiscovery.k8s.io;v=v2beta1;as=APIGroupDiscoveryList,application/json";
        assert_eq!(get(&client, "/apis", v2beta1).await["apiVersion"], "apidiscovery.k8s.io/v2beta1");
        assert_eq!(get(&client, "/apis/apps", JSON).await["kind"], "APIGroup");
        assert_eq!(get_err(&client, "/apis/nope.example.com/v1").await.code, 404);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn legacy_discovery_when_aggregation_is_disabled() {
        let (_cluster, client) = start(MockConfig { aggregated_discovery: false, ..MockConfig::small() });
        let doc = get(&client, "/apis", &format!("{AGGREGATED_V2},application/json")).await;
        assert_eq!(doc["kind"], "APIGroupList");
        let doc = get(&client, "/api", &format!("{AGGREGATED_V2},application/json")).await;
        assert_eq!(doc["kind"], "APIVersions");
        let list: APIResourceList =
            serde_json::from_value(get(&client, "/apis/batch/v1", JSON).await).expect("APIResourceList");
        assert_eq!(list.resources.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["jobs", "cronjobs"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pagination_is_a_consistent_snapshot_returning_each_object_once() {
        let (cluster, client) = start(MockConfig::small());
        let expected = names(&get(&client, "/api/v1/pods", JSON).await, "items");
        assert_eq!(expected.len(), 48);

        let first = get(&client, "/api/v1/pods?limit=7", JSON).await;
        assert_eq!(first["kind"], "PodList");
        assert_eq!(first["metadata"]["remainingItemCount"], 41);
        let rv = first["metadata"]["resourceVersion"].clone();
        let mut seen = names(&first, "items");
        let mut token = gs(&first, "/metadata/continue").to_owned();

        // Mutations between pages must not leak into the snapshot.
        let (victim_ns, victim) = expected[40].split_once('/').expect("ns/name");
        cluster.delete_object(&pods(), Some(victim_ns), victim).expect("delete");
        cluster.add_object(&pods(), test_pod("aaa-first-in-order", json!({}))).expect("add");

        let mut pages = 1;
        while !token.is_empty() {
            let page = get(&client, &format!("/api/v1/pods?limit=7&continue={token}"), JSON).await;
            assert_eq!(page["metadata"]["resourceVersion"], rv, "all pages share the snapshot's resourceVersion");
            seen.extend(names(&page, "items"));
            token = gs(&page, "/metadata/continue").to_owned();
            pages += 1;
            assert_eq!(page["metadata"].get("remainingItemCount").is_some(), !token.is_empty());
        }
        assert_eq!(pages, 7);
        assert_eq!(seen, expected, "every object exactly once, in (namespace, name) order");

        // A fresh list sees the mutations; namespaced lists paginate too.
        let fresh = names(&get(&client, "/api/v1/pods?limit=500", JSON).await, "items");
        assert!(fresh.contains(&"default/aaa-first-in-order".to_owned()) && !fresh.contains(&expected[40]));
        let page = get(&client, "/api/v1/namespaces/kube-system/pods?limit=5", JSON).await;
        assert_eq!(page["metadata"]["remainingItemCount"], 6, "12 pods, one deleted above, 5 returned");
        assert!(names(&page, "items").iter().all(|n| n.starts_with("kube-system/")));

        // Expired and malformed continue tokens.
        let token = gs(&page, "/metadata/continue").to_owned();
        cluster.expire_resource_versions();
        let gone = get_err(&client, &format!("/api/v1/namespaces/kube-system/pods?limit=5&continue={token}")).await;
        assert_eq!((gone.code, gone.reason.as_str()), (410, "Expired"));
        assert_eq!(get_err(&client, "/api/v1/pods?limit=5&continue=bogus").await.code, 400);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn table_negotiation_and_include_object() {
        let (_cluster, client) = start(MockConfig::small());
        let table = get(&client, "/api/v1/pods?limit=10", TABLE).await;
        assert_eq!((table["kind"].as_str(), table["apiVersion"].as_str()), (Some("Table"), Some("meta.k8s.io/v1")));
        let columns: Vec<(&str, i64)> =
            array(&table, "/columnDefinitions").iter().map(|c| (gs(c, "/name"), gi(c, "/priority"))).collect();
        let expected = [
            ("Name", 0),
            ("Ready", 0),
            ("Status", 0),
            ("Restarts", 0),
            ("Age", 0),
            ("IP", 1),
            ("Node", 1),
            ("Nominated Node", 1),
            ("Readiness Gates", 1),
        ];
        assert_eq!(columns, expected);
        assert_eq!(gs(&table, "/columnDefinitions/0/format"), "name");
        let rows = array(&table, "/rows");
        assert_eq!(rows.len(), 10);
        assert!(!gs(&table, "/metadata/continue").is_empty());
        for row in rows {
            assert_eq!(array(row, "/cells").len(), 9);
            assert_eq!(row["object"]["kind"], "PartialObjectMetadata");
            assert_eq!(row["object"]["apiVersion"], "meta.k8s.io/v1");
            assert_eq!(row["cells"][0], row["object"]["metadata"]["name"]);
            assert!(!gs(row, "/object/metadata/uid").is_empty() && row["object"].get("spec").is_none());
        }

        let none = get(&client, "/api/v1/pods?limit=3&includeObject=None", TABLE).await;
        assert!(array(&none, "/rows").iter().all(|r| r.get("object").is_none() && r.get("cells").is_some()));
        let full = get(&client, "/api/v1/pods?limit=3&includeObject=Object", TABLE).await;
        assert!(array(&full, "/rows").iter().all(|r| r["object"]["kind"] == "Pod" && r["object"]["spec"].is_object()));

        // Pod statuses cover the interesting cases across the generated mix.
        let all = get(&client, "/api/v1/pods", TABLE).await;
        let statuses: BTreeSet<&str> = array(&all, "/rows").iter().map(|r| gs(r, "/cells/2")).collect();
        assert!(statuses.contains("Running") && statuses.contains("Completed"), "{statuses:?}");

        // Other built-ins and custom resources.
        let deployments = get(&client, "/apis/apps/v1/deployments", TABLE).await;
        let header: Vec<&str> = array(&deployments, "/columnDefinitions").iter().map(|c| gs(c, "/name")).collect();
        assert_eq!(header, ["Name", "Ready", "Up-to-date", "Available", "Age", "Containers", "Images", "Selector"]);
        let row = &deployments["rows"][0]["cells"];
        assert!(
            row[1].as_str().is_some_and(|s| s.contains('/'))
                && row[2].is_i64()
                && row[7].as_str().is_some_and(|s| s.contains('='))
        );

        let custom = get(&client, "/apis/demo.kuboid.dev/v1/clusterbackups", TABLE).await;
        let types: Vec<(&str, &str)> =
            array(&custom, "/columnDefinitions").iter().map(|c| (gs(c, "/name"), gs(c, "/type"))).collect();
        assert_eq!(
            types,
            [
                ("Name", "string"),
                ("Schedule", "string"),
                ("Phase", "string"),
                ("Last Backup", "date"),
                ("Size", "integer"),
                ("Age", "date")
            ]
        );
        let rows = array(&custom, "/rows");
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert!(parse_rfc3339(gs(row, "/cells/5")).is_some(), "date cells are raw timestamps");
            assert!(
                row["cells"][4].is_u64() || row["cells"][4].is_null(),
                "integer cells are numbers, null when unset"
            );
        }

        // Single object as Table, PartialObjectMetadata lists, and 406 for unknown media types.
        let name = gs(&table, "/rows/0/object/metadata/name");
        let ns = gs(&table, "/rows/0/object/metadata/namespace");
        let one = get(&client, &format!("/api/v1/namespaces/{ns}/pods/{name}"), TABLE).await;
        assert_eq!((one["kind"].as_str(), array(&one, "/rows").len()), (Some("Table"), 1));
        let partial =
            get(&client, "/api/v1/nodes", "application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1").await;
        assert_eq!(partial["kind"], "PartialObjectMetadataList");
        assert!(
            array(&partial, "/items").iter().all(|i| i.get("status").is_none() && !gs(i, "/metadata/name").is_empty())
        );
        let err = client.request_text(request("/api/v1/pods", "application/vnd.kubernetes.protobuf")).await;
        assert!(matches!(err, Err(kube::Error::Api(status)) if status.code == 406));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn table_accept_is_ignored_without_table_support() {
        let (_cluster, client) = start(MockConfig { table_support: false, ..MockConfig::small() });
        let list = get(&client, "/api/v1/pods?limit=2", TABLE).await;
        assert_eq!(list["kind"], "PodList");
        assert!(list["items"][0]["spec"].is_object());
        assert!(list["items"][0].get("kind").is_none(), "typed list items carry no kind");
        let custom = get(&client, "/apis/argoproj.io/v1alpha1/rollouts?limit=1", JSON).await;
        assert_eq!(custom["items"][0]["kind"], "Rollout", "custom resource items keep their kind");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watch_delivers_changes_in_order_and_resumes_without_gaps() {
        let (cluster, client) = start(MockConfig::small());
        let list = get(&client, "/api/v1/pods?limit=500", JSON).await;
        let list_rv = rv_of(&list);
        let mut events = open_watch(&client, &format!("/api/v1/pods?watch=true&resourceVersion={list_rv}"), JSON).await;

        let added = cluster.add_object(&pods(), test_pod("w1", json!({"app": "w"}))).expect("add");
        let modified = cluster
            .modify_object(&pods(), Some("default"), "w1", |p| p["status"]["phase"] = "Running".into())
            .expect("modify");
        // Changes to other types advance the global rv but must not show up here.
        cluster
            .delete_object(&TypeKey::new("", "v1", "configmaps"), Some("default"), "kube-root-ca.crt")
            .expect("delete configmap");
        let deleted = cluster.delete_object(&pods(), Some("default"), "w1").expect("delete");
        assert!(list_rv < added && added < modified && modified < deleted);

        for (ty, rv, phase) in
            [("ADDED", added, "Pending"), ("MODIFIED", modified, "Running"), ("DELETED", deleted, "Running")]
        {
            let event = next_event(&mut events).await.expect("event");
            assert_eq!(event["type"], ty);
            assert_eq!((gs(&event, "/object/kind"), gs(&event, "/object/metadata/name")), ("Pod", "w1"));
            assert_eq!(rv_of(&event["object"]), rv);
            assert_eq!(gs(&event, "/object/status/phase"), phase);
        }
        drop(events);

        // Changes made while disconnected are replayed exactly once from the last seen rv.
        let a = cluster.add_object(&pods(), test_pod("w2", json!({}))).expect("add");
        let b = cluster.add_object(&pods(), test_pod("w3", json!({}))).expect("add");
        let c = cluster.delete_object(&pods(), Some("default"), "w2").expect("delete");
        let mut events = open_watch(&client, &format!("/api/v1/pods?watch=1&resourceVersion={deleted}"), JSON).await;
        let d = cluster
            .modify_object(&pods(), Some("default"), "w3", |p| p["metadata"]["labels"] = json!({"x": "y"}))
            .expect("modify");
        let mut got = Vec::new();
        for _ in 0..4 {
            let event = next_event(&mut events).await.expect("event");
            got.push((
                gs(&event, "/type").to_owned(),
                gs(&event, "/object/metadata/name").to_owned(),
                rv_of(&event["object"]),
            ));
        }
        let expected = [("ADDED", "w2", a), ("ADDED", "w3", b), ("DELETED", "w2", c), ("MODIFIED", "w3", d)];
        assert_eq!(got, expected.map(|(ty, name, rv)| (ty.to_owned(), name.to_owned(), rv)));

        // A namespaced watch only sees its namespace; no re-list happened along the way.
        let mut scoped =
            open_watch(&client, &format!("/api/v1/namespaces/kube-system/pods?watch=true&resourceVersion={d}"), JSON)
                .await;
        cluster.add_object(&pods(), test_pod("elsewhere", json!({}))).expect("add");
        let mut pod = test_pod("here", json!({}));
        pod["metadata"]["namespace"] = "kube-system".into();
        cluster.add_object(&pods(), pod).expect("add");
        assert_eq!(gs(&next_event(&mut scoped).await.expect("event"), "/object/metadata/name"), "here");
        assert_eq!(cluster.list_count(&pods()), 1);
        assert_eq!(cluster.watch_count(&pods()), 3);
        assert_eq!(cluster.request_count("/api/v1/pods"), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watch_without_resource_version_starts_with_current_state() {
        let (cluster, client) = start(MockConfig::small());
        let mut events = open_watch(&client, "/api/v1/nodes?watch=true", JSON).await;
        let mut initial = Vec::new();
        for _ in 0..3 {
            let event = next_event(&mut events).await.expect("event");
            assert_eq!(event["type"], "ADDED");
            initial.push(gs(&event, "/object/metadata/name").to_owned());
        }
        assert_eq!(initial.iter().collect::<BTreeSet<_>>().len(), 3);
        cluster
            .modify_object(&TypeKey::new("", "v1", "nodes"), None, &initial[0], |n| {
                n["spec"]["unschedulable"] = true.into()
            })
            .expect("modify");
        let event = next_event(&mut events).await.expect("event");
        assert_eq!(
            (event["type"].as_str(), gs(&event, "/object/metadata/name")),
            (Some("MODIFIED"), initial[0].as_str())
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn table_watch_sends_one_row_tables_with_columns_only_once() {
        let (cluster, client) = start(MockConfig::small());
        let rv = cluster.resource_version();
        let mut events =
            open_watch(&client, &format!("/api/v1/pods?watch=true&resourceVersion={rv}&includeObject=Metadata"), TABLE)
                .await;
        let added = cluster.add_object(&pods(), test_pod("t1", json!({}))).expect("add");
        cluster
            .modify_object(&pods(), Some("default"), "t1", |p| p["status"]["phase"] = "Running".into())
            .expect("modify");
        cluster.delete_object(&pods(), Some("default"), "t1").expect("delete");

        let first = next_event(&mut events).await.expect("event");
        assert_eq!((first["type"].as_str(), first["object"]["kind"].as_str()), (Some("ADDED"), Some("Table")));
        assert_eq!(array(&first, "/object/columnDefinitions").len(), 9);
        assert_eq!(rv_of(&first["object"]), added);
        let row = &first["object"]["rows"][0];
        assert_eq!(array(&first, "/object/rows").len(), 1);
        assert_eq!((gs(row, "/cells/0"), gs(row, "/cells/1"), gs(row, "/cells/2")), ("t1", "0/1", "Pending"));
        assert_eq!(row["object"]["kind"], "PartialObjectMetadata");
        assert_eq!(rv_of(&row["object"]), added);

        for (ty, status) in [("MODIFIED", "Running"), ("DELETED", "Running")] {
            let event = next_event(&mut events).await.expect("event");
            assert_eq!(event["type"], ty);
            assert!(event["object"].get("columnDefinitions").is_none(), "columns only in the first event");
            assert_eq!(gs(&event, "/object/rows/0/cells/2"), status);
            assert_eq!(gs(&event, "/object/rows/0/object/metadata/name"), "t1");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bookmarks_and_clean_close_at_timeout() {
        let config = MockConfig { bookmark_interval: Duration::from_millis(100), ..MockConfig::small() };
        let (cluster, client) = start(config);
        let rv = cluster.resource_version();
        let path = format!("/api/v1/pods?watch=true&resourceVersion={rv}&allowWatchBookmarks=true&timeoutSeconds=1");
        let mut events = open_watch(&client, &path, JSON).await;

        // Another type changes: the pod watch's bookmark still advances to the global rv.
        let other = cluster
            .delete_object(&TypeKey::new("", "v1", "secrets"), Some("default"), "api-gateway-tls")
            .expect("delete secret");
        let bookmark = loop {
            let event = next_event(&mut events).await.expect("bookmark before close");
            assert_eq!(event["type"], "BOOKMARK");
            if rv_of(&event["object"]) >= other {
                break event;
            }
        };
        assert_eq!(
            bookmark["object"],
            json!({"kind": "Pod", "apiVersion": "v1", "metadata": {"resourceVersion": other.to_string()}})
        );

        // Events and bookmarks interleave in rv order, and the stream ends cleanly at the timeout.
        let added = cluster.add_object(&pods(), test_pod("b1", json!({}))).expect("add");
        let mut last = other;
        let mut saw_added = false;
        while let Some(event) = next_event(&mut events).await {
            let rv = rv_of(&event["object"]);
            assert!(rv >= last, "resourceVersions never go backwards");
            last = rv;
            saw_added |= event["type"] == "ADDED" && rv == added;
        }
        assert!(saw_added);
        assert_eq!(last, added, "the final bookmark carries the latest rv");

        // Resuming from a bookmark works even though this type's own events are older.
        let mut resumed =
            open_watch(&client, &format!("/api/v1/pods?watch=true&resourceVersion={last}&timeoutSeconds=1"), JSON)
                .await;
        assert!(next_event(&mut resumed).await.is_none(), "no bookmarks unless requested, no stale events");

        let mut table = open_watch(
            &client,
            &format!("/api/v1/pods?watch=true&resourceVersion={last}&allowWatchBookmarks=true"),
            TABLE,
        )
        .await;
        let bookmark = next_event(&mut table).await.expect("bookmark");
        assert_eq!(
            bookmark["object"],
            json!({"kind": "Table", "apiVersion": "meta.k8s.io/v1", "metadata": {"resourceVersion": last.to_string()}})
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expired_resource_versions_yield_410() {
        let (cluster, client) = start(MockConfig { watch_history: 3, ..MockConfig::small() });
        let start_rv = cluster.resource_version();

        // Within the retained window: fine. Beyond it: ERROR event, then the stream ends.
        for i in 0..3 {
            cluster.add_object(&pods(), test_pod(&format!("p{i}"), json!({}))).expect("add");
        }
        let mut ok = open_watch(&client, &format!("/api/v1/pods?watch=true&resourceVersion={start_rv}"), JSON).await;
        assert_eq!(next_event(&mut ok).await.expect("event")["type"], "ADDED");
        cluster.add_object(&pods(), test_pod("p3", json!({}))).expect("add");

        let mut stale =
            open_watch(&client, &format!("/api/v1/pods?watch=true&resourceVersion={start_rv}"), TABLE).await;
        let error = next_event(&mut stale).await.expect("error event");
        assert_eq!(error["type"], "ERROR");
        assert_eq!(
            (gs(&error, "/object/kind"), gi(&error, "/object/code"), gs(&error, "/object/reason")),
            ("Status", 410, "Expired")
        );
        assert!(gs(&error, "/object/message").starts_with("too old resource version"));
        assert!(next_event(&mut stale).await.is_none());

        // Explicit expiry invalidates even a fully caught-up resourceVersion.
        let current = cluster.resource_version();
        cluster.expire_resource_versions();
        let mut stale =
            open_watch(&client, &format!("/apis/apps/v1/deployments?watch=true&resourceVersion={current}"), JSON).await;
        assert_eq!(gi(&next_event(&mut stale).await.expect("error event"), "/object/code"), 410);
        let fresh = rv_of(&get(&client, "/apis/apps/v1/deployments?limit=1", JSON).await);
        let mut live = open_watch(
            &client,
            &format!("/apis/apps/v1/deployments?watch=true&resourceVersion={fresh}&timeoutSeconds=1"),
            JSON,
        )
        .await;
        assert!(next_event(&mut live).await.is_none(), "a re-list gives a usable resourceVersion");
        assert_eq!(get_err(&client, "/api/v1/pods?watch=true&resourceVersion=abc").await.code, 400);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn label_and_field_selectors() {
        let (cluster, client) = start(MockConfig::small());
        let all = get(&client, "/api/v1/pods", JSON).await;
        let app = gs(&all["items"][0], "/metadata/labels/app.kubernetes.io~1name").to_owned();
        let expected: Vec<String> = array(&all, "/items")
            .iter()
            .filter(|p| gs(p, "/metadata/labels/app.kubernetes.io~1name") == app)
            .map(|p| gs(p, "/metadata/name").to_owned())
            .collect();
        assert!(!expected.is_empty() && expected.len() < 48);

        let by_label =
            get(&client, &format!("/api/v1/pods?labelSelector=app.kubernetes.io%2Fname%3D{app}"), TABLE).await;
        let got: Vec<&str> = array(&by_label, "/rows").iter().map(|r| gs(r, "/object/metadata/name")).collect();
        assert_eq!(got, expected);
        let negated =
            get(&client, &format!("/api/v1/pods?labelSelector=app.kubernetes.io%2Fname!%3D{app},tier"), JSON).await;
        let others = array(&all, "/items")
            .iter()
            .filter(|p| {
                gs(p, "/metadata/labels/app.kubernetes.io~1name") != app && p.pointer("/metadata/labels/tier").is_some()
            })
            .count();
        assert!(others > 0);
        assert_eq!(array(&negated, "/items").len(), others);
        let paged =
            get(&client, &format!("/api/v1/pods?limit=1&labelSelector=app.kubernetes.io%2Fname%3D{app}"), JSON).await;
        assert!(paged["metadata"].get("remainingItemCount").is_none(), "omitted when a selector is used");

        let name = &expected[0];
        let by_name = get(&client, &format!("/api/v1/pods?fieldSelector=metadata.name%3D{name}"), JSON).await;
        assert!(
            !array(&by_name, "/items").is_empty()
                && array(&by_name, "/items").iter().all(|p| gs(p, "/metadata/name") == name)
        );
        let by_ns =
            get(&client, "/api/v1/pods?fieldSelector=metadata.namespace%3Dkube-public,status.phase!%3DRunning", JSON)
                .await;
        assert!(
            array(&by_ns, "/items")
                .iter()
                .all(|p| gs(p, "/metadata/namespace") == "kube-public" && gs(p, "/status/phase") != "Running")
        );

        // Events by involved object, the query the detail pane makes.
        let events = get(&client, "/api/v1/namespaces/default/events", JSON).await;
        let (uid, target) =
            (gs(&events["items"][0], "/involvedObject/uid"), gs(&events["items"][0], "/involvedObject/name"));
        let pod = cluster.object(&pods(), Some("default"), target).expect("involved pod exists");
        assert_eq!(gs(&pod, "/metadata/uid"), uid, "events reference real pod uids");
        let query = format!(
            "/api/v1/namespaces/default/events?fieldSelector=involvedObject.uid%3D{uid},involvedObject.kind%3DPod,involvedObject.name%3D{target}"
        );
        let filtered = get(&client, &query, TABLE).await;
        let rows = array(&filtered, "/rows");
        assert!(!rows.is_empty() && rows.iter().all(|r| gs(r, "/cells/3") == format!("pod/{target}")));

        assert_eq!(get_err(&client, "/api/v1/pods?fieldSelector=spec.bogus%3Dx").await.code, 400);
        assert_eq!(get_err(&client, "/api/v1/pods?labelSelector=env%20in%20(a,b)").await.code, 400);

        // Selector-filtered watches translate label transitions into ADDED / DELETED.
        let rv = cluster.resource_version();
        let mut events = open_watch(
            &client,
            &format!("/api/v1/pods?watch=true&resourceVersion={rv}&labelSelector=team%3Dblue"),
            JSON,
        )
        .await;
        cluster.add_object(&pods(), test_pod("s-red", json!({"team": "red"}))).expect("add");
        cluster.add_object(&pods(), test_pod("s-blue", json!({"team": "blue"}))).expect("add");
        cluster
            .modify_object(&pods(), Some("default"), "s-red", |p| p["metadata"]["labels"]["team"] = "blue".into())
            .expect("modify");
        cluster
            .modify_object(&pods(), Some("default"), "s-blue", |p| p["metadata"]["labels"]["team"] = "red".into())
            .expect("modify");
        cluster.delete_object(&pods(), Some("default"), "s-blue").expect("delete");
        cluster.delete_object(&pods(), Some("default"), "s-red").expect("delete");
        let mut got = Vec::new();
        for _ in 0..4 {
            let event = next_event(&mut events).await.expect("event");
            got.push((gs(&event, "/type").to_owned(), gs(&event, "/object/metadata/name").to_owned()));
        }
        let expected = [("ADDED", "s-blue"), ("ADDED", "s-red"), ("DELETED", "s-blue"), ("DELETED", "s-red")];
        assert_eq!(got, expected.map(|(ty, name)| (ty.to_owned(), name.to_owned())));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fault_injection_and_counters() {
        let (cluster, client) = start(MockConfig::small());
        let deployments = TypeKey::new("apps", "v1", "deployments");
        for (fault, code, reason) in [
            (Fault::Forbidden, 403, "Forbidden"),
            (Fault::ServerError, 500, "InternalError"),
            (Fault::Gone, 410, "Expired"),
            (Fault::Unauthorized, 401, "Unauthorized"),
        ] {
            cluster.fail_next_list(&deployments, fault).expect("known type");
            let status = get_err(&client, "/apis/apps/v1/namespaces/default/deployments").await;
            assert_eq!((status.code, status.reason.as_str()), (code, reason));
            assert_eq!(status.status, Some(kube::core::response::StatusSummary::Failure));
        }
        cluster.fail_next_list(&deployments, Fault::Forbidden).expect("known type");
        let forbidden = get_err(&client, "/apis/apps/v1/deployments").await;
        assert!(forbidden.message.starts_with("deployments.apps is forbidden: User"), "{}", forbidden.message);
        assert_eq!(
            get(&client, "/apis/apps/v1/deployments", JSON).await["kind"],
            "DeploymentList",
            "faults are one-shot"
        );
        assert_eq!(get(&client, "/api/v1/pods?limit=1", JSON).await["kind"], "PodList");
        assert_eq!(cluster.list_count(&deployments), 6);
        assert_eq!(cluster.request_count("/apis/apps/v1/deployments"), 2);
        assert!(cluster.fail_next_list(&TypeKey::new("x", "v1", "nopes"), Fault::Gone).is_err());

        cluster.fail_next_watch(&pods(), Fault::Forbidden).expect("known type");
        assert_eq!(get_err(&client, "/api/v1/pods?watch=true").await.code, 403);

        // Dropping watches truncates the stream: the client sees an error, not a clean end.
        let rv = cluster.resource_version();
        let mut events = open_watch(&client, &format!("/api/v1/pods?watch=true&resourceVersion={rv}"), JSON).await;
        cluster.add_object(&pods(), test_pod("f1", json!({}))).expect("add");
        assert_eq!(next_event(&mut events).await.expect("event")["type"], "ADDED");
        assert_eq!(cluster.active_watches(), 1);
        cluster.drop_watches();
        let end = tokio::time::timeout(Duration::from_secs(10), events.next()).await.expect("stream reacts");
        assert!(matches!(end, Some(Err(_))), "expected a broken stream, got {end:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(cluster.active_watches(), 0);

        cluster.set_response_delay(Duration::from_millis(150));
        let started = std::time::Instant::now();
        get(&client, "/version", JSON).await;
        assert!(started.elapsed() >= Duration::from_millis(150));
        cluster.set_response_delay(Duration::ZERO);

        cluster.fail_all_requests(Some(Fault::Unauthorized));
        assert_eq!(get_err(&client, "/api").await.code, 401);
        cluster.fail_all_requests(None);
        assert!(cluster.total_requests() > 10);
        cluster.reset_counters();
        assert_eq!((cluster.total_requests(), cluster.list_count(&deployments)), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn single_objects_and_error_statuses() {
        let (cluster, client) = start(MockConfig::small());
        let namespace = get(&client, "/api/v1/namespaces/kube-system", JSON).await;
        assert_eq!((gs(&namespace, "/kind"), gs(&namespace, "/status/phase")), ("Namespace", "Active"));
        let list = get(&client, "/apis/apps/v1/namespaces/default/replicasets", JSON).await;
        let name = gs(&list["items"][0], "/metadata/name");
        let rs = get(&client, &format!("/apis/apps/v1/namespaces/default/replicasets/{name}"), JSON).await;
        assert_eq!((gs(&rs, "/kind"), gs(&rs, "/apiVersion")), ("ReplicaSet", "apps/v1"));
        let owner = &rs["metadata"]["ownerReferences"][0];
        let deployment =
            get(&client, &format!("/apis/apps/v1/namespaces/default/deployments/{}", gs(owner, "/name")), JSON).await;
        assert_eq!(deployment["metadata"]["uid"], owner["uid"], "owner references resolve");
        let crd =
            get(&client, "/apis/apiextensions.k8s.io/v1/customresourcedefinitions/rollouts.argoproj.io", JSON).await;
        assert_eq!(gs(&crd, "/spec/versions/0/additionalPrinterColumns/0/jsonPath"), ".spec.replicas");

        let missing = get_err(&client, "/api/v1/namespaces/default/pods/nope").await;
        assert_eq!(
            (missing.code, missing.reason.as_str(), missing.message.as_str()),
            (404, "NotFound", "pods \"nope\" not found")
        );
        assert_eq!(missing.details.as_ref().map(|d| (d.name.as_str(), d.kind.as_str())), Some(("nope", "pods")));
        assert_eq!(get_err(&client, "/apis/apps/v1/widgets").await.code, 404);
        assert_eq!(get_err(&client, "/api/v1/namespaces/default/pods/x/log").await.code, 404);
        assert_eq!(get_err(&client, "/api/v1/namespaces/default/bindings").await.code, 405);

        let post = http::Request::post("/api/v1/namespaces/default/pods").body(b"{}".to_vec()).expect("valid request");
        let err = client.request_text(post).await;
        assert!(
            matches!(err, Err(kube::Error::Api(status)) if status.code == 405 && status.reason == "MethodNotAllowed")
        );

        // DELETE works (for the demo UI) and is visible to watchers and counters.
        let before = cluster.object_count(&TypeKey::new("apps", "v1", "replicasets"));
        let delete = http::Request::delete(format!("/apis/apps/v1/namespaces/default/replicasets/{name}"))
            .body(Vec::new())
            .expect("valid request");
        let deleted: Value = serde_json::from_str(&client.request_text(delete).await.expect("delete")).expect("JSON");
        assert_eq!(gs(&deleted, "/metadata/name"), name);
        assert_eq!(cluster.object_count(&TypeKey::new("apps", "v1", "replicasets")), before - 1);

        assert!(matches!(cluster.add_object(&pods(), json!({"metadata": {}})), Err(MockError::Invalid(_))));
        cluster.add_object(&pods(), test_pod("dup", json!({}))).expect("add");
        assert!(matches!(cluster.add_object(&pods(), test_pod("dup", json!({}))), Err(MockError::AlreadyExists(_))));
        assert!(matches!(cluster.delete_object(&pods(), None, "nope"), Err(MockError::NotFound(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn generation_is_deterministic_for_a_seed() {
        let config = MockConfig { base_time: Some(1_780_000_000), ..MockConfig::small() };
        let (_a, client_a) = start(config.clone());
        let (_b, client_b) = start(config.clone());
        let (_c, client_c) = start(MockConfig { seed: 2, ..config });
        for path in [
            "/api/v1/pods",
            "/api/v1/nodes",
            "/api/v1/events",
            "/apis/apps/v1/deployments",
            "/apis/argoproj.io/v1alpha1/rollouts",
        ] {
            let a = get(&client_a, path, JSON).await;
            assert_eq!(a, get(&client_b, path, JSON).await, "{path} differs between identical seeds");
            assert!(!array(&a, "/items").is_empty());
        }
        assert_ne!(get(&client_a, "/api/v1/pods", JSON).await, get(&client_c, "/api/v1/pods", JSON).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn generated_objects_parse_as_typed_kubernetes_objects() {
        use k8s_openapi::List;
        use k8s_openapi::api::{apps::v1 as apps, batch::v1 as batch, core::v1 as core};
        use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;

        let (_cluster, client) = start(MockConfig::small());
        async fn typed<T: k8s_openapi::ListableResource + serde::de::DeserializeOwned>(
            client: &Client,
            path: &str,
        ) -> usize {
            let list: List<T> = client.request(request(path, JSON)).await.unwrap_or_else(|e| panic!("{path}: {e}"));
            list.items.len()
        }
        assert_eq!(typed::<core::Namespace>(&client, "/api/v1/namespaces").await, 4);
        assert_eq!(typed::<core::Node>(&client, "/api/v1/nodes").await, 3);
        assert_eq!(typed::<core::Pod>(&client, "/api/v1/pods").await, 48);
        assert_eq!(typed::<core::Service>(&client, "/api/v1/services").await, 8);
        assert_eq!(typed::<core::ConfigMap>(&client, "/api/v1/configmaps").await, 8);
        assert_eq!(typed::<core::Secret>(&client, "/api/v1/secrets").await, 8);
        assert_eq!(typed::<core::PersistentVolumeClaim>(&client, "/api/v1/persistentvolumeclaims").await, 4);
        assert_eq!(typed::<core::Event>(&client, "/api/v1/events").await, 20);
        assert_eq!(typed::<apps::Deployment>(&client, "/apis/apps/v1/deployments").await, 8);
        assert_eq!(typed::<apps::ReplicaSet>(&client, "/apis/apps/v1/replicasets").await, 8);
        assert_eq!(typed::<apps::DaemonSet>(&client, "/apis/apps/v1/daemonsets").await, 4);
        assert_eq!(typed::<apps::StatefulSet>(&client, "/apis/apps/v1/statefulsets").await, 4);
        assert_eq!(typed::<batch::Job>(&client, "/apis/batch/v1/jobs").await, 4);
        assert_eq!(typed::<batch::CronJob>(&client, "/apis/batch/v1/cronjobs").await, 4);
        assert_eq!(
            typed::<CustomResourceDefinition>(&client, "/apis/apiextensions.k8s.io/v1/customresourcedefinitions").await,
            2
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn large_cluster_starts_fast_and_serves_cheap_pages() {
        let started = std::time::Instant::now();
        let (cluster, client) = start(MockConfig { churn_per_second: 0.0, ..MockConfig::large() });
        let startup = started.elapsed();
        assert!(startup < Duration::from_secs(1), "start-up took {startup:?}");
        assert_eq!(cluster.object_count(&pods()), 20_400);
        assert_eq!(cluster.object_count(&TypeKey::new("", "v1", "nodes")), 200);
        let total: usize =
            KINDS.iter().map(|d| cluster.object_count(&TypeKey::new(d.group, d.version, d.plural))).sum();
        assert!(total > 40_000, "{total} objects");

        // Unique names: nothing was overwritten during generation.
        let expected = 300 * 68;
        let mut seen = BTreeSet::new();
        let mut path = "/api/v1/pods?limit=500".to_owned();
        let mut statuses = BTreeSet::new();
        loop {
            let page = get(&client, &path, TABLE).await;
            for row in array(&page, "/rows") {
                seen.insert(gs(row, "/object/metadata/uid").to_owned());
                statuses.insert(gs(row, "/cells/2").to_owned());
            }
            match gs(&page, "/metadata/continue") {
                "" => break,
                token => path = format!("/api/v1/pods?limit=500&continue={token}"),
            }
        }
        assert_eq!(seen.len(), expected, "every pod has a distinct uid");
        for status in
            ["Running", "Pending", "CrashLoopBackOff", "Completed", "Terminating", "ImagePullBackOff", "Error"]
        {
            assert!(statuses.contains(status), "missing {status} in {statuses:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn churn_emits_ordered_events() {
        let (cluster, client) = start(MockConfig { churn_per_second: 400.0, ..MockConfig::small() });
        let rv = cluster.resource_version();
        let mut events = open_watch(&client, &format!("/api/v1/pods?watch=true&resourceVersion={rv}"), JSON).await;
        let (mut last, mut types) = (rv, BTreeSet::new());
        for _ in 0..60 {
            let event = next_event(&mut events).await.expect("churn event");
            let rv = rv_of(&event["object"]);
            assert!(rv > last, "strictly increasing resourceVersions");
            last = rv;
            types.insert(gs(&event, "/type").to_owned());
        }
        assert!(types.contains("MODIFIED"), "{types:?}");
        assert!(cluster.resource_version() > rv + 60);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_lists_and_connects_demo_clusters() {
        let provider = MockProvider::new(Handle::current());
        assert_eq!((provider.id(), provider.name()), ("demo", "Demo"));
        assert!(matches!(provider.status().await.state, ProviderState::Ready { .. }));
        let entries = provider.list().await.expect("list");
        assert_eq!(entries.iter().map(|e| &*e.id).collect::<Vec<_>>(), ["demo-small", "demo-large", "demo-churn"]);

        let connection = provider.connect(&entries[0], &ConnectRequest::default()).await.expect("connect");
        assert_eq!(connection.default_namespace.as_deref(), Some("default"));
        let client = Client::try_from(connection.config.clone()).expect("client");
        assert_eq!(client.apiserver_version().await.expect("version").git_version, "v1.35.0");

        connection.cleanup.as_ref().expect("cleanup").cleanup().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let fresh = Client::try_from(connection.config.clone()).expect("client");
        assert!(fresh.apiserver_version().await.is_err(), "the server stops when the connection is cleaned up");
    }
}
