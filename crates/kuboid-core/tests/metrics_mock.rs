//! End-to-end tests of resource metrics (`kuboid_core::metrics`) against the mock API
//! server's `metrics.k8s.io` endpoint. Hermetic: everything runs on 127.0.0.1.
#![cfg(feature = "mock")]

use std::time::{Duration, Instant};

use kuboid_core::metrics::{
    Members, MetricsDemand, MetricsIntervals, MetricsState, MetricsStore, PodKey, SeriesId, SeriesSpec, Support,
    parse_cpu, parse_memory,
};
use kuboid_core::mock::{METRICS_FORBIDDEN_NAMESPACE, MockCluster, MockConfig, MockMetrics};
use kuboid_core::provider::Connection;
use kuboid_core::session::Session;
use kuboid_core::types::{ApiErrorKind, TypeKey};
use serde_json::{Value, json};
use tokio::runtime::Handle;

const WAIT: Duration = Duration::from_secs(20);
/// The narrow interval of every test: 15 s scaled down 250 times. Linger is 40 ms.
const INTERVAL: Duration = Duration::from_millis(60);
/// Long enough for a poll to have happened if one was going to.
const QUIET: Duration = Duration::from_millis(400);
const NS: &str = "default";
const POD_METRICS: &str = "/apis/metrics.k8s.io/v1beta1/pods";

fn pods_key() -> TypeKey {
    TypeKey::new("", "v1", "pods")
}

/// A mock cluster, a session that has run discovery, and its store on short intervals.
async fn start(config: MockConfig) -> (MockCluster, Session, MetricsStore) {
    let cluster = MockCluster::start(config, &Handle::current()).expect("start mock cluster");
    let connection = Connection {
        config: cluster.kube_config(),
        display_name: "mock".into(),
        detail: "test".into(),
        default_namespace: None,
        cleanup: None,
    };
    let session = Session::connect(connection, Handle::current()).await.expect("connect to mock cluster");
    session.discover().await.expect("discovery");
    let store = session.metrics();
    store.set_intervals(MetricsIntervals::scaled_to(INTERVAL));
    (cluster, session, store)
}

/// Polls `check` until it yields something.
async fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn until_state(store: &MetricsStore, demand: &MetricsDemand, what: &str, wanted: impl Fn(&MetricsState) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        let state = store.state(demand);
        if wanted(&state) {
            return;
        }
        assert!(Instant::now() < deadline, "{}: timed out waiting for {what}; it is {state:?}", demand.label());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn ready(store: &MetricsStore, demand: &MetricsDemand) {
    until_state(store, demand, "ready", |state| matches!(state, MetricsState::Ready { .. })).await;
}

/// A pod that has been running for an hour, with one container and known requests.
fn running_pod(name: &str, labels: Value) -> Value {
    json!({
        "metadata": {"name": name, "namespace": NS, "labels": labels, "creationTimestamp": "2020-01-01T00:00:00Z"},
        "spec": {"containers": [{
            "name": "app", "image": "registry.example.com/app:1",
            "resources": {"requests": {"cpu": "200m", "memory": "256Mi"}, "limits": {"memory": "512Mi"}},
        }]},
        "status": {"phase": "Running"},
    })
}

/// Adds running pods named `<prefix>-<n>` until `count` of them are ones the mock's scraper
/// reports (it skips a fixed 2% of all pods by name). Returns their names.
fn add_reporting_pods(cluster: &MockCluster, prefix: &str, labels: &Value, count: usize) -> Vec<String> {
    let mut names = Vec::new();
    for n in 0..count + 4 {
        let name = format!("{prefix}-{n}");
        cluster.add_object(&pods_key(), running_pod(&name, labels.clone())).expect("add pod");
        names.push(name);
    }
    names
}

/// The requests the metrics API has seen once nothing is in flight any more.
async fn settled_requests(cluster: &MockCluster) -> u64 {
    tokio::time::sleep(QUIET).await;
    cluster.metrics_requests()
}

#[tokio::test(flavor = "multi_thread")]
async fn pods_and_nodes_are_polled_and_values_move_between_buckets() {
    let (cluster, session, store) = start(MockConfig::small()).await;
    assert_eq!(store.availability().pods, Support::Served);
    assert_eq!(store.availability().nodes, Support::Served);
    // Nobody asks yet: nothing is requested, and a demand nobody holds is merely loading.
    assert_eq!(settled_requests(&cluster).await, 0);
    assert!(matches!(store.state(&MetricsDemand::AllPods), MetricsState::Loading));

    let names = add_reporting_pods(&cluster, "meter", &json!({"app": "meter"}), 4);
    // Pods the scraper has nothing for: not running, and started a moment ago.
    let mut pending = running_pod("meter-pending", json!({"app": "meter"}));
    pending["status"]["phase"] = json!("Pending");
    cluster.add_object(&pods_key(), pending).expect("add pod");
    let mut young = running_pod("meter-young", json!({"app": "meter"}));
    young["metadata"].as_object_mut().expect("metadata").remove("creationTimestamp");
    cluster.add_object(&pods_key(), young).expect("add pod");

    let _sub = store.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes]);
    ready(&store, &MetricsDemand::AllPods).await;
    ready(&store, &MetricsDemand::AllNodes).await;

    let pods = store.pods(&MetricsDemand::AllPods).expect("pod samples");
    assert!(pods.len() > 4 && pods.containers() >= pods.len(), "{} pods, {} containers", pods.len(), pods.containers());
    assert!(pods.get(NS, "meter-pending").is_none(), "a pending pod has no sample");
    assert!(pods.get(NS, "meter-young").is_none(), "a pod younger than 30 s has no sample");
    assert!(store.pod(&PodKey::new(NS, "meter-pending")).is_none());
    let reporting: Vec<&String> = names.iter().filter(|name| pods.get(NS, name).is_some()).collect();
    assert!(reporting.len() >= 4, "{reporting:?}");
    let name = reporting[0].as_str();
    let before = pods.get(NS, name).expect("sample").clone();
    let app = before.container("app").expect("the container");
    assert_eq!(before.usage, app.usage, "one container: the pod is its sum");
    assert!(app.usage.cpu_nanos > 0 && app.usage.cpu_nanos < 2 * parse_cpu("200m").unwrap_or(0), "{app:?}");
    assert!(
        app.usage.memory_bytes > 0 && app.usage.memory_bytes < parse_memory("512Mi").unwrap_or(0),
        "memory stays under the limit: {app:?}"
    );
    assert!(before.at > 0 && (15_000..15_100).contains(&before.window_ms), "{before:?}");

    // Every generated node reports, between 20% and 85% of what it can allocate.
    let nodes = store.nodes().expect("node samples");
    assert_eq!(nodes.len(), cluster.object_count(&TypeKey::new("", "v1", "nodes")));
    let (node_name, node_sample) =
        nodes.iter().next().map(|(name, sample)| (name.to_string(), *sample)).expect("a node");
    let node = cluster.object(&TypeKey::new("", "v1", "nodes"), None, &node_name).expect("the node");
    let allocatable = |resource: &str, parse: fn(&str) -> Option<u64>| {
        node["status"]["allocatable"][resource].as_str().and_then(parse).expect("allocatable")
    };
    let share = |used: u64, of: u64| used as f64 / of as f64;
    let cpu = share(node_sample.usage.cpu_nanos, allocatable("cpu", parse_cpu));
    let memory = share(node_sample.usage.memory_bytes, allocatable("memory", parse_memory));
    assert!((0.19..=0.86).contains(&cpu) && (0.19..=0.86).contains(&memory), "cpu {cpu} memory {memory}");
    assert_eq!(store.node(&node_name), Some(node_sample));

    // Within a 15-second bucket the answer does not change; in the next one it does.
    let key = PodKey::new(NS, name);
    let mut sub = store.subscribe(vec![MetricsDemand::AllPods]);
    sub.set_series(vec![SeriesSpec { id: SeriesId::new("meter#total"), members: Members::Pod(key.clone()) }]);
    cluster.advance_metrics(15);
    let after = until("a sample from the next bucket", || store.pod(&key).filter(|sample| sample.at > before.at)).await;
    assert_ne!(after.usage, before.usage);
    assert_eq!(after.at - before.at, 15);
    cluster.advance_metrics(15);
    until("two samples of history", || Some(store.history(&SeriesId::new("meter#total"))).filter(|h| h.len() >= 2))
        .await;
    let history = store.history(&SeriesId::new("meter#total"));
    assert!(history.windows(2).all(|pair| pair[0].at < pair[1].at), "oldest first, one per sample: {history:?}");
    assert_eq!(history.last().map(|sample| sample.reporting), Some(1));

    let stats = store.stats();
    assert!(stats.requests >= 3 && stats.bytes > 0 && stats.errors == 0, "{stats:?}");
    // (The clock moved 30 s: the young pod reports by now.)
    let held = store.pods(&MetricsDemand::AllPods).map(|pods| pods.len());
    assert_eq!((Some(stats.pods_held), stats.nodes_held, stats.series), (held, nodes.len(), 1));
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn narrow_demands_ask_for_no_more_than_they_need() {
    let (cluster, session, store) = start(MockConfig::small()).await;
    let names = add_reporting_pods(&cluster, "meter", &json!({"app": "meter"}), 3);
    let mut pending = running_pod("meter-pending", json!({"app": "meter"}));
    pending["status"]["phase"] = json!("Pending");
    cluster.add_object(&pods_key(), pending).expect("add pod");

    let namespace = MetricsDemand::NamespacePods(NS.into());
    let selected = MetricsDemand::SelectedPods { namespace: Some(NS.into()), label_selector: "app=meter".into() };
    let everywhere = MetricsDemand::SelectedPods { namespace: None, label_selector: "app in (meter)".into() };
    let _sub = store.subscribe(vec![namespace.clone(), selected.clone(), everywhere.clone()]);
    for demand in [&namespace, &selected, &everywhere] {
        ready(&store, demand).await;
    }
    let in_namespace = store.pods(&namespace).expect("namespace samples");
    let by_selector = store.pods(&selected).expect("selected samples");
    assert!(in_namespace.len() > by_selector.len(), "the namespace holds the generated pods too");
    assert!(in_namespace.iter().all(|(key_namespace, ..)| key_namespace == NS));
    assert!(by_selector.len() >= 3 && by_selector.len() <= names.len(), "{}", by_selector.len());
    assert!(by_selector.iter().all(|(_, name, _)| name.starts_with("meter-")));
    assert_eq!(store.pods(&everywhere).map(|pods| pods.len()), Some(by_selector.len()));
    assert_eq!(
        cluster.request_count(POD_METRICS),
        store.stats().demands.iter().filter(|d| d.demand == everywhere).map(|d| d.requests).sum::<u64>()
    );
    assert!(cluster.request_count(&format!("/apis/metrics.k8s.io/v1beta1/namespaces/{NS}/pods")) >= 2);

    // One pod: a GET. A pod without a sample answers 404, which is "ready, no value" and not
    // an error; the 404 of an object says nothing about the API.
    let reporting = by_selector.iter().next().map(|(_, name, _)| name.to_string()).expect("a reporting pod");
    let one = MetricsDemand::Pod(PodKey::new(NS, reporting.as_str()));
    let silent = MetricsDemand::Pod(PodKey::new(NS, "meter-pending"));
    let gone = MetricsDemand::Pod(PodKey::new(NS, "no-such-pod"));
    let _pods = store.subscribe(vec![one.clone(), silent.clone(), gone.clone()]);
    for demand in [&one, &silent, &gone] {
        ready(&store, demand).await;
    }
    assert_eq!(store.pods(&one).map(|pods| pods.len()), Some(1));
    assert_eq!(store.pods(&silent).map(|pods| pods.len()), Some(0));
    assert_eq!(store.pods(&gone).map(|pods| pods.len()), Some(0));
    assert!(cluster.request_count(&format!("/apis/metrics.k8s.io/v1beta1/namespaces/{NS}/pods/{reporting}")) >= 1);
    assert_eq!(store.stats().errors, 0);

    // A selector the server refuses is an error that is shown, not retried in a loop.
    let bad = MetricsDemand::SelectedPods { namespace: Some(NS.into()), label_selector: "app in (".into() };
    let _bad = store.subscribe(vec![bad.clone()]);
    until_state(&store, &bad, "refused", |state| matches!(state, MetricsState::Error(_))).await;
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_node_and_pod_requests_and_limits() {
    let (cluster, session, store) = start(MockConfig::small()).await;
    let names = add_reporting_pods(&cluster, "meter", &json!({"app": "meter"}), 2);

    let all = store.subscribe(vec![MetricsDemand::AllNodes]);
    ready(&store, &MetricsDemand::AllNodes).await;
    let name = store.nodes().and_then(|nodes| nodes.iter().next().map(|(name, _)| name.to_string())).expect("a node");
    drop(all);
    let one = MetricsDemand::Node(name.as_str().into());
    let _sub = store.subscribe(vec![one.clone()]);
    ready(&store, &one).await;
    assert!(store.node(&name).is_some());
    assert!(cluster.request_count(&format!("/apis/metrics.k8s.io/v1beta1/nodes/{name}")) >= 1);

    // Requests and limits come from the pod's spec, fetched once when asked for.
    let key = PodKey::new(NS, names[0].as_str());
    assert!(store.budget(&key).is_none());
    store.want_budgets(std::slice::from_ref(&key));
    let budget = until("the pod's requests and limits", || store.budget(&key)).await;
    assert_eq!(budget.total.cpu_request, parse_cpu("200m"));
    assert_eq!(
        (budget.total.memory_request, budget.total.memory_limit),
        (parse_memory("256Mi"), parse_memory("512Mi"))
    );
    assert_eq!(budget.total.cpu_limit, None);
    assert_eq!(budget.container("app").copied(), Some(budget.total));
    let requests = store.stats().budget_requests;
    store.want_budgets(std::slice::from_ref(&key));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(store.stats().budget_requests, requests, "a cached budget is not fetched again");

    // By selector: one list for all of them.
    let keys: Vec<PodKey> = names.iter().map(|name| PodKey::new(NS, name.as_str())).collect();
    store.want_selected_budgets(Some(NS), "app=meter");
    until("every selected pod's budget", || Some(store.budget_sum(&keys)).filter(|(_, known)| *known == keys.len()))
        .await;
    let (sum, _) = store.budget_sum(&keys);
    assert_eq!(sum.cpu_request, parse_cpu("200m").map(|one| one * keys.len() as u64));
    assert!(!store.selected_budgets_skipped(Some(NS), "app=meter"));
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cluster_without_the_api_is_never_asked() {
    let (cluster, session, store) = start(MockConfig { metrics: MockMetrics::Absent, ..MockConfig::small() }).await;
    assert_eq!(store.availability().pods, Support::NotServed);
    let _sub =
        store.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes, MetricsDemand::NamespacePods(NS.into())]);
    assert!(matches!(store.state(&MetricsDemand::AllPods), MetricsState::Unsupported));
    assert!(matches!(store.state(&MetricsDemand::AllNodes), MetricsState::Unsupported));
    store.refresh();
    assert_eq!(settled_requests(&cluster).await, 0, "not in discovery: not one request");

    // metrics-server is installed: the next discovery run finds it and polling starts.
    cluster.set_metrics(MockMetrics::Served);
    session.discover().await.expect("discovery");
    assert_eq!(store.availability().pods, Support::Served);
    ready(&store, &MetricsDemand::AllPods).await;
    ready(&store, &MetricsDemand::AllNodes).await;
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_api_that_goes_away_stops_being_asked_until_refreshed() {
    let (cluster, session, store) = start(MockConfig::small()).await;
    let _sub = store.subscribe(vec![MetricsDemand::AllPods]);
    ready(&store, &MetricsDemand::AllPods).await;

    // Discovery said yes, the collection says 404: unsupported, and left alone.
    cluster.set_metrics(MockMetrics::Absent);
    until_state(&store, &MetricsDemand::AllPods, "unsupported", |state| matches!(state, MetricsState::Unsupported))
        .await;
    let requests = settled_requests(&cluster).await;
    assert_eq!(settled_requests(&cluster).await, requests, "a 404 of the collection is not retried");

    cluster.set_metrics(MockMetrics::Served);
    assert_eq!(settled_requests(&cluster).await, requests, "nor is it noticed on its own");
    store.refresh();
    ready(&store, &MetricsDemand::AllPods).await;
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn forbidden_is_final_until_refreshed() {
    let (cluster, session, store) = start(MockConfig { metrics: MockMetrics::Forbidden, ..MockConfig::small() }).await;
    let namespace = MetricsDemand::NamespacePods(NS.into());
    let mut sub = store.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes, namespace.clone()]);
    for demand in [&MetricsDemand::AllPods, &MetricsDemand::AllNodes, &namespace] {
        until_state(&store, demand, "forbidden", |state| matches!(state, MetricsState::Forbidden)).await;
    }
    assert!(sub.changed().await, "the subscription hears of it");
    let requests = settled_requests(&cluster).await;
    assert_eq!(requests, 3, "one refusal per demand");
    assert_eq!(settled_requests(&cluster).await, requests, "a 403 is not retried");

    // The role was granted: a refresh asks again.
    cluster.set_metrics(MockMetrics::Served);
    store.refresh();
    for demand in [&MetricsDemand::AllPods, &MetricsDemand::AllNodes, &namespace] {
        ready(&store, demand).await;
    }
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_limited_to_namespaces_can_fall_back_to_them() {
    let config = MockConfig { metrics: MockMetrics::ForbiddenClusterWide, ..MockConfig::small() };
    let (cluster, session, store) = start(config).await;
    let mut sub = store.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes]);
    until_state(&store, &MetricsDemand::AllPods, "forbidden", |state| matches!(state, MetricsState::Forbidden)).await;
    until_state(&store, &MetricsDemand::AllNodes, "forbidden", |state| matches!(state, MetricsState::Forbidden)).await;
    assert!(!store.was_ready(&MetricsDemand::AllPods));

    // What a table does next: ask for the namespaces it shows instead.
    let namespace = MetricsDemand::NamespacePods(NS.into());
    let refused = MetricsDemand::NamespacePods(METRICS_FORBIDDEN_NAMESPACE.into());
    sub.set_demands(vec![namespace.clone(), refused.clone()]);
    assert_eq!(sub.demands(), [namespace.clone(), refused.clone()]);
    ready(&store, &namespace).await;
    until_state(&store, &refused, "forbidden", |state| matches!(state, MetricsState::Forbidden)).await;
    assert!(store.pods(&namespace).is_some_and(|pods| !pods.is_empty()));
    assert!(store.pods(&refused).is_none());
    assert!(store.was_ready(&namespace));
    let requests = settled_requests(&cluster).await;
    let cluster_wide = cluster.request_count(POD_METRICS);
    tokio::time::sleep(QUIET).await;
    assert!(cluster.metrics_requests() > requests, "the namespace keeps being polled");
    assert_eq!(cluster.request_count(POD_METRICS), cluster_wide, "the refused demand is not");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_outage_keeps_the_last_values_and_recovers() {
    let (cluster, session, store) = start(MockConfig::small()).await;
    let _sub = store.subscribe(vec![MetricsDemand::AllPods]);
    ready(&store, &MetricsDemand::AllPods).await;
    let held = store.pods(&MetricsDemand::AllPods).map(|pods| pods.len()).expect("samples");

    cluster.set_metrics(MockMetrics::Unavailable);
    until_state(&store, &MetricsDemand::AllPods, "stale", |state| {
        // The session's client retries a 503 by itself, so what the poll sees is its own
        // deadline passing (one second on these intervals).
        matches!(state, MetricsState::Stale { error: Some(error), .. } if error.kind == ApiErrorKind::Timeout)
    })
    .await;
    assert!(store.state(&MetricsDemand::AllPods).has_values());
    assert_eq!(store.pods(&MetricsDemand::AllPods).map(|pods| pods.len()), Some(held), "the last answer stays");
    let failing = cluster.metrics_requests();
    until("a retry", || Some(cluster.metrics_requests()).filter(|now| *now > failing)).await;

    cluster.set_metrics(MockMetrics::Served);
    ready(&store, &MetricsDemand::AllPods).await;
    assert!(store.stats().errors >= 1);

    // With nothing to fall back on it is an error, and still retried.
    let nodes = MetricsDemand::AllNodes;
    cluster.set_metrics(MockMetrics::Unavailable);
    let _nodes = store.subscribe(vec![nodes.clone()]);
    until_state(
        &store,
        &nodes,
        "error",
        |state| matches!(state, MetricsState::Error(error) if error.kind == ApiErrorKind::Timeout),
    )
    .await;
    assert!(!store.state(&nodes).has_values() && store.nodes().is_none());
    cluster.set_metrics(MockMetrics::Served);
    ready(&store, &nodes).await;
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_asked_while_paused_or_unsubscribed() {
    let (cluster, session, store) = start(MockConfig::small()).await;
    let mut sub = store.subscribe(vec![MetricsDemand::AllPods, MetricsDemand::AllNodes]);
    ready(&store, &MetricsDemand::AllPods).await;
    ready(&store, &MetricsDemand::AllNodes).await;
    let polling = cluster.metrics_requests();
    until("more polls", || Some(cluster.metrics_requests()).filter(|now| *now >= polling + 4)).await;

    // Hidden (tab in the background, window inactive): polling stops after the linger.
    sub.set_paused(true);
    assert!(sub.is_paused());
    let paused = settled_requests(&cluster).await;
    assert_eq!(settled_requests(&cluster).await, paused, "paused: the request counter is flat");
    assert_eq!(store.stats().demands.iter().map(|demand| demand.subscribers).sum::<usize>(), 0);
    // The last answer is still there to draw (as stale) when the view comes back.
    assert!(store.pods(&MetricsDemand::AllPods).is_some());

    sub.set_paused(false);
    until("polls after resuming", || Some(cluster.metrics_requests()).filter(|now| *now > paused)).await;
    ready(&store, &MetricsDemand::AllPods).await;

    // Two subscriptions share one poll; the demand lives until the last one goes.
    let other = store.subscribe(vec![MetricsDemand::AllPods]);
    assert_eq!(store.stats().subscriptions, 2);
    drop(sub);
    let shared = cluster.metrics_requests();
    until("polls for the remaining subscriber", || Some(cluster.metrics_requests()).filter(|now| *now > shared)).await;
    drop(other);
    let dropped = settled_requests(&cluster).await;
    assert_eq!(settled_requests(&cluster).await, dropped, "unsubscribed: the request counter is flat");
    assert_eq!(store.stats().subscriptions, 0);
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_session_ends_polling() {
    let (cluster, session, store) = start(MockConfig::small()).await;
    let mut sub = store.subscribe(vec![MetricsDemand::AllPods]);
    ready(&store, &MetricsDemand::AllPods).await;
    assert!(sub.changed().await);

    let waiting = tokio::spawn(async move {
        // Drain what is pending, then wait across the close.
        while sub.changed().await {}
        sub
    });
    session.close().await;
    let mut sub =
        tokio::time::timeout(WAIT, waiting).await.expect("changed() returns once the session is closed").expect("task");
    assert!(!sub.changed().await, "and keeps saying so");
    let closed = settled_requests(&cluster).await;
    assert_eq!(settled_requests(&cluster).await, closed, "closed: the request counter is flat");
    // The subscription can still be used and dropped without harm.
    sub.set_demands(vec![MetricsDemand::AllNodes]);
    sub.set_paused(true);
    drop(sub);
    assert_eq!(cluster.metrics_requests(), closed);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_endpoint_lists_but_does_not_watch() {
    let (cluster, session, _store) = start(MockConfig::small()).await;
    let client = kube::Client::try_from(cluster.kube_config()).expect("client");
    let get = |path: &'static str| {
        let client = client.clone();
        async move { client.request_text(http::Request::get(path).body(Vec::new()).expect("request")).await }
    };
    let list: Value = serde_json::from_str(&get(POD_METRICS).await.expect("list")).expect("JSON");
    assert_eq!(list["kind"], "PodMetricsList");
    assert!(list["items"].as_array().is_some_and(|items| !items.is_empty()));
    for path in ["/apis/metrics.k8s.io/v1beta1/pods?watch=true", "/apis/metrics.k8s.io/v1beta1/nodes?watch=1"] {
        let refused = get(path).await;
        assert!(matches!(&refused, Err(kube::Error::Api(status)) if status.code == 405), "{path}: {refused:?}");
    }
    session.close().await;
}
