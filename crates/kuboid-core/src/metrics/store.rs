//! [`MetricsStore`]: what is asked for, what was answered, and who is told.
//!
//! All rules live in [`State`], a plain struct whose methods take the time as an argument:
//! [`State::plan`] says what to request now and when to look again, [`State::apply`] takes an
//! answer. The poller (`poll.rs`) is the only caller that does IO; the unit tests below drive
//! the same two methods with made-up clocks and answers.

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::{Notify, watch};

use super::resources::{BudgetCache, ListKey};
use super::{
    Availability, DemandStats, HISTORY_LEN, MAX_SERIES, Members, MetricsDemand, MetricsIntervals, MetricsState,
    MetricsStats, NodeSample, NodeSamples, PodBudget, PodKey, PodSample, PodSamples, Sample, SeriesId, SeriesSpec,
    Support, Usage,
};
use crate::session::{Spawner, Task};
use crate::types::{ApiError, ApiErrorKind, ResourceType};

/// Demands remembered as "was ready once in this session" at most.
const MAX_READY_ONCE: usize = 4096;

/// The answer to one demand.
#[derive(Clone, Debug)]
pub(crate) enum Data {
    Pods(Arc<PodSamples>),
    Nodes(Arc<NodeSamples>),
}

impl Data {
    fn len(&self) -> usize {
        match self {
            Data::Pods(pods) => pods.len(),
            Data::Nodes(nodes) => nodes.len(),
        }
    }

    fn window_ms(&self) -> u32 {
        match self {
            Data::Pods(pods) => pods.iter().next().map_or(0, |(_, _, sample)| sample.window_ms),
            Data::Nodes(nodes) => nodes.iter().next().map_or(0, |(_, sample)| sample.window_ms),
        }
    }
}

/// Why a demand is not polled any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Terminal {
    Forbidden,
    Unsupported,
}

struct DemandEntry {
    /// Subscriptions that are not paused.
    subscribers: usize,
    /// When the last subscriber left.
    released: Option<Instant>,
    data: Option<Data>,
    fetched: Option<Instant>,
    fetched_wall: i64,
    error: Option<ApiError>,
    terminal: Option<Terminal>,
    in_flight: bool,
    /// `None`: as soon as possible.
    next_poll: Option<Instant>,
    /// Consecutive failures.
    attempt: u32,
    /// The interval in force (the base, or longer when answers are slow).
    interval: Duration,
    /// [`State::version`] at the last observable change.
    version: u64,
    requests: u64,
    last_bytes: u64,
    last_request: Duration,
    last_decode: Duration,
}

impl DemandEntry {
    fn new(interval: Duration, version: u64) -> Self {
        Self {
            subscribers: 0,
            released: None,
            data: None,
            fetched: None,
            fetched_wall: 0,
            error: None,
            terminal: None,
            in_flight: false,
            next_poll: None,
            attempt: 0,
            interval,
            version,
            requests: 0,
            last_bytes: 0,
            last_request: Duration::ZERO,
            last_decode: Duration::ZERO,
        }
    }
}

struct Sub {
    demands: Vec<MetricsDemand>,
    series: Vec<SeriesSpec>,
    paused: bool,
}

struct Ring {
    samples: VecDeque<Sample>,
    /// Subscriptions naming the series.
    users: usize,
    released: Option<Instant>,
}

/// Something to request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Work {
    Demand(MetricsDemand),
    PodSpec(PodKey),
    PodSpecList(ListKey),
}

pub(crate) struct Plan {
    pub(crate) work: Vec<Work>,
    /// When to plan again if nothing else happens first.
    pub(crate) next: Option<Instant>,
}

/// What came back.
pub(crate) enum Answer {
    Demand { demand: MetricsDemand, result: Result<Data, ApiError>, request: Duration, decode: Duration, bytes: u64 },
    PodSpec { key: PodKey, result: Result<PodBudget, ApiError> },
    PodSpecList { key: ListKey, result: Result<(Vec<(PodKey, PodBudget)>, bool), ApiError> },
}

pub(crate) struct State {
    availability: Availability,
    pub(crate) intervals: MetricsIntervals,
    demands: FxHashMap<MetricsDemand, DemandEntry>,
    subs: FxHashMap<u64, Sub>,
    next_sub: u64,
    /// Bumped on every observable change.
    version: u64,
    /// `version` at the last change that concerns every subscription (availability, budgets,
    /// refresh).
    broad_version: u64,
    generation: u64,
    rings: FxHashMap<SeriesId, Ring>,
    budgets: BudgetCache,
    ready_once: FxHashSet<MetricsDemand>,
    requests: u64,
    bytes: u64,
    errors: u64,
    last_request: Duration,
    last_decode: Duration,
}

fn min_instant(a: Option<Instant>, b: Instant) -> Option<Instant> {
    Some(a.map_or(b, |a| a.min(b)))
}

/// The newest sample of `key` among the answers to `among`.
fn pod_among<'a>(
    demands: &'a FxHashMap<MetricsDemand, DemandEntry>,
    among: impl Iterator<Item = &'a MetricsDemand>,
    key: &PodKey,
) -> Option<&'a PodSample> {
    among
        .filter_map(|demand| match &demands.get(demand)?.data {
            Some(Data::Pods(pods)) => pods.get(&key.namespace, &key.name),
            _ => None,
        })
        .max_by_key(|sample| sample.at)
}

fn node_among<'a>(
    demands: &'a FxHashMap<MetricsDemand, DemandEntry>,
    among: impl Iterator<Item = &'a MetricsDemand>,
    name: &str,
) -> Option<NodeSample> {
    among
        .filter_map(|demand| match &demands.get(demand)?.data {
            Some(Data::Nodes(nodes)) => nodes.get(name).copied(),
            _ => None,
        })
        .max_by_key(|sample| sample.at)
}

/// The current value of a series, read from the answers to `among`.
fn sample_of(
    demands: &FxHashMap<MetricsDemand, DemandEntry>,
    among: &[MetricsDemand],
    members: &Members,
) -> Option<Sample> {
    match members {
        Members::Node(name) => {
            node_among(demands, among.iter(), name).map(|node| Sample { at: node.at, usage: node.usage, reporting: 1 })
        }
        Members::Pod(key) => {
            pod_among(demands, among.iter(), key).map(|pod| Sample { at: pod.at, usage: pod.usage, reporting: 1 })
        }
        Members::Container(key, container) => {
            let pod = pod_among(demands, among.iter(), key)?;
            pod.container(container).map(|c| Sample { at: pod.at, usage: c.usage, reporting: 1 })
        }
        Members::Pods(keys) => {
            let mut sample = Sample { at: 0, usage: Usage::default(), reporting: 0 };
            for key in keys.iter() {
                if let Some(pod) = pod_among(demands, among.iter(), key) {
                    sample.usage.add(pod.usage);
                    sample.at = sample.at.max(pod.at);
                    sample.reporting += 1;
                }
            }
            (sample.reporting > 0).then_some(sample)
        }
    }
}

impl State {
    fn new() -> Self {
        Self {
            availability: Availability::default(),
            intervals: MetricsIntervals::default(),
            demands: FxHashMap::default(),
            subs: FxHashMap::default(),
            next_sub: 0,
            version: 0,
            broad_version: 0,
            generation: 0,
            rings: FxHashMap::default(),
            budgets: BudgetCache::default(),
            ready_once: FxHashSet::default(),
            requests: 0,
            bytes: 0,
            errors: 0,
            last_request: Duration::ZERO,
            last_decode: Duration::ZERO,
        }
    }

    fn bump(&mut self) -> u64 {
        self.version += 1;
        self.version
    }

    fn bump_broad(&mut self) {
        self.broad_version = self.bump();
    }

    // -- subscriptions ---------------------------------------------------------------------------

    fn retain(&mut self, demand: &MetricsDemand, now: Instant) {
        let base = self.intervals.base(demand);
        let version = self.version;
        let entry = self.demands.entry(demand.clone()).or_insert_with(|| DemandEntry::new(base, version));
        entry.subscribers += 1;
        entry.released = None;
        if entry.subscribers == 1 {
            // Back after a pause: at once when there is nothing to show or it is old, unless
            // the demand is backing off from a failure.
            let old = entry.fetched.is_none_or(|at| now.saturating_duration_since(at) >= entry.interval);
            if old && entry.error.is_none() {
                entry.next_poll = None;
            }
        }
    }

    fn release(&mut self, demand: &MetricsDemand, now: Instant) {
        if let Some(entry) = self.demands.get_mut(demand) {
            entry.subscribers = entry.subscribers.saturating_sub(1);
            if entry.subscribers == 0 {
                entry.released = Some(now);
            }
        }
    }

    fn subscribe(&mut self, mut demands: Vec<MetricsDemand>, now: Instant) -> u64 {
        dedup(&mut demands);
        for demand in &demands {
            self.retain(demand, now);
        }
        let id = self.next_sub;
        self.next_sub += 1;
        self.subs.insert(id, Sub { demands, series: Vec::new(), paused: false });
        id
    }

    fn set_demands(&mut self, id: u64, mut demands: Vec<MetricsDemand>, now: Instant) {
        dedup(&mut demands);
        let Some(sub) = self.subs.get_mut(&id) else { return };
        let old = std::mem::replace(&mut sub.demands, demands.clone());
        if sub.paused {
            return;
        }
        // Retain first, so a demand in both lists never drops to zero in between.
        for demand in &demands {
            self.retain(demand, now);
        }
        for demand in &old {
            self.release(demand, now);
        }
    }

    fn set_paused(&mut self, id: u64, paused: bool, now: Instant) {
        let Some(sub) = self.subs.get_mut(&id) else { return };
        if sub.paused == paused {
            return;
        }
        sub.paused = paused;
        let demands = sub.demands.clone();
        for demand in &demands {
            if paused { self.release(demand, now) } else { self.retain(demand, now) }
        }
    }

    fn set_series(&mut self, id: u64, mut series: Vec<SeriesSpec>, now: Instant) {
        let mut seen = FxHashSet::default();
        series.retain(|spec| seen.insert(spec.id.clone()));
        let Some(sub) = self.subs.get_mut(&id) else { return };
        let old = std::mem::replace(&mut sub.series, series.clone());
        // Release first: a series that is no longer named makes room for a new one.
        for spec in old.iter().filter(|spec| !seen.contains(&spec.id)) {
            self.release_ring(&spec.id, now);
        }
        for spec in series.iter().filter(|spec| !old.iter().any(|known| known.id == spec.id)) {
            self.retain_ring(&spec.id);
        }
    }

    fn retain_ring(&mut self, id: &SeriesId) {
        if !self.rings.contains_key(id) && self.rings.len() >= MAX_SERIES {
            // Make room by dropping the series nobody has named for the longest time.
            let idle = self
                .rings
                .iter()
                .filter_map(|(id, ring)| Some((ring.released?, id.clone())))
                .min_by_key(|(released, _)| *released);
            match idle {
                Some((_, idle)) => {
                    self.rings.remove(&idle);
                }
                // Every ring is in use: this series has no history.
                None => return,
            }
        }
        let ring = self.rings.entry(id.clone()).or_insert_with(|| Ring {
            samples: VecDeque::with_capacity(HISTORY_LEN),
            users: 0,
            released: None,
        });
        ring.users += 1;
        ring.released = None;
    }

    fn release_ring(&mut self, id: &SeriesId, now: Instant) {
        if let Some(ring) = self.rings.get_mut(id) {
            ring.users = ring.users.saturating_sub(1);
            if ring.users == 0 {
                ring.released = Some(now);
            }
        }
    }

    fn unsubscribe(&mut self, id: u64, now: Instant) {
        let Some(sub) = self.subs.remove(&id) else { return };
        if !sub.paused {
            for demand in &sub.demands {
                self.release(demand, now);
            }
        }
        for spec in &sub.series {
            self.release_ring(&spec.id, now);
        }
    }

    // -- planning --------------------------------------------------------------------------------

    /// Drops what nobody has asked for in `retain`.
    fn expire(&mut self, now: Instant) {
        let retain = self.intervals.retain;
        let idle = |released: Option<Instant>| released.is_some_and(|at| now.saturating_duration_since(at) >= retain);
        self.demands.retain(|_, entry| {
            if entry.subscribers > 0 || entry.in_flight || !idle(entry.released) {
                return true;
            }
            // A refusal is remembered (so the demand is not asked again); its values are not.
            entry.data = None;
            entry.fetched = None;
            entry.terminal.is_some()
        });
        self.rings.retain(|_, ring| ring.users > 0 || !idle(ring.released));
        self.budgets.expire(now);
    }

    /// What to request now. Marks it as in flight.
    pub(crate) fn plan(&mut self, now: Instant) -> Plan {
        self.expire(now);
        let (availability, intervals) = (self.availability, self.intervals);
        let mut work = Vec::new();
        let mut next = None;
        let mut sent = 0;
        for (demand, entry) in &mut self.demands {
            if entry.subscribers == 0
                && !entry.in_flight
                && entry.terminal.is_none()
                && let Some(released) = entry.released
            {
                // Look again when the entry is due to be dropped.
                next = min_instant(next, released + intervals.retain);
            }
            if entry.in_flight || entry.terminal.is_some() || availability.of(demand) != Support::Served {
                continue;
            }
            let lingering =
                entry.released.is_some_and(|released| now.saturating_duration_since(released) < intervals.linger);
            if entry.subscribers == 0 && !lingering {
                continue;
            }
            match entry.next_poll {
                Some(at) if at > now => next = min_instant(next, at),
                _ => {
                    entry.in_flight = true;
                    entry.requests += 1;
                    sent += 1;
                    work.push(Work::Demand(demand.clone()));
                }
            }
        }
        self.requests += sent;
        let (pods, lists, again) = self.budgets.take(now);
        work.extend(pods.into_iter().map(Work::PodSpec));
        work.extend(lists.into_iter().map(Work::PodSpecList));
        if let Some(again) = again {
            next = min_instant(next, again);
        }
        Plan { work, next }
    }

    // -- answers ---------------------------------------------------------------------------------

    /// Takes an answer. `wall` is the local clock in unix seconds; `jitter` in `[0, 1)` spreads
    /// retries. Returns whether anything observable changed.
    pub(crate) fn apply(&mut self, answer: Answer, now: Instant, wall: i64, jitter: f64) -> bool {
        match answer {
            Answer::Demand { demand, result, request, decode, bytes } => {
                self.bytes += bytes;
                self.last_request = request;
                self.last_decode = decode;
                self.answered(&demand, result, request, decode, bytes, now, wall, jitter);
                true
            }
            Answer::PodSpec { key, result } => {
                let known = self.budgets.fetched(key, result, now);
                if known {
                    self.bump_broad();
                }
                known
            }
            Answer::PodSpecList { key, result } => {
                let known = self.budgets.listed(&key, result, now);
                if known {
                    self.bump_broad();
                }
                known
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn answered(
        &mut self,
        demand: &MetricsDemand,
        result: Result<Data, ApiError>,
        request: Duration,
        decode: Duration,
        bytes: u64,
        now: Instant,
        wall: i64,
        jitter: f64,
    ) {
        let intervals = self.intervals;
        let base = intervals.base(demand);
        let version = self.bump();
        let generation = self.generation + 1;
        let Some(entry) = self.demands.get_mut(demand) else { return };
        entry.in_flight = false;
        entry.version = version;
        entry.last_bytes = bytes;
        entry.last_request = request;
        entry.last_decode = decode;
        // One object that is not there has no sample; the collection is still served.
        let result = match result {
            Err(error) if error.kind == ApiErrorKind::NotFound && !demand.is_collection() => Ok(if demand.is_nodes() {
                Data::Nodes(Arc::new(NodeSamples::default()))
            } else {
                Data::Pods(Arc::new(PodSamples::default()))
            }),
            other => other,
        };
        match result {
            Ok(mut data) => {
                match &mut data {
                    Data::Pods(pods) => {
                        if let Some(pods) = Arc::get_mut(pods) {
                            pods.generation = generation;
                        }
                    }
                    Data::Nodes(nodes) => {
                        if let Some(nodes) = Arc::get_mut(nodes) {
                            nodes.generation = generation;
                        }
                    }
                }
                entry.data = Some(data);
                entry.fetched = Some(now);
                entry.fetched_wall = wall;
                entry.error = None;
                entry.attempt = 0;
                // Polling takes at most about a tenth of wall time.
                entry.interval = base.max((request + decode).saturating_mul(10)).min(intervals.max.max(base));
                entry.next_poll = Some(now + entry.interval);
                self.generation = generation;
                if self.ready_once.len() < MAX_READY_ONCE {
                    self.ready_once.insert(demand.clone());
                }
                self.feed(demand);
            }
            Err(error) => {
                match error.kind {
                    ApiErrorKind::Forbidden => {
                        entry.terminal = Some(Terminal::Forbidden);
                        entry.data = None;
                        entry.fetched = None;
                        entry.error = None;
                    }
                    ApiErrorKind::NotFound => {
                        entry.terminal = Some(Terminal::Unsupported);
                        entry.data = None;
                        entry.fetched = None;
                        entry.error = None;
                    }
                    _ => {
                        entry.attempt = entry.attempt.saturating_add(1);
                        let exponent = entry.attempt.saturating_sub(1).min(16);
                        let full = base.saturating_mul(1 << exponent).min(intervals.max.max(base));
                        entry.next_poll = Some(now + full.mul_f64(0.5 + jitter.clamp(0.0, 1.0) / 2.0));
                        entry.error = Some(error);
                    }
                }
                self.errors += 1;
            }
        }
    }

    /// Appends the current value of every series whose subscription asked for `demand`.
    fn feed(&mut self, demand: &MetricsDemand) {
        let State { subs, demands, rings, .. } = self;
        for sub in subs.values().filter(|sub| sub.demands.contains(demand)) {
            for spec in &sub.series {
                let Some(ring) = rings.get_mut(&spec.id) else { continue };
                let Some(sample) = sample_of(demands, &sub.demands, &spec.members) else { continue };
                // The server's resolution may be slower than the poll.
                if ring.samples.back().is_some_and(|last| last.at == sample.at) {
                    continue;
                }
                if ring.samples.len() >= HISTORY_LEN {
                    ring.samples.pop_front();
                }
                ring.samples.push_back(sample);
            }
        }
    }

    // -- reads -----------------------------------------------------------------------------------

    fn state_of(&self, demand: &MetricsDemand, now: Instant) -> MetricsState {
        match self.availability.of(demand) {
            Support::Unknown => return MetricsState::Unknown,
            Support::NotServed => return MetricsState::Unsupported,
            Support::Served => {}
        }
        let Some(entry) = self.demands.get(demand) else { return MetricsState::Loading };
        match entry.terminal {
            Some(Terminal::Forbidden) => return MetricsState::Forbidden,
            Some(Terminal::Unsupported) => return MetricsState::Unsupported,
            None => {}
        }
        match (&entry.data, entry.fetched) {
            (Some(data), Some(fetched)) => {
                let old = now.saturating_duration_since(fetched) > entry.interval.mul_f64(2.5);
                if entry.error.is_some() || old {
                    MetricsState::Stale { at: entry.fetched_wall, error: entry.error.clone() }
                } else {
                    MetricsState::Ready { at: entry.fetched_wall, window_ms: data.window_ms() }
                }
            }
            _ => match &entry.error {
                Some(error) => MetricsState::Error(error.clone()),
                None => MetricsState::Loading,
            },
        }
    }

    fn refresh(&mut self) {
        for entry in self.demands.values_mut() {
            entry.terminal = None;
            entry.error = None;
            entry.attempt = 0;
            entry.next_poll = None;
        }
        self.budgets.reset();
        self.bump_broad();
        let version = self.version;
        for entry in self.demands.values_mut() {
            entry.version = version;
        }
    }

    fn set_intervals(&mut self, intervals: MetricsIntervals) {
        self.intervals = intervals;
        for (demand, entry) in &mut self.demands {
            entry.interval = intervals.base(demand);
            if entry.error.is_none() {
                entry.next_poll = entry.fetched.map(|at| at + entry.interval);
            }
        }
    }

    fn stats(&self, now: Instant) -> MetricsStats {
        let mut stats = MetricsStats {
            requests: self.requests,
            bytes: self.bytes,
            errors: self.errors,
            last_request: self.last_request,
            last_decode: self.last_decode,
            series: self.rings.len(),
            budgets_cached: self.budgets.len(),
            budget_requests: self.budgets.requests,
            subscriptions: self.subs.len(),
            ..MetricsStats::default()
        };
        for (demand, entry) in &self.demands {
            match &entry.data {
                Some(Data::Pods(pods)) => {
                    stats.pods_held += pods.len();
                    stats.containers_held += pods.containers();
                }
                Some(Data::Nodes(nodes)) => stats.nodes_held += nodes.len(),
                None => {}
            }
            stats.demands.push(DemandStats {
                demand: demand.clone(),
                state: self.state_of(demand, now),
                subscribers: entry.subscribers,
                requests: entry.requests,
                last_bytes: entry.last_bytes,
                last_request: entry.last_request,
                last_decode: entry.last_decode,
                interval: entry.interval,
                age: entry.fetched.map(|at| now.saturating_duration_since(at)),
                samples: entry.data.as_ref().map_or(0, Data::len),
            });
        }
        stats.demands.sort_by_key(|demand| demand.demand.label());
        stats
    }
}

fn dedup(demands: &mut Vec<MetricsDemand>) {
    let mut seen = FxHashSet::default();
    demands.retain(|demand| seen.insert(demand.clone()));
}

/// A value in `[0, 1)` from the std hasher's per-instance random keys (as `watch.rs` does).
pub(crate) fn random_unit() -> f64 {
    let bits = std::collections::hash_map::RandomState::new().build_hasher().finish();
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}

// ---------------------------------------------------------------------------------------------
// The shared handle
// ---------------------------------------------------------------------------------------------

pub(crate) struct Shared {
    pub(crate) state: Mutex<State>,
    /// Wakes the poller: something was subscribed, resumed, refreshed or wanted.
    pub(crate) wake: Notify,
    /// The state's version; wakes subscriptions.
    pub(crate) changed: watch::Sender<u64>,
    closed: AtomicBool,
    /// `None` in unit tests: nothing is polled.
    spawner: Option<Spawner>,
    poller: Mutex<Option<Task<()>>>,
}

impl Shared {
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.changed.send_modify(|version| *version = version.wrapping_add(1));
    }

    /// Tells subscriptions that the state is at `version`.
    pub(crate) fn announce(&self) {
        let version = self.state.lock().version;
        self.changed.send_replace(version);
    }

    /// Starts the poller on first use.
    fn ensure_poller(self: &Arc<Self>) {
        let Some(spawner) = &self.spawner else { return };
        let mut poller = self.poller.lock();
        if poller.is_some() || self.closed.load(Ordering::SeqCst) {
            return;
        }
        match spawner.spawn(super::poll::run(self.clone(), spawner.core().clone())) {
            Some(task) => *poller = Some(task),
            // The session is closed already.
            None => self.close(),
        }
    }
}

/// The metrics of one session: one per [`crate::session::Session`], shared by every clone.
/// Cheap to clone. Every method is synchronous and callable from any thread.
#[derive(Clone)]
pub struct MetricsStore {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for MetricsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.shared.state.lock();
        f.debug_struct("MetricsStore")
            .field("availability", &state.availability)
            .field("demands", &state.demands.len())
            .field("subscriptions", &state.subs.len())
            .finish()
    }
}

impl MetricsStore {
    pub(crate) fn new(spawner: Option<Spawner>) -> Self {
        let shared = Shared {
            state: Mutex::new(State::new()),
            wake: Notify::new(),
            changed: watch::Sender::new(0),
            closed: AtomicBool::new(false),
            spawner,
            poller: Mutex::new(None),
        };
        Self { shared: Arc::new(shared) }
    }

    /// Asks for `demands` until the subscription is dropped (or paused). Identical demands of
    /// several subscriptions share one poll.
    pub fn subscribe(&self, demands: Vec<MetricsDemand>) -> MetricsSubscription {
        let (id, seen) = {
            let mut state = self.shared.state.lock();
            (state.subscribe(demands, Instant::now()), state.version)
        };
        self.shared.ensure_poller();
        self.shared.wake.notify_one();
        MetricsSubscription { shared: self.shared.clone(), id, rx: self.shared.changed.subscribe(), seen }
    }

    pub fn state(&self, demand: &MetricsDemand) -> MetricsState {
        self.shared.state.lock().state_of(demand, Instant::now())
    }

    /// Whether `demand` had an answer at any time in this session (the table's columns appear
    /// once and then stay through `Stale` and `Error`).
    pub fn was_ready(&self, demand: &MetricsDemand) -> bool {
        self.shared.state.lock().ready_once.contains(demand)
    }

    /// Whether discovery offers the API at all.
    pub fn availability(&self) -> Availability {
        self.shared.state.lock().availability
    }

    /// The last answer to a pod demand.
    pub fn pods(&self, demand: &MetricsDemand) -> Option<Arc<PodSamples>> {
        match &self.shared.state.lock().demands.get(demand)?.data {
            Some(Data::Pods(pods)) => Some(pods.clone()),
            _ => None,
        }
    }

    /// The last answer to [`MetricsDemand::AllNodes`].
    pub fn nodes(&self) -> Option<Arc<NodeSamples>> {
        match &self.shared.state.lock().demands.get(&MetricsDemand::AllNodes)?.data {
            Some(Data::Nodes(nodes)) => Some(nodes.clone()),
            _ => None,
        }
    }

    /// The newest sample of a pod over every demand that has one.
    pub fn pod(&self, key: &PodKey) -> Option<PodSample> {
        let state = self.shared.state.lock();
        pod_among(&state.demands, state.demands.keys(), key).cloned()
    }

    /// The newest sample of a node over every demand that has one.
    pub fn node(&self, name: &str) -> Option<NodeSample> {
        let state = self.shared.state.lock();
        node_among(&state.demands, state.demands.keys(), name)
    }

    /// The history of a series some subscription named: oldest first, at most
    /// [`HISTORY_LEN`] samples.
    pub fn history(&self, series: &SeriesId) -> Vec<Sample> {
        self.shared
            .state
            .lock()
            .rings
            .get(series)
            .map(|ring| ring.samples.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The value of `members` right now, read from the answers to `demands`; when those have
    /// nothing, from any demand that does.
    pub fn current(&self, members: &Members, demands: &[MetricsDemand]) -> Option<Sample> {
        let state = self.shared.state.lock();
        sample_of(&state.demands, demands, members).or_else(|| {
            let all: Vec<MetricsDemand> = state.demands.keys().cloned().collect();
            sample_of(&state.demands, &all, members)
        })
    }

    /// The budget of a pod from the spec cache; `None` while unknown.
    pub fn budget(&self, key: &PodKey) -> Option<PodBudget> {
        self.shared.state.lock().budgets.get(key, Instant::now()).cloned()
    }

    /// The summed budget of the pods whose budget is cached, and how many of them that is.
    pub fn budget_sum(&self, pods: &[PodKey]) -> (super::Budget, usize) {
        let state = self.shared.state.lock();
        let now = Instant::now();
        let mut sum = super::Budget::default();
        let mut known = 0;
        for key in pods {
            if let Some(budget) = state.budgets.get(key, now) {
                sum.add(&budget.total);
                known += 1;
            }
        }
        (sum, known)
    }

    /// Asks for the specs of these pods (the rows on screen). Bounded, rate-limited and
    /// deduplicated; a change wakes every subscription.
    pub fn want_budgets(&self, pods: &[PodKey]) {
        if self.shared.state.lock().budgets.want(pods, Instant::now()) {
            self.shared.ensure_poller();
            self.shared.wake.notify_one();
        }
    }

    /// Asks for the specs of the pods a label selector matches, with one list (at most
    /// [`super::MAX_ROLLUP_BUDGETS`] pods; beyond that nothing is kept).
    pub fn want_selected_budgets(&self, namespace: Option<&str>, label_selector: &str) {
        let key: ListKey = (namespace.map(Arc::from), label_selector.into());
        if self.shared.state.lock().budgets.want_list(key, Instant::now()) {
            self.shared.ensure_poller();
            self.shared.wake.notify_one();
        }
    }

    /// Whether the selector's pods were too many for their budgets to be fetched.
    pub fn selected_budgets_skipped(&self, namespace: Option<&str>, label_selector: &str) -> bool {
        let key: ListKey = (namespace.map(Arc::from), label_selector.into());
        self.shared.state.lock().budgets.too_many(&key)
    }

    /// Forgets `Forbidden`, `Unsupported` and `Error` and polls again (after a discovery
    /// refresh or when the user asks).
    pub fn refresh(&self) {
        self.shared.state.lock().refresh();
        self.shared.announce();
        self.shared.wake.notify_one();
    }

    pub fn set_intervals(&self, intervals: MetricsIntervals) {
        self.shared.state.lock().set_intervals(intervals);
        self.shared.wake.notify_one();
    }

    pub fn intervals(&self) -> MetricsIntervals {
        self.shared.state.lock().intervals
    }

    pub fn stats(&self) -> MetricsStats {
        self.shared.state.lock().stats(Instant::now())
    }

    /// Records what a discovery run found. Called by `Session::discover`.
    pub(crate) fn record_discovery(&self, types: &[ResourceType]) {
        let availability = Availability::from_types(types);
        let changed = {
            let mut state = self.shared.state.lock();
            let changed = state.availability != availability;
            if changed {
                state.availability = availability;
                state.bump_broad();
            }
            changed
        };
        if changed {
            self.shared.announce();
            self.shared.wake.notify_one();
        }
    }
}

#[cfg(test)]
impl MetricsStore {
    /// A store nothing polls, with the API served: tests put answers in by hand.
    pub(crate) fn for_tests() -> Self {
        let store = Self::new(None);
        store.shared.state.lock().availability = Availability { pods: Support::Served, nodes: Support::Served };
        store
    }

    /// Makes `data` the answer to `demand`, as the poller would.
    pub(crate) fn inject(&self, demand: &MetricsDemand, data: Data) {
        let now = Instant::now();
        let mut state = self.shared.state.lock();
        state.retain(demand, now);
        state.release(demand, now);
        let answer = Answer::Demand {
            demand: demand.clone(),
            result: Ok(data),
            request: Duration::ZERO,
            decode: Duration::ZERO,
            bytes: 0,
        };
        state.apply(answer, now, unix_now(), 0.0);
    }

    pub(crate) fn inject_budget(&self, key: PodKey, budget: PodBudget) {
        self.shared.state.lock().apply(Answer::PodSpec { key, result: Ok(budget) }, Instant::now(), 0, 0.0);
    }
}

/// A set of demands (and history series) held by one pane. Dropping it unsubscribes.
pub struct MetricsSubscription {
    shared: Arc<Shared>,
    id: u64,
    rx: watch::Receiver<u64>,
    /// The state's version when this subscription last reported a change.
    seen: u64,
}

impl MetricsSubscription {
    /// Replaces the demands. Demands in both lists keep polling undisturbed.
    pub fn set_demands(&mut self, demands: Vec<MetricsDemand>) {
        self.shared.state.lock().set_demands(self.id, demands, Instant::now());
        self.shared.wake.notify_one();
    }

    /// Replaces the history series. The rings of ids that remain are kept; a series is fed
    /// from this subscription's demands at each of their answers.
    pub fn set_series(&mut self, series: Vec<SeriesSpec>) {
        self.shared.state.lock().set_series(self.id, series, Instant::now());
    }

    /// A paused subscription does not count as a subscriber: its demands stop being polled
    /// once nobody else asks (after the linger).
    pub fn set_paused(&mut self, paused: bool) {
        self.shared.state.lock().set_paused(self.id, paused, Instant::now());
        self.shared.wake.notify_one();
    }

    pub fn demands(&self) -> Vec<MetricsDemand> {
        self.shared.state.lock().subs.get(&self.id).map(|sub| sub.demands.clone()).unwrap_or_default()
    }

    pub fn is_paused(&self) -> bool {
        self.shared.state.lock().subs.get(&self.id).is_some_and(|sub| sub.paused)
    }

    fn take_change(&mut self) -> bool {
        let state = self.shared.state.lock();
        let Some(sub) = state.subs.get(&self.id) else { return false };
        let newest = sub
            .demands
            .iter()
            .filter_map(|demand| state.demands.get(demand))
            .map(|entry| entry.version)
            .max()
            .unwrap_or(0)
            .max(state.broad_version);
        let changed = newest > self.seen;
        if changed {
            self.seen = state.version;
        }
        changed
    }

    /// Resolves when any of this subscription's demands got a new answer or state (or when
    /// availability or a pod budget changed). `false` once the session is closed. Awaitable
    /// from any executor.
    pub async fn changed(&mut self) -> bool {
        loop {
            if self.shared.closed.load(Ordering::SeqCst) {
                return false;
            }
            if self.take_change() {
                return true;
            }
            if self.rx.changed().await.is_err() {
                return false;
            }
        }
    }
}

impl Drop for MetricsSubscription {
    fn drop(&mut self) {
        self.shared.state.lock().unsubscribe(self.id, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use smallvec::smallvec;

    use super::*;
    use crate::metrics::ContainerSample;
    use crate::types::TypeKey;

    const SEC: Duration = Duration::from_secs(1);

    fn served() -> Availability {
        Availability { pods: Support::Served, nodes: Support::Served }
    }

    fn state() -> State {
        let mut state = State::new();
        state.availability = served();
        state
    }

    fn pods(at: i64, pods: &[(&str, &str, u64)]) -> Data {
        let mut samples = PodSamples::default();
        for (namespace, name, cpu) in pods {
            let usage = Usage { cpu_nanos: *cpu, memory_bytes: cpu * 10 };
            let sample = PodSample {
                usage,
                containers: smallvec![ContainerSample { name: "main".into(), usage }],
                at,
                window_ms: 15_000,
            };
            samples.by_namespace.entry((*namespace).into()).or_default().insert((*name).into(), sample);
            samples.len += 1;
            samples.containers += 1;
        }
        Data::Pods(Arc::new(samples))
    }

    fn nodes(at: i64, nodes: &[(&str, u64)]) -> Data {
        let mut samples = NodeSamples::default();
        for (name, cpu) in nodes {
            let usage = Usage { cpu_nanos: *cpu, memory_bytes: 1 };
            samples.by_name.insert((*name).into(), NodeSample { usage, at, window_ms: 20_000 });
        }
        Data::Nodes(Arc::new(samples))
    }

    fn answer(demand: &MetricsDemand, result: Result<Data, ApiError>) -> Answer {
        Answer::Demand {
            demand: demand.clone(),
            result,
            request: Duration::from_millis(5),
            decode: Duration::from_millis(1),
            bytes: 100,
        }
    }

    fn error(kind: ApiErrorKind, status: u16) -> ApiError {
        ApiError::new(kind, Some(status), format!("HTTP {status}"))
    }

    fn demands_of(plan: &Plan) -> Vec<MetricsDemand> {
        plan.work
            .iter()
            .filter_map(|work| match work {
                Work::Demand(demand) => Some(demand.clone()),
                _ => None,
            })
            .collect()
    }

    fn ns(name: &str) -> MetricsDemand {
        MetricsDemand::NamespacePods(name.into())
    }

    #[test]
    fn nothing_is_requested_without_a_subscriber_or_before_discovery() {
        let t0 = Instant::now();
        let mut state = State::new();
        assert_eq!(state.state_of(&MetricsDemand::AllPods, t0), MetricsState::Unknown);
        let plan = state.plan(t0);
        assert!(plan.work.is_empty() && plan.next.is_none());

        // Subscribed, but discovery has not answered: still nothing.
        let sub = state.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes], t0);
        assert!(state.plan(t0).work.is_empty());
        assert_eq!(state.state_of(&MetricsDemand::AllPods, t0), MetricsState::Unknown);

        // Pods served, nodes not.
        state.availability = Availability { pods: Support::Served, nodes: Support::NotServed };
        assert_eq!(demands_of(&state.plan(t0)), [MetricsDemand::AllPods]);
        assert_eq!(state.state_of(&MetricsDemand::AllPods, t0), MetricsState::Loading);
        assert_eq!(state.state_of(&MetricsDemand::AllNodes, t0), MetricsState::Unsupported);
        assert_eq!(state.state_of(&MetricsDemand::Node("n".into()), t0), MetricsState::Unsupported);
        // In flight: not requested twice.
        assert!(state.plan(t0).work.is_empty());
        state.unsubscribe(sub, t0);
    }

    #[test]
    fn a_poll_succeeds_and_is_repeated_on_the_interval() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = ns("team-a");
        let _sub = state.subscribe(vec![demand.clone()], t0);
        assert_eq!(demands_of(&state.plan(t0)), std::slice::from_ref(&demand));
        assert!(state.apply(answer(&demand, Ok(pods(100, &[("team-a", "web", 5)]))), t0, 1_000, 0.0));
        assert_eq!(state.state_of(&demand, t0), MetricsState::Ready { at: 1_000, window_ms: 15_000 });
        assert!(state.ready_once.contains(&demand));

        let plan = state.plan(t0 + SEC);
        assert!(plan.work.is_empty());
        assert_eq!(plan.next, Some(t0 + 15 * SEC), "the narrow interval");
        assert_eq!(demands_of(&state.plan(t0 + 15 * SEC)), std::slice::from_ref(&demand));

        // AllPods has the longer base interval.
        let _all = state.subscribe(vec![MetricsDemand::AllPods], t0);
        state.plan(t0);
        state.apply(answer(&MetricsDemand::AllPods, Ok(pods(100, &[]))), t0, 1_000, 0.0);
        assert_eq!(state.demands[&MetricsDemand::AllPods].interval, 30 * SEC);
    }

    #[test]
    fn slow_answers_lengthen_the_interval() {
        let t0 = Instant::now();
        let mut state = state();
        let _sub = state.subscribe(vec![MetricsDemand::AllPods], t0);
        state.plan(t0);
        let slow = |request: u64, decode: u64| Answer::Demand {
            demand: MetricsDemand::AllPods,
            result: Ok(pods(1, &[])),
            request: Duration::from_secs(request),
            decode: Duration::from_secs(decode),
            bytes: 1,
        };
        state.apply(slow(4, 1), t0, 0, 0.0);
        assert_eq!(state.demands[&MetricsDemand::AllPods].interval, 50 * SEC, "ten times the request and decode");
        assert_eq!(state.plan(t0 + SEC).next, Some(t0 + 50 * SEC));
        state.plan(t0 + 50 * SEC);
        state.apply(slow(40, 0), t0 + 50 * SEC, 0, 0.0);
        assert_eq!(state.demands[&MetricsDemand::AllPods].interval, 120 * SEC, "capped");
    }

    #[test]
    fn forbidden_is_terminal_until_refresh() {
        let t0 = Instant::now();
        let mut state = state();
        let _sub = state.subscribe(vec![MetricsDemand::AllPods, ns("team-a")], t0);
        assert_eq!(state.plan(t0).work.len(), 2);
        state.apply(answer(&MetricsDemand::AllPods, Err(error(ApiErrorKind::Forbidden, 403))), t0, 0, 0.0);
        state.apply(answer(&ns("team-a"), Ok(pods(1, &[("team-a", "web", 5)]))), t0, 0, 0.0);
        // Per demand: the namespace is fine, the cluster is refused.
        assert_eq!(state.state_of(&MetricsDemand::AllPods, t0), MetricsState::Forbidden);
        assert!(matches!(state.state_of(&ns("team-a"), t0), MetricsState::Ready { .. }));
        // No second request, however long we wait.
        for minutes in 1..30 {
            let work = demands_of(&state.plan(t0 + 60 * minutes * SEC));
            assert!(!work.contains(&MetricsDemand::AllPods), "after {minutes} minutes");
            for demand in work {
                state.apply(answer(&demand, Ok(pods(1, &[]))), t0 + 60 * minutes * SEC, 0, 0.0);
            }
        }
        assert_eq!(state.demands[&MetricsDemand::AllPods].requests, 1);

        state.refresh();
        assert_eq!(state.state_of(&MetricsDemand::AllPods, t0), MetricsState::Loading);
        assert!(demands_of(&state.plan(t0 + 3600 * SEC)).contains(&MetricsDemand::AllPods));
    }

    #[test]
    fn a_collection_404_is_unsupported_and_a_single_404_is_ready_without_a_value() {
        let t0 = Instant::now();
        let mut state = state();
        let pod = MetricsDemand::Pod(PodKey::new("team-a", "web"));
        let node = MetricsDemand::Node("node-a".into());
        let _sub = state.subscribe(vec![MetricsDemand::AllNodes, pod.clone(), node.clone()], t0);
        assert_eq!(state.plan(t0).work.len(), 3);
        let not_found = || Err(error(ApiErrorKind::NotFound, 404));
        state.apply(answer(&MetricsDemand::AllNodes, not_found()), t0, 7, 0.0);
        state.apply(answer(&pod, not_found()), t0, 7, 0.0);
        state.apply(answer(&node, not_found()), t0, 7, 0.0);

        assert_eq!(state.state_of(&MetricsDemand::AllNodes, t0), MetricsState::Unsupported);
        assert_eq!(state.state_of(&pod, t0), MetricsState::Ready { at: 7, window_ms: 0 });
        assert_eq!(state.state_of(&node, t0), MetricsState::Ready { at: 7, window_ms: 0 });
        assert!(matches!(&state.demands[&pod].data, Some(Data::Pods(pods)) if pods.is_empty()));
        assert!(matches!(&state.demands[&node].data, Some(Data::Nodes(nodes)) if nodes.is_empty()));
        // The single objects keep polling (the pod may get a sample); the collection does not.
        let again = demands_of(&state.plan(t0 + 15 * SEC));
        assert_eq!(again.len(), 2);
        assert!(!again.contains(&MetricsDemand::AllNodes));
    }

    #[test]
    fn unavailable_is_an_error_that_backs_off_and_recovers() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = MetricsDemand::AllNodes;
        let _sub = state.subscribe(vec![demand.clone()], t0);
        let unavailable = || Err(error(ApiErrorKind::Other, 503));

        let mut now = t0;
        let mut waits = Vec::new();
        for _ in 0..6 {
            assert_eq!(demands_of(&state.plan(now)), std::slice::from_ref(&demand));
            // Jitter at its top: the full backoff step.
            state.apply(answer(&demand, unavailable()), now, 0, 0.999_999);
            assert!(matches!(state.state_of(&demand, now), MetricsState::Error(e) if e.status == Some(503)));
            let plan = state.plan(now);
            assert!(plan.work.is_empty());
            let next = plan.next.expect("a retry is scheduled");
            waits.push((next - now).as_secs_f64().round() as u64);
            now = next;
        }
        assert_eq!(waits, [15, 30, 60, 120, 120, 120], "from the base interval, doubling, capped at 120 s");

        // Jitter at its bottom halves the step.
        state.plan(now);
        state.apply(answer(&demand, unavailable()), now, 0, 0.0);
        assert_eq!(state.plan(now).next.map(|next| next - now), Some(60 * SEC));
        now += 60 * SEC;

        state.plan(now);
        state.apply(answer(&demand, Ok(nodes(50, &[("node-a", 9)]))), now, 99, 0.0);
        assert_eq!(state.state_of(&demand, now), MetricsState::Ready { at: 99, window_ms: 20_000 });
        assert_eq!(state.plan(now).next, Some(now + 15 * SEC), "back on the interval");
        assert_eq!(state.errors, 7);
    }

    #[test]
    fn a_failed_poll_with_data_is_stale_and_so_is_old_data() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = ns("team-a");
        let sub = state.subscribe(vec![demand.clone()], t0);
        state.plan(t0);
        state.apply(answer(&demand, Ok(pods(100, &[("team-a", "web", 5)]))), t0, 500, 0.0);
        state.plan(t0 + 15 * SEC);
        let timeout = ApiError::new(ApiErrorKind::Timeout, None, "timed out");
        state.apply(answer(&demand, Err(timeout.clone())), t0 + 15 * SEC, 515, 0.5);
        assert_eq!(state.state_of(&demand, t0 + 15 * SEC), MetricsState::Stale { at: 500, error: Some(timeout) });
        // The values are still there.
        assert!(matches!(&state.demands[&demand].data, Some(Data::Pods(pods)) if pods.len() == 1));

        // Recovered, then nobody asks: after 2.5 intervals the values are stale by age.
        let t1 = t0 + 60 * SEC;
        state.plan(t1);
        state.apply(answer(&demand, Ok(pods(160, &[("team-a", "web", 6)]))), t1, 560, 0.0);
        state.set_paused(sub, true, t1);
        assert!(matches!(state.state_of(&demand, t1 + 37 * SEC), MetricsState::Ready { .. }));
        assert_eq!(state.state_of(&demand, t1 + 38 * SEC), MetricsState::Stale { at: 560, error: None });
    }

    #[test]
    fn identical_demands_share_one_poll_and_pausing_stops_it_after_the_linger() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = MetricsDemand::AllNodes;
        let first = state.subscribe(vec![demand.clone(), demand.clone()], t0);
        let second = state.subscribe(vec![demand.clone()], t0);
        assert_eq!(state.demands[&demand].subscribers, 2, "one per subscription, however often it names it");
        assert_eq!(demands_of(&state.plan(t0)), std::slice::from_ref(&demand), "one request for two subscribers");
        state.apply(answer(&demand, Ok(nodes(1, &[("n", 1)]))), t0, 0, 0.0);

        state.set_paused(first, true, t0 + SEC);
        state.set_paused(first, true, t0 + SEC);
        assert_eq!(state.demands[&demand].subscribers, 1, "pausing twice releases once");
        assert_eq!(
            demands_of(&state.plan(t0 + 15 * SEC)),
            std::slice::from_ref(&demand),
            "the other subscriber still asks"
        );
        state.apply(answer(&demand, Ok(nodes(2, &[("n", 2)]))), t0 + 15 * SEC, 0, 0.0);

        // The last subscriber leaves: the demand lingers for 10 s, then stops.
        state.unsubscribe(second, t0 + 22 * SEC);
        assert_eq!(demands_of(&state.plan(t0 + 30 * SEC)), std::slice::from_ref(&demand), "within the linger");
        state.apply(answer(&demand, Ok(nodes(3, &[("n", 3)]))), t0 + 30 * SEC, 0, 0.0);
        for secs in [45, 60, 120, 240] {
            assert!(demands_of(&state.plan(t0 + secs * SEC)).is_empty(), "no request {secs} s in");
        }
        assert_eq!(state.demands[&demand].requests, 3);

        // Resumed after more than an interval: at once.
        state.set_paused(first, false, t0 + 250 * SEC);
        assert_eq!(demands_of(&state.plan(t0 + 250 * SEC)), std::slice::from_ref(&demand));
        state.apply(answer(&demand, Ok(nodes(4, &[("n", 4)]))), t0 + 250 * SEC, 0, 0.0);
        // Flipping away and back within the interval does not restart it.
        state.set_paused(first, true, t0 + 251 * SEC);
        state.set_paused(first, false, t0 + 253 * SEC);
        let plan = state.plan(t0 + 253 * SEC);
        assert!(plan.work.is_empty());
        assert_eq!(plan.next, Some(t0 + 265 * SEC));
    }

    #[test]
    fn the_last_answer_is_kept_five_minutes_and_refusals_are_remembered() {
        let t0 = Instant::now();
        let mut state = state();
        let (kept, refused) = (ns("team-a"), ns("kube-public"));
        let sub = state.subscribe(vec![kept.clone(), refused.clone()], t0);
        state.plan(t0);
        state.apply(answer(&kept, Ok(pods(1, &[("team-a", "web", 5)]))), t0, 10, 0.0);
        state.apply(answer(&refused, Err(error(ApiErrorKind::Forbidden, 403))), t0, 10, 0.0);
        state.unsubscribe(sub, t0 + SEC);

        let plan = state.plan(t0 + 100 * SEC);
        assert_eq!(plan.next, Some(t0 + 301 * SEC), "woken to drop the snapshot");
        assert_eq!(state.state_of(&kept, t0 + 100 * SEC), MetricsState::Stale { at: 10, error: None });
        state.plan(t0 + 301 * SEC);
        assert!(!state.demands.contains_key(&kept), "dropped after the retention");
        assert_eq!(state.state_of(&kept, t0 + 301 * SEC), MetricsState::Loading);
        assert_eq!(state.state_of(&refused, t0 + 301 * SEC), MetricsState::Forbidden, "still not asked again");
        assert!(state.ready_once.contains(&kept), "the session remembers that it was ready");
    }

    #[test]
    fn set_demands_keeps_what_stays() {
        let t0 = Instant::now();
        let mut state = state();
        let sub = state.subscribe(vec![ns("a"), ns("b")], t0);
        state.plan(t0);
        state.apply(answer(&ns("a"), Ok(pods(1, &[]))), t0, 0, 0.0);
        state.apply(answer(&ns("b"), Ok(pods(1, &[]))), t0, 0, 0.0);
        state.set_demands(sub, vec![ns("b"), ns("c")], t0 + SEC);
        assert_eq!(
            (
                state.demands[&ns("a")].subscribers,
                state.demands[&ns("b")].subscribers,
                state.demands[&ns("c")].subscribers
            ),
            (0, 1, 1)
        );
        assert!(state.demands[&ns("b")].released.is_none());
        assert_eq!(demands_of(&state.plan(t0 + SEC)), [ns("c")], "only the new demand is requested");
        // Paused: a change of demands is remembered but retains nothing.
        state.set_paused(sub, true, t0 + 2 * SEC);
        state.set_demands(sub, vec![ns("d")], t0 + 2 * SEC);
        assert!(!state.demands.contains_key(&ns("d")));
        state.set_paused(sub, false, t0 + 3 * SEC);
        assert_eq!(state.demands[&ns("d")].subscribers, 1);
    }

    #[test]
    fn set_intervals_reschedules() {
        let t0 = Instant::now();
        let mut state = state();
        let _sub = state.subscribe(vec![MetricsDemand::AllPods, ns("a")], t0);
        state.plan(t0);
        state.apply(answer(&MetricsDemand::AllPods, Ok(pods(1, &[]))), t0, 0, 0.0);
        state.apply(answer(&ns("a"), Ok(pods(1, &[]))), t0, 0, 0.0);
        state.set_intervals(MetricsIntervals::scaled_to(Duration::from_millis(150)));
        assert_eq!(state.intervals.all_pods, Duration::from_millis(300));
        assert_eq!(state.intervals.linger, Duration::from_millis(100));
        let plan = state.plan(t0 + Duration::from_millis(100));
        assert_eq!(plan.next, Some(t0 + Duration::from_millis(150)));
        assert_eq!(demands_of(&state.plan(t0 + Duration::from_millis(200))), [ns("a")]);
    }

    fn series(id: &str, members: Members) -> SeriesSpec {
        SeriesSpec { id: SeriesId::new(id), members }
    }

    fn history(state: &State, id: &str) -> Vec<(i64, u64, u32)> {
        state
            .rings
            .get(&SeriesId::new(id))
            .map(|ring| ring.samples.iter().map(|s| (s.at, s.usage.cpu_nanos, s.reporting)).collect())
            .unwrap_or_default()
    }

    #[test]
    fn history_is_kept_only_for_named_series() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = ns("team-a");
        let web = PodKey::new("team-a", "web");
        let sub = state.subscribe(vec![demand.clone(), MetricsDemand::AllNodes], t0);
        state.set_series(
            sub,
            vec![
                series("pod", Members::Pod(web.clone())),
                series("container", Members::Container(web.clone(), "main".into())),
                series("missing-container", Members::Container(web.clone(), "nope".into())),
                series("node", Members::Node("node-a".into())),
                series("pod", Members::Pod(PodKey::new("team-a", "other"))),
            ],
            t0,
        );
        assert_eq!(state.rings.len(), 4, "a repeated id is one series");
        state.plan(t0);
        state.apply(answer(&demand, Ok(pods(100, &[("team-a", "web", 5), ("team-a", "api", 7)]))), t0, 0, 0.0);
        state.apply(answer(&MetricsDemand::AllNodes, Ok(nodes(100, &[("node-a", 3)]))), t0, 0, 0.0);
        assert_eq!(history(&state, "pod"), [(100, 5, 1)]);
        assert_eq!(history(&state, "container"), [(100, 5, 1)]);
        assert_eq!(history(&state, "missing-container"), []);
        assert_eq!(history(&state, "node"), [(100, 3, 1)]);
        assert!(history(&state, "api").is_empty(), "no ring for a pod nobody named");

        // The same timestamp again: not appended.
        state.plan(t0 + 15 * SEC);
        state.apply(answer(&demand, Ok(pods(100, &[("team-a", "web", 6)]))), t0 + 15 * SEC, 0, 0.0);
        assert_eq!(history(&state, "pod"), [(100, 5, 1)]);
        state.plan(t0 + 30 * SEC);
        state.apply(answer(&demand, Ok(pods(115, &[("team-a", "web", 8)]))), t0 + 30 * SEC, 0, 0.0);
        assert_eq!(history(&state, "pod"), [(100, 5, 1), (115, 8, 1)]);
        // A poll without the pod leaves the ring as it is.
        state.plan(t0 + 45 * SEC);
        state.apply(answer(&demand, Ok(pods(130, &[]))), t0 + 45 * SEC, 0, 0.0);
        assert_eq!(history(&state, "pod").len(), 2);
    }

    #[test]
    fn history_holds_sixty_samples() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = MetricsDemand::Pod(PodKey::new("a", "p"));
        let sub = state.subscribe(vec![demand.clone()], t0);
        state.set_series(sub, vec![series("s", Members::Pod(PodKey::new("a", "p")))], t0);
        for i in 0..75u64 {
            let now = t0 + 15 * i as u32 * SEC;
            assert_eq!(state.plan(now).work.len(), 1, "poll {i}");
            state.apply(answer(&demand, Ok(pods(1000 + i as i64, &[("a", "p", i)]))), now, 0, 0.0);
        }
        let kept = history(&state, "s");
        assert_eq!(kept.len(), HISTORY_LEN);
        assert_eq!((kept[0], kept[59]), ((1015, 15, 1), (1074, 74, 1)), "oldest first, the oldest dropped");
    }

    #[test]
    fn a_rollup_series_survives_a_membership_change() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = MetricsDemand::SelectedPods { namespace: Some("a".into()), label_selector: "app=web".into() };
        let sub = state.subscribe(vec![demand.clone()], t0);
        let members = |names: &[&str]| Members::Pods(names.iter().map(|name| PodKey::new("a", *name)).collect());
        state.set_series(sub, vec![series("web#total", members(&["web-1", "web-2", "web-3"]))], t0);
        state.plan(t0);
        state.apply(answer(&demand, Ok(pods(100, &[("a", "web-1", 10), ("a", "web-2", 20)]))), t0, 0, 0.0);
        assert_eq!(history(&state, "web#total"), [(100, 30, 2)], "two of three reporting");

        // A rollout replaces the pods; the series keeps its id and so its history.
        state.set_series(sub, vec![series("web#total", members(&["web-4", "web-5"]))], t0 + SEC);
        state.plan(t0 + 15 * SEC);
        state.apply(answer(&demand, Ok(pods(115, &[("a", "web-4", 1), ("a", "web-5", 2)]))), t0 + 15 * SEC, 0, 0.0);
        assert_eq!(history(&state, "web#total"), [(100, 30, 2), (115, 3, 2)]);

        // Nothing reporting: no point.
        state.plan(t0 + 30 * SEC);
        state.apply(answer(&demand, Ok(pods(130, &[]))), t0 + 30 * SEC, 0, 0.0);
        assert_eq!(history(&state, "web#total").len(), 2);
    }

    #[test]
    fn a_series_is_fed_from_its_own_subscriptions_demands() {
        let t0 = Instant::now();
        let mut state = state();
        let (a, b) = (ns("a"), ns("b"));
        let both = state.subscribe(vec![a.clone(), b.clone()], t0);
        let only_b = state.subscribe(vec![b.clone()], t0);
        let across = Members::Pods([PodKey::new("a", "x"), PodKey::new("b", "y")].into_iter().collect());
        state.set_series(both, vec![series("across", across.clone())], t0);
        state.set_series(only_b, vec![series("half", across)], t0);
        state.plan(t0);
        state.apply(answer(&a, Ok(pods(100, &[("a", "x", 1)]))), t0, 0, 0.0);
        assert_eq!(history(&state, "across"), [(100, 1, 1)]);
        assert_eq!(history(&state, "half"), [], "that subscription did not ask for namespace a");
        state.apply(answer(&b, Ok(pods(105, &[("b", "y", 2)]))), t0, 0, 0.0);
        assert_eq!(history(&state, "across"), [(100, 1, 1), (105, 3, 2)]);
        assert_eq!(history(&state, "half"), [(105, 2, 1)]);
    }

    #[test]
    fn rings_are_retained_then_dropped_and_capped() {
        let t0 = Instant::now();
        let mut state = state();
        let demand = MetricsDemand::Pod(PodKey::new("a", "p"));
        let sub = state.subscribe(vec![demand.clone()], t0);
        let spec = |id: &str| series(id, Members::Pod(PodKey::new("a", "p")));
        state.set_series(sub, vec![spec("kept"), spec("dropped")], t0);
        state.plan(t0);
        state.apply(answer(&demand, Ok(pods(100, &[("a", "p", 1)]))), t0, 0, 0.0);

        // Named again within the retention: the history is still there.
        state.set_series(sub, vec![spec("kept")], t0 + SEC);
        assert_eq!(history(&state, "dropped").len(), 1, "kept for five minutes");
        state.set_series(sub, vec![spec("kept"), spec("dropped")], t0 + 100 * SEC);
        state.plan(t0 + 400 * SEC);
        assert_eq!(history(&state, "dropped").len(), 1, "named again in time");
        state.set_series(sub, vec![spec("kept")], t0 + 400 * SEC);
        state.plan(t0 + 699 * SEC);
        assert!(state.rings.contains_key(&SeriesId::new("dropped")));
        state.plan(t0 + 700 * SEC);
        assert!(!state.rings.contains_key(&SeriesId::new("dropped")), "dropped five minutes after its last user");
        assert!(state.rings.contains_key(&SeriesId::new("kept")));

        // The cap: idle rings make room, rings in use do not.
        let many: Vec<SeriesSpec> = (0..MAX_SERIES + 20).map(|i| spec(&format!("s{i}"))).collect();
        state.set_series(sub, many, t0 + 701 * SEC);
        assert_eq!(state.rings.len(), MAX_SERIES, "`kept` was idle and made room; the rest is refused");
        assert!(!state.rings.contains_key(&SeriesId::new("kept")));
        assert!(!state.rings.contains_key(&SeriesId::new(format!("s{}", MAX_SERIES + 19))));
        state.unsubscribe(sub, t0 + 702 * SEC);
        assert!(state.rings.values().all(|ring| ring.users == 0));
        state.plan(t0 + 1100 * SEC);
        assert!(state.rings.is_empty());
    }

    #[test]
    fn availability_comes_from_discovery() {
        let ty = |group: &str, plural: &str, verbs: &[&str]| ResourceType {
            key: TypeKey::new(group, "v1beta1", plural),
            kind: "X".into(),
            namespaced: true,
            verbs: verbs.iter().map(|verb| Arc::from(*verb)).collect(),
            short_names: Vec::new(),
            categories: Vec::new(),
        };
        let core = ty("", "pods", &["get", "list", "watch"]);
        assert_eq!(
            Availability::from_types(std::slice::from_ref(&core)),
            Availability { pods: Support::NotServed, nodes: Support::NotServed },
            "core pods are not the metrics API"
        );
        let both =
            [core.clone(), ty("metrics.k8s.io", "pods", &["get", "list"]), ty("metrics.k8s.io", "nodes", &["get"])];
        assert_eq!(Availability::from_types(&both), served());
        let partial = [ty("metrics.k8s.io", "pods", &["list"]), ty("metrics.k8s.io", "nodes", &["create"])];
        assert_eq!(
            Availability::from_types(&partial),
            Availability { pods: Support::Served, nodes: Support::NotServed }
        );

        // Recording it wakes subscriptions and is what lets polling start.
        let store = MetricsStore::new(None);
        let mut sub = store.subscribe(vec![MetricsDemand::AllPods]);
        assert_eq!(store.state(&MetricsDemand::AllPods), MetricsState::Unknown);
        assert!(!sub.take_change());
        store.record_discovery(&both);
        assert!(sub.take_change());
        assert!(!sub.take_change(), "reported once");
        assert_eq!(store.availability(), served());
        assert_eq!(store.state(&MetricsDemand::AllPods), MetricsState::Loading);
        store.record_discovery(&both);
        assert!(!sub.take_change(), "nothing changed");
        store.record_discovery(&[core]);
        assert_eq!(store.state(&MetricsDemand::AllPods), MetricsState::Unsupported);
    }

    #[test]
    fn a_subscription_hears_only_about_its_own_demands() {
        let store = MetricsStore::new(None);
        store.shared.state.lock().availability = served();
        let (a, b) = (ns("a"), ns("b"));
        let mut sub_a = store.subscribe(vec![a.clone()]);
        let mut sub_b = store.subscribe(vec![b.clone()]);
        let now = Instant::now();
        {
            let mut state = store.shared.state.lock();
            assert_eq!(state.plan(now).work.len(), 2);
            state.apply(answer(&a, Ok(pods(1, &[("a", "x", 4)]))), now, 0, 0.0);
        }
        assert!(sub_a.take_change());
        assert!(!sub_a.take_change());
        assert!(!sub_b.take_change());
        assert_eq!(store.pods(&a).map(|pods| (pods.len(), pods.generation())), Some((1, 1)));
        assert_eq!(store.pod(&PodKey::new("a", "x")).map(|pod| pod.usage.cpu_nanos), Some(4));
        assert_eq!(store.pod(&PodKey::new("b", "x")), None);
        assert!(store.was_ready(&a) && !store.was_ready(&b));

        // A budget concerns everyone; so does a refresh.
        store.want_budgets(&[PodKey::new("a", "x")]);
        {
            let mut state = store.shared.state.lock();
            let plan = state.plan(now);
            assert_eq!(plan.work, [Work::PodSpec(PodKey::new("a", "x"))]);
            state.apply(Answer::PodSpec { key: PodKey::new("a", "x"), result: Ok(PodBudget::default()) }, now, 0, 0.0);
        }
        assert!(sub_a.take_change() && sub_b.take_change());
        assert_eq!(store.budget(&PodKey::new("a", "x")), Some(PodBudget::default()));
        assert_eq!(store.budget(&PodKey::new("a", "y")), None);
        store.refresh();
        assert!(sub_a.take_change() && sub_b.take_change());

        let stats = store.stats();
        assert_eq!((stats.requests, stats.budget_requests, stats.pods_held, stats.subscriptions), (2, 1, 1, 2));
        assert_eq!(stats.demands.len(), 2);
        assert_eq!(stats.demands[0].demand, a);
        drop(sub_a);
        assert_eq!(store.stats().subscriptions, 1);
        assert_eq!(store.stats().demands[0].subscribers, 0);
    }

    #[test]
    fn the_newest_sample_wins_across_demands() {
        let t0 = Instant::now();
        let mut state = state();
        let key = PodKey::new("a", "p");
        let (wide, narrow) = (ns("a"), MetricsDemand::Pod(key.clone()));
        let _sub = state.subscribe(vec![wide.clone(), narrow.clone(), MetricsDemand::AllNodes], t0);
        state.plan(t0);
        state.apply(answer(&wide, Ok(pods(100, &[("a", "p", 1)]))), t0, 0, 0.0);
        state.apply(answer(&narrow, Ok(pods(115, &[("a", "p", 2)]))), t0, 0, 0.0);
        state.apply(answer(&MetricsDemand::AllNodes, Ok(nodes(100, &[("n", 5)]))), t0, 0, 0.0);
        assert_eq!(pod_among(&state.demands, state.demands.keys(), &key).map(|pod| pod.usage.cpu_nanos), Some(2));
        assert_eq!(node_among(&state.demands, state.demands.keys(), "n").map(|node| node.usage.cpu_nanos), Some(5));
        assert_eq!(node_among(&state.demands, state.demands.keys(), "m"), None);
    }
}
