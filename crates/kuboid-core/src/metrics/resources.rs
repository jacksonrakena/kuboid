//! Requests and limits: what usage is measured against.
//!
//! Table rows carry no resources, so the budgets of pods come from their specs: read from the
//! object a page already holds ([`pod_budget`]), or fetched for the rows on screen and kept in
//! a small cache ([`BudgetCache`], driven by the store and the poller).

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde::de::{Deserializer, Error as DeError, Visitor};
use smallvec::SmallVec;

use super::quantity::{parse_cpu, parse_memory};
use super::{MAX_BUDGETS, PodKey, PodSamples, Resource, Usage};
use crate::dashboard::Tone;
use crate::types::{ApiError, ApiErrorKind};

/// How long a cached pod budget is trusted (in-place resize can change it).
pub(crate) const BUDGET_TTL: Duration = Duration::from_secs(600);
/// Single pod GETs in flight at most.
pub(crate) const BUDGET_CONCURRENCY: usize = 8;
/// Single pod GETs per second at most.
pub(crate) const BUDGET_RATE: f64 = 64.0;
/// Pods waiting for a GET at most; older requests give way to newer ones (the rows on screen).
pub(crate) const BUDGET_QUEUE: usize = 512;
/// A selector's pod list is not fetched again sooner than this.
pub(crate) const LIST_MIN_AGE: Duration = Duration::from_secs(15);

/// Requests and limits of one container, or summed over a pod or a set of pods. `None`: not
/// set anywhere in the sum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Budget {
    pub cpu_request: Option<u64>,
    pub cpu_limit: Option<u64>,
    pub memory_request: Option<u64>,
    pub memory_limit: Option<u64>,
}

impl Budget {
    pub fn request(&self, resource: Resource) -> Option<u64> {
        match resource {
            Resource::Cpu => self.cpu_request,
            Resource::Memory => self.memory_request,
        }
    }

    pub fn limit(&self, resource: Resource) -> Option<u64> {
        match resource {
            Resource::Cpu => self.cpu_limit,
            Resource::Memory => self.memory_limit,
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Budget::default()
    }

    /// Adds `other`: the sum of what is set.
    pub fn add(&mut self, other: &Budget) {
        let sum = |a: &mut Option<u64>, b: Option<u64>| {
            if let Some(b) = b {
                *a = Some(a.unwrap_or(0).saturating_add(b));
            }
        };
        sum(&mut self.cpu_request, other.cpu_request);
        sum(&mut self.cpu_limit, other.cpu_limit);
        sum(&mut self.memory_request, other.memory_request);
        sum(&mut self.memory_limit, other.memory_limit);
    }
}

/// The budget of a pod: its containers and their sum. Sidecars (init containers with
/// `restartPolicy: Always`) count; one-shot init containers do not.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodBudget {
    pub total: Budget,
    pub containers: SmallVec<[(Arc<str>, Budget); 2]>,
}

impl PodBudget {
    pub fn container(&self, name: &str) -> Option<&Budget> {
        self.containers.iter().find(|(container, _)| &**container == name).map(|(_, budget)| budget)
    }
}

/// What a node offers: `status.allocatable` and `status.capacity`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeBudget {
    pub allocatable: Usage,
    pub capacity: Usage,
}

/// What a percentage is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basis {
    Request,
    Limit,
    Allocatable,
}

// -- pod specs -----------------------------------------------------------------------------------

/// A quantity as the API server writes it (a string) or as YAML authors do (a number).
#[derive(Default)]
struct RawQuantity(Option<String>);

impl<'de> Deserialize<'de> for RawQuantity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RawVisitor;
        impl Visitor<'_> for RawVisitor {
            type Value = RawQuantity;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a quantity")
            }
            fn visit_str<E: DeError>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawQuantity(Some(v.to_owned())))
            }
            fn visit_u64<E: DeError>(self, v: u64) -> Result<Self::Value, E> {
                Ok(RawQuantity(Some(v.to_string())))
            }
            fn visit_i64<E: DeError>(self, v: i64) -> Result<Self::Value, E> {
                Ok(RawQuantity(Some(v.to_string())))
            }
            fn visit_f64<E: DeError>(self, v: f64) -> Result<Self::Value, E> {
                Ok(RawQuantity(Some(v.to_string())))
            }
            fn visit_bool<E: DeError>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawQuantity(None))
            }
            fn visit_unit<E: DeError>(self) -> Result<Self::Value, E> {
                Ok(RawQuantity(None))
            }
            fn visit_none<E: DeError>(self) -> Result<Self::Value, E> {
                Ok(RawQuantity(None))
            }
        }
        deserializer.deserialize_any(RawVisitor)
    }
}

fn null_as_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize, Default)]
struct AmountsWire {
    #[serde(default)]
    cpu: RawQuantity,
    #[serde(default)]
    memory: RawQuantity,
}

#[derive(Deserialize, Default)]
struct ResourcesWire {
    #[serde(default, deserialize_with = "null_as_default")]
    requests: AmountsWire,
    #[serde(default, deserialize_with = "null_as_default")]
    limits: AmountsWire,
}

impl ResourcesWire {
    fn budget(&self) -> Budget {
        let cpu = |q: &RawQuantity| q.0.as_deref().and_then(parse_cpu);
        let memory = |q: &RawQuantity| q.0.as_deref().and_then(parse_memory);
        Budget {
            cpu_request: cpu(&self.requests.cpu),
            cpu_limit: cpu(&self.limits.cpu),
            memory_request: memory(&self.requests.memory),
            memory_limit: memory(&self.limits.memory),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContainerWire {
    #[serde(default, deserialize_with = "null_as_default")]
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    resources: ResourcesWire,
    /// Init containers only: `Always` makes it a sidecar.
    #[serde(default, deserialize_with = "null_as_default")]
    restart_policy: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SpecWire {
    #[serde(default, deserialize_with = "null_as_default")]
    containers: Vec<ContainerWire>,
    #[serde(default, deserialize_with = "null_as_default")]
    init_containers: Vec<ContainerWire>,
}

impl SpecWire {
    fn budget(&self) -> PodBudget {
        let mut budget = PodBudget::default();
        let sidecars = self.init_containers.iter().filter(|container| container.restart_policy == "Always");
        for container in sidecars.chain(&self.containers) {
            let own = container.resources.budget();
            budget.total.add(&own);
            budget.containers.push((container.name.as_str().into(), own));
        }
        budget
    }
}

/// The budget of a pod from its `spec` (the value of the `spec` field, not the whole pod).
/// A container without a request has none; the pod's total is the sum of what is set.
/// Anything that is not a pod spec gives an empty budget.
pub fn pod_budget(pod_spec: &serde_json::Value) -> PodBudget {
    SpecWire::deserialize(pod_spec).map(|spec| spec.budget()).unwrap_or_default()
}

#[derive(Deserialize, Default)]
struct PodMetaWire {
    #[serde(default, deserialize_with = "null_as_default")]
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    namespace: String,
}

#[derive(Deserialize)]
struct PodWire {
    #[serde(default, deserialize_with = "null_as_default")]
    metadata: PodMetaWire,
    #[serde(default, deserialize_with = "null_as_default")]
    spec: SpecWire,
}

#[derive(Deserialize, Default)]
struct ListMetaWire {
    #[serde(default, rename = "continue", deserialize_with = "null_as_default")]
    continue_token: String,
}

#[derive(Deserialize)]
struct PodListWire {
    #[serde(default, deserialize_with = "null_as_default")]
    metadata: ListMetaWire,
    #[serde(default, deserialize_with = "null_as_default")]
    items: Vec<PodWire>,
}

fn decode_error(error: serde_json::Error) -> ApiError {
    ApiError::new(ApiErrorKind::Decode, None, format!("unexpected pod response: {error}"))
}

/// The budget of one pod from the body of `GET .../pods/{name}`; only names and resources are
/// read.
pub(crate) fn decode_pod_spec(body: &[u8]) -> Result<PodBudget, ApiError> {
    let pod: PodWire = serde_json::from_slice(body).map_err(decode_error)?;
    Ok(pod.spec.budget())
}

/// The budgets of a pod list, and whether the server had more than it sent (`continue`).
pub(crate) fn decode_pod_spec_list(body: &[u8]) -> Result<(Vec<(PodKey, PodBudget)>, bool), ApiError> {
    let list: PodListWire = serde_json::from_slice(body).map_err(decode_error)?;
    let more = !list.metadata.continue_token.is_empty();
    let budgets = list
        .items
        .into_iter()
        .filter(|pod| !pod.metadata.name.is_empty())
        .map(|pod| (PodKey::new(pod.metadata.namespace.as_str(), pod.metadata.name.as_str()), pod.spec.budget()))
        .collect();
    Ok((budgets, more))
}

/// Allocatable and capacity of a node object; `None` when it reports neither CPU nor memory
/// as allocatable.
pub fn node_budget(node: &serde_json::Value) -> Option<NodeBudget> {
    let read = |field: &str| {
        let amounts = node.get("status")?.get(field)?;
        let text = |key: &str| match amounts.get(key)? {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        };
        let cpu = text("cpu").as_deref().and_then(parse_cpu);
        let memory = text("memory").as_deref().and_then(parse_memory);
        (cpu.is_some() || memory.is_some())
            .then(|| Usage { cpu_nanos: cpu.unwrap_or(0), memory_bytes: memory.unwrap_or(0) })
    };
    let allocatable = read("allocatable")?;
    Some(NodeBudget { allocatable, capacity: read("capacity").unwrap_or(allocatable) })
}

// -- percentages and tones -----------------------------------------------------------------------

/// Usage against the request, else against the limit; `None` when neither is set (or is zero).
/// The fraction is not clamped: 1.4 is 140% of the request.
pub fn fraction(usage: u64, request: Option<u64>, limit: Option<u64>) -> Option<(f32, Basis)> {
    let of = |budget: u64| (usage as f64 / budget as f64) as f32;
    match (request.filter(|r| *r > 0), limit.filter(|l| *l > 0)) {
        (Some(request), _) => Some((of(request), Basis::Request)),
        (None, Some(limit)) => Some((of(limit), Basis::Limit)),
        (None, None) => None,
    }
}

fn at_least(usage: u64, budget: u64, percent: u64) -> bool {
    u128::from(usage) * 100 >= u128::from(budget) * u128::from(percent)
}

/// How worrying a usage is. Memory at or above 90% of its limit is bad (the container is
/// about to be killed), at or above 75% warn. CPU at or above 90% of its limit is warn (it
/// is being throttled). Usage above a request is not a problem by itself.
pub fn tone(resource: Resource, usage: u64, budget: &Budget) -> Tone {
    let Some(limit) = budget.limit(resource).filter(|limit| *limit > 0) else { return Tone::Neutral };
    match resource {
        Resource::Memory if at_least(usage, limit, 90) => Tone::Bad,
        Resource::Memory if at_least(usage, limit, 75) => Tone::Warn,
        Resource::Cpu if at_least(usage, limit, 90) => Tone::Warn,
        _ => Tone::Neutral,
    }
}

/// A node: at or above 90% of allocatable is bad, at or above 75% warn.
pub fn node_tone(usage: u64, allocatable: u64) -> Tone {
    if allocatable == 0 {
        Tone::Neutral
    } else if at_least(usage, allocatable, 90) {
        Tone::Bad
    } else if at_least(usage, allocatable, 75) {
        Tone::Warn
    } else {
        Tone::Neutral
    }
}

/// The sum over some pods of one snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rollup {
    pub usage: Usage,
    /// Pods that had a sample.
    pub reporting: usize,
    /// Pods that had none (not running, too young, or not scraped).
    pub missing: usize,
}

/// Sums the samples of `pods` (`(namespace, name)` pairs).
pub fn rollup<'a>(samples: &PodSamples, pods: impl IntoIterator<Item = (&'a str, &'a str)>) -> Rollup {
    let mut out = Rollup::default();
    for (namespace, name) in pods {
        match samples.get(namespace, name) {
            Some(sample) => {
                out.usage.add(sample.usage);
                out.reporting += 1;
            }
            None => out.missing += 1,
        }
    }
    out
}

// -- the pod-spec cache --------------------------------------------------------------------------

/// One selector's pod list, as last fetched.
pub(crate) struct ListEntry {
    pub(crate) fetched: Option<Instant>,
    pub(crate) in_flight: bool,
    /// More pods matched than a rollup shows budgets for.
    pub(crate) too_many: bool,
}

/// `(namespace, label selector)` of a pod list.
pub(crate) type ListKey = (Option<Arc<str>>, Arc<str>);

/// Budgets of pods by key, with what is waiting to be fetched. All timing is passed in, so the
/// rules are testable without a clock.
pub(crate) struct BudgetCache {
    entries: FxHashMap<PodKey, (PodBudget, Instant)>,
    queue: VecDeque<PodKey>,
    /// Queued or in flight.
    pending: FxHashSet<PodKey>,
    pub(crate) in_flight: usize,
    lists: FxHashMap<ListKey, ListEntry>,
    list_queue: VecDeque<ListKey>,
    /// The cluster refused a pod read: nothing more is asked until `refresh`.
    pub(crate) forbidden: bool,
    tokens: f64,
    refilled: Option<Instant>,
    pub(crate) requests: u64,
}

impl Default for BudgetCache {
    fn default() -> Self {
        Self {
            entries: FxHashMap::default(),
            queue: VecDeque::new(),
            pending: FxHashSet::default(),
            in_flight: 0,
            lists: FxHashMap::default(),
            list_queue: VecDeque::new(),
            forbidden: false,
            tokens: BUDGET_CONCURRENCY as f64,
            refilled: None,
            requests: 0,
        }
    }
}

impl BudgetCache {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn get(&self, key: &PodKey, now: Instant) -> Option<&PodBudget> {
        self.entries
            .get(key)
            .filter(|(_, at)| now.saturating_duration_since(*at) < BUDGET_TTL)
            .map(|(budget, _)| budget)
    }

    /// Queues the pods whose budget is not known (or has expired). Returns whether anything
    /// was queued.
    pub(crate) fn want(&mut self, pods: &[PodKey], now: Instant) -> bool {
        if self.forbidden {
            return false;
        }
        let mut queued = false;
        for key in pods {
            if self.get(key, now).is_some() || self.pending.contains(key) {
                continue;
            }
            if self.queue.len() >= BUDGET_QUEUE
                && let Some(dropped) = self.queue.pop_front()
            {
                self.pending.remove(&dropped);
            }
            self.pending.insert(key.clone());
            self.queue.push_back(key.clone());
            queued = true;
        }
        queued
    }

    /// Queues one list of the pods a selector matches, unless it was fetched recently.
    pub(crate) fn want_list(&mut self, key: ListKey, now: Instant) -> bool {
        if self.forbidden {
            return false;
        }
        let entry =
            self.lists.entry(key.clone()).or_insert(ListEntry { fetched: None, in_flight: false, too_many: false });
        let recent = entry.fetched.is_some_and(|at| now.saturating_duration_since(at) < LIST_MIN_AGE);
        if entry.in_flight || recent || self.list_queue.contains(&key) {
            return false;
        }
        self.list_queue.push_back(key);
        true
    }

    /// Whether the selector's list matched more pods than budgets are shown for.
    pub(crate) fn too_many(&self, key: &ListKey) -> bool {
        self.lists.get(key).is_some_and(|entry| entry.too_many)
    }

    /// What may be sent now, and when to look again if something had to wait for the rate.
    pub(crate) fn take(&mut self, now: Instant) -> (Vec<PodKey>, Vec<ListKey>, Option<Instant>) {
        let elapsed = self.refilled.map_or(0.0, |at| now.saturating_duration_since(at).as_secs_f64());
        self.tokens = (self.tokens + elapsed * BUDGET_RATE).min(BUDGET_RATE);
        self.refilled = Some(now);
        let mut pods = Vec::new();
        while self.in_flight < BUDGET_CONCURRENCY && self.tokens >= 1.0 {
            let Some(key) = self.queue.pop_front() else { break };
            self.tokens -= 1.0;
            self.in_flight += 1;
            self.requests += 1;
            pods.push(key);
        }
        let again = (!self.queue.is_empty() && self.in_flight < BUDGET_CONCURRENCY && self.tokens < 1.0)
            .then(|| now + Duration::from_secs_f64((1.0 - self.tokens) / BUDGET_RATE));
        let lists: Vec<ListKey> = self.list_queue.drain(..).collect();
        for key in &lists {
            if let Some(entry) = self.lists.get_mut(key) {
                entry.in_flight = true;
            }
            self.requests += 1;
        }
        (pods, lists, again)
    }

    fn insert(&mut self, key: PodKey, budget: PodBudget, now: Instant) {
        if self.entries.len() >= MAX_BUDGETS && !self.entries.contains_key(&key) {
            self.entries.retain(|_, (_, at)| now.saturating_duration_since(*at) < BUDGET_TTL);
            if self.entries.len() >= MAX_BUDGETS
                && let Some(oldest) = self.entries.iter().min_by_key(|(_, (_, at))| *at).map(|(key, _)| key.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (budget, now));
    }

    /// The answer to one pod GET. Returns whether a budget became known.
    pub(crate) fn fetched(&mut self, key: PodKey, result: Result<PodBudget, ApiError>, now: Instant) -> bool {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.pending.remove(&key);
        match result {
            Ok(budget) => {
                self.insert(key, budget, now);
                true
            }
            Err(error) => {
                self.refused(&error);
                false
            }
        }
    }

    /// The answer to one pod list. Returns whether budgets became known.
    pub(crate) fn listed(
        &mut self,
        key: &ListKey,
        result: Result<(Vec<(PodKey, PodBudget)>, bool), ApiError>,
        now: Instant,
    ) -> bool {
        let (too_many, budgets) = match result {
            Ok((budgets, more)) => (more, if more { Vec::new() } else { budgets }),
            Err(error) => {
                self.refused(&error);
                (false, Vec::new())
            }
        };
        if let Some(entry) = self.lists.get_mut(key) {
            entry.in_flight = false;
            entry.fetched = Some(now);
            entry.too_many = too_many;
        }
        let known = !budgets.is_empty();
        for (pod, budget) in budgets {
            self.insert(pod, budget, now);
        }
        known || too_many
    }

    fn refused(&mut self, error: &ApiError) {
        if error.kind == ApiErrorKind::Forbidden {
            self.forbidden = true;
            for key in self.queue.drain(..) {
                self.pending.remove(&key);
            }
            self.list_queue.clear();
        }
    }

    /// Forgets a refusal and what was waiting (after a discovery refresh).
    pub(crate) fn reset(&mut self) {
        self.forbidden = false;
        self.lists.retain(|_, entry| entry.in_flight);
        for entry in self.lists.values_mut() {
            entry.fetched = None;
        }
    }

    pub(crate) fn expire(&mut self, now: Instant) {
        if self.entries.len() > MAX_BUDGETS / 2 {
            self.entries.retain(|_, (_, at)| now.saturating_duration_since(*at) < BUDGET_TTL);
        }
        self.lists.retain(|_, entry| {
            entry.in_flight || entry.fetched.is_none_or(|at| now.saturating_duration_since(at) < BUDGET_TTL)
        });
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::metrics::PodSample;

    const MI: u64 = 1 << 20;

    #[test]
    fn pod_budgets_count_sidecars_and_ignore_one_shot_init_containers() {
        let spec = json!({
            "initContainers": [
                {"name": "migrate", "resources": {"requests": {"cpu": "2", "memory": "4Gi"}}},
                {"name": "proxy", "restartPolicy": "Always",
                 "resources": {"requests": {"cpu": "50m", "memory": "64Mi"}, "limits": {"memory": "128Mi"}}},
            ],
            "containers": [
                {"name": "api", "resources": {"requests": {"cpu": "250m", "memory": "256Mi"}, "limits": {"memory": "512Mi"}}},
                {"name": "no-resources"},
                {"name": "only-limit", "resources": {"limits": {"cpu": 1}}},
                {"name": "nulls", "resources": {"requests": null, "limits": {"cpu": null}}},
            ],
        });
        let budget = pod_budget(&spec);
        let names: Vec<&str> = budget.containers.iter().map(|(name, _)| &**name).collect();
        assert_eq!(names, ["proxy", "api", "no-resources", "only-limit", "nulls"], "sidecars first, no one-shot init");
        assert_eq!(
            budget.total,
            Budget {
                cpu_request: Some(300_000_000),
                cpu_limit: Some(1_000_000_000),
                memory_request: Some(320 * MI),
                memory_limit: Some(640 * MI),
            },
            "the total is the sum of what is set"
        );
        assert_eq!(budget.container("no-resources"), Some(&Budget::default()));
        assert_eq!(budget.container("api").and_then(|b| b.memory_limit), Some(512 * MI));
        assert_eq!(budget.container("migrate"), None);

        assert_eq!(pod_budget(&json!({})), PodBudget::default());
        assert_eq!(pod_budget(&json!({"containers": null})), PodBudget::default());
        assert_eq!(pod_budget(&json!("nonsense")), PodBudget::default());
        assert!(pod_budget(&json!({"containers": [{"name": "c"}]})).total.is_empty());
    }

    #[test]
    fn pod_specs_decode_from_bodies() {
        let pod = br#"{"kind":"Pod","metadata":{"name":"p","namespace":"ns","labels":{"a":"b"}},
            "spec":{"nodeName":"n","containers":[{"name":"c","image":"i","resources":{"requests":{"cpu":"100m"}}}]},
            "status":{"phase":"Running"}}"#;
        assert_eq!(decode_pod_spec(pod).expect("decodes").total.cpu_request, Some(100_000_000));
        assert_eq!(decode_pod_spec(b"{}").expect("decodes"), PodBudget::default());
        assert_eq!(decode_pod_spec(b"nope").expect_err("not JSON").kind, ApiErrorKind::Decode);

        let list = br#"{"metadata":{"resourceVersion":"1"},"items":[
            {"metadata":{"name":"a","namespace":"ns"},"spec":{"containers":[{"name":"c","resources":{"limits":{"memory":"1Gi"}}}]}},
            {"metadata":{"namespace":"ns"},"spec":{}},
            {"metadata":{"name":"b","namespace":"ns"}}]}"#;
        let (budgets, more) = decode_pod_spec_list(list).expect("decodes");
        assert!(!more);
        assert_eq!(budgets.len(), 2);
        assert_eq!(budgets[0].0, PodKey::new("ns", "a"));
        assert_eq!(budgets[0].1.total.memory_limit, Some(1 << 30));
        let (_, more) = decode_pod_spec_list(br#"{"metadata":{"continue":"abc"},"items":[]}"#).expect("decodes");
        assert!(more);
    }

    #[test]
    fn node_budgets() {
        let node = json!({"status": {
            "capacity": {"cpu": "16", "memory": "64291740Ki", "pods": "110"},
            "allocatable": {"cpu": "15890m", "memory": "63000000Ki"},
        }});
        let budget = node_budget(&node).expect("a node");
        assert_eq!(budget.allocatable, Usage { cpu_nanos: 15_890_000_000, memory_bytes: 63_000_000 * 1024 });
        assert_eq!(budget.capacity, Usage { cpu_nanos: 16_000_000_000, memory_bytes: 64_291_740 * 1024 });
        let only = json!({"status": {"allocatable": {"cpu": 4}}});
        let budget = node_budget(&only).expect("allocatable alone");
        assert_eq!((budget.allocatable.cpu_nanos, budget.capacity), (4_000_000_000, budget.allocatable));
        assert_eq!(node_budget(&json!({"status": {"capacity": {"cpu": "4"}}})), None);
        assert_eq!(node_budget(&json!({"status": {"allocatable": {"pods": "110"}}})), None);
        assert_eq!(node_budget(&json!({})), None);
    }

    #[test]
    fn fractions_prefer_the_request() {
        assert_eq!(fraction(50, Some(100), Some(400)), Some((0.5, Basis::Request)));
        assert_eq!(fraction(140, Some(100), None), Some((1.4, Basis::Request)));
        assert_eq!(fraction(100, None, Some(400)), Some((0.25, Basis::Limit)));
        assert_eq!(fraction(100, Some(0), Some(400)), Some((0.25, Basis::Limit)), "a zero request is no request");
        assert_eq!(fraction(100, None, None), None);
        assert_eq!(fraction(100, Some(0), Some(0)), None);
        assert_eq!(fraction(0, Some(100), None), Some((0.0, Basis::Request)));
    }

    #[test]
    fn tone_thresholds() {
        let limited = Budget {
            cpu_request: Some(100),
            cpu_limit: Some(1000),
            memory_request: Some(100),
            memory_limit: Some(1000),
        };
        let memory = |usage| tone(Resource::Memory, usage, &limited);
        assert_eq!((memory(749), memory(750), memory(899), memory(900), memory(5000)), {
            (Tone::Neutral, Tone::Warn, Tone::Warn, Tone::Bad, Tone::Bad)
        });
        let cpu = |usage| tone(Resource::Cpu, usage, &limited);
        assert_eq!((cpu(500), cpu(899), cpu(900), cpu(2000)), (Tone::Neutral, Tone::Neutral, Tone::Warn, Tone::Warn));
        // Above a request is not a problem by itself.
        let requested = Budget { cpu_request: Some(100), memory_request: Some(100), ..Budget::default() };
        assert_eq!(tone(Resource::Cpu, 10_000, &requested), Tone::Neutral);
        assert_eq!(tone(Resource::Memory, 10_000, &requested), Tone::Neutral);
        assert_eq!(
            tone(Resource::Memory, u64::MAX, &Budget { memory_limit: Some(u64::MAX), ..Budget::default() }),
            Tone::Bad
        );

        assert_eq!(
            (node_tone(74, 100), node_tone(75, 100), node_tone(89, 100), node_tone(90, 100), node_tone(5, 0)),
            (Tone::Neutral, Tone::Warn, Tone::Warn, Tone::Bad, Tone::Neutral)
        );
    }

    fn samples(pods: &[(&str, &str, u64, u64)]) -> PodSamples {
        let mut out = PodSamples::default();
        for (namespace, name, cpu, memory) in pods {
            let sample = PodSample {
                usage: Usage { cpu_nanos: *cpu, memory_bytes: *memory },
                containers: SmallVec::new(),
                at: 1,
                window_ms: 0,
            };
            out.by_namespace.entry((*namespace).into()).or_default().insert((*name).into(), sample);
            out.len += 1;
        }
        out
    }

    #[test]
    fn rollups_count_missing_pods() {
        let samples = samples(&[("a", "one", 100, 1000), ("a", "two", 50, 500), ("b", "one", 7, 70)]);
        let all = rollup(&samples, [("a", "one"), ("a", "two"), ("a", "three"), ("c", "one")]);
        assert_eq!(all, Rollup { usage: Usage { cpu_nanos: 150, memory_bytes: 1500 }, reporting: 2, missing: 2 });
        assert_eq!(rollup(&samples, []), Rollup::default());
        assert_eq!(rollup(&samples, [("b", "one")]).usage.cpu_nanos, 7);
    }

    #[test]
    fn the_cache_is_bounded_rate_limited_and_deduplicated() {
        let start = Instant::now();
        let mut cache = BudgetCache::default();
        let keys: Vec<PodKey> = (0..40).map(|i| PodKey::new("ns", format!("pod-{i}"))).collect();
        assert!(cache.want(&keys, start));
        assert!(!cache.want(&keys, start), "already queued");

        // Eight at a time, whatever the rate allows.
        let (first, lists, again) = cache.take(start);
        assert_eq!((first.len(), lists.len(), again), (BUDGET_CONCURRENCY, 0, None));
        let (none, _, _) = cache.take(start);
        assert!(none.is_empty(), "eight are in flight");
        for key in &first {
            assert!(cache.fetched(key.clone(), Ok(PodBudget::default()), start));
        }
        // The bucket is empty now: the next ones wait for the rate.
        let (none, _, again) = cache.take(start);
        assert!(none.is_empty());
        let again = again.expect("a time to look again");
        assert!(again > start && again <= start + Duration::from_millis(20), "{:?}", again - start);
        let later = start + Duration::from_millis(125);
        let (next, _, _) = cache.take(later);
        assert_eq!(next.len(), 8, "64 per second is 8 per 125 ms");

        assert!(cache.get(&keys[0], later).is_some());
        assert!(cache.get(&keys[0], start + BUDGET_TTL + Duration::from_secs(1)).is_none(), "entries expire");
        assert!(!cache.want(&keys[..8], later), "known budgets are not asked for again");
        assert!(cache.want(&keys[..1], start + BUDGET_TTL + Duration::from_secs(1)), "expired ones are");

        // A 404 is dropped and can be asked for again; a 403 stops everything.
        let gone = ApiError::new(ApiErrorKind::NotFound, Some(404), "gone");
        assert!(!cache.fetched(next[0].clone(), Err(gone), later));
        assert!(!cache.forbidden);
        assert!(cache.want(&next[..1], later));
        let refused = ApiError::new(ApiErrorKind::Forbidden, Some(403), "no");
        assert!(!cache.fetched(next[1].clone(), Err(refused), later));
        assert!(cache.forbidden);
        assert!(!cache.want(&[PodKey::new("ns", "new")], later));
        cache.reset();
        assert!(cache.want(&[PodKey::new("ns", "new")], later));
    }

    #[test]
    fn the_queue_keeps_the_newest_requests_and_the_cache_its_cap() {
        let now = Instant::now();
        let mut cache = BudgetCache::default();
        let keys: Vec<PodKey> = (0..BUDGET_QUEUE + 10).map(|i| PodKey::new("ns", format!("pod-{i}"))).collect();
        cache.want(&keys, now);
        assert_eq!(cache.queue.len(), BUDGET_QUEUE);
        assert_eq!(cache.queue.front(), Some(&keys[10]), "the oldest requests gave way");
        assert!(cache.want(&keys[..1], now), "a dropped request can be made again");

        let mut cache = BudgetCache::default();
        for i in 0..MAX_BUDGETS + 5 {
            cache.insert(
                PodKey::new("ns", format!("pod-{i}")),
                PodBudget::default(),
                now + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(cache.len(), MAX_BUDGETS);
        assert!(cache.get(&PodKey::new("ns", "pod-0"), now).is_none(), "the oldest entries were evicted");
        assert!(cache.get(&PodKey::new("ns", format!("pod-{}", MAX_BUDGETS + 4)), now).is_some());
    }

    #[test]
    fn selector_lists_are_throttled_and_capped() {
        let now = Instant::now();
        let mut cache = BudgetCache::default();
        let key: ListKey = (Some("ns".into()), "app=web".into());
        assert!(cache.want_list(key.clone(), now));
        assert!(!cache.want_list(key.clone(), now), "already queued");
        let (_, lists, _) = cache.take(now);
        assert_eq!(lists, std::slice::from_ref(&key));
        assert!(!cache.want_list(key.clone(), now), "in flight");
        let budgets = vec![(PodKey::new("ns", "a"), PodBudget::default())];
        assert!(cache.listed(&key, Ok((budgets.clone(), false)), now));
        assert!(cache.get(&PodKey::new("ns", "a"), now).is_some());
        assert!(!cache.want_list(key.clone(), now + Duration::from_secs(5)), "fetched a moment ago");
        assert!(cache.want_list(key.clone(), now + LIST_MIN_AGE));
        let (_, lists, _) = cache.take(now + LIST_MIN_AGE);
        assert_eq!(lists.len(), 1);

        // More than the server's page: nothing is kept and the rollup shows usage only.
        let many = vec![(PodKey::new("ns", "z"), PodBudget::default())];
        assert!(cache.listed(&key, Ok((many, true)), now + LIST_MIN_AGE));
        assert!(cache.too_many(&key));
        assert!(cache.get(&PodKey::new("ns", "z"), now + LIST_MIN_AGE).is_none());
    }
}
