//! End-to-end tests of the Kubernetes engine (session, discovery, table watch, object watch)
//! against the in-process mock API server. Hermetic: everything runs on 127.0.0.1.
#![cfg(feature = "mock")]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use kuboid_core::mock::{Fault, MockCluster, MockConfig};
use kuboid_core::object::{ObjectEvent, ObjectWatch, YamlOptions, to_yaml};
use kuboid_core::provider::Connection;
use kuboid_core::session::Session;
use kuboid_core::types::{
    ApiErrorKind, Cell, ColumnDef, ColumnKind, OWNER_COLUMN, OWNER_FORMAT, ObjectRef, ResourceType, Row, Scope,
    StoreEvent, TableQuery, TypeKey, WatchStatus,
};
use kuboid_core::watch::{TableWatch, needs_namespace_scope};
use serde_json::json;
use tokio::runtime::Handle;

const WAIT: Duration = Duration::from_secs(20);

fn pods_key() -> TypeKey {
    TypeKey::new("", "v1", "pods")
}

fn events_key() -> TypeKey {
    TypeKey::new("", "v1", "events")
}

async fn start(config: MockConfig) -> (MockCluster, Session) {
    let cluster = MockCluster::start(config, &Handle::current()).expect("start mock cluster");
    let connection = Connection {
        config: cluster.kube_config(),
        display_name: "mock".into(),
        detail: "test".into(),
        default_namespace: None,
        cleanup: None,
    };
    let session = Session::connect(connection, Handle::current()).await.expect("connect to mock cluster");
    (cluster, session)
}

async fn resource_type(session: &Session, key: &TypeKey) -> ResourceType {
    let types = session.discover().await.expect("discovery");
    types.into_iter().find(|t| t.key == *key).unwrap_or_else(|| panic!("{key} not discovered"))
}

/// A consumer-side store that applies batches exactly as the `StoreEvent` protocol prescribes.
#[derive(Default)]
struct Store {
    columns: Option<Arc<[ColumnDef]>>,
    rows: HashMap<Arc<str>, Row>,
    listing: Option<HashSet<Arc<str>>>,
    statuses: Vec<WatchStatus>,
    lists_started: usize,
    lists_done: usize,
    batches: usize,
    upsert_events: usize,
    largest_upsert: usize,
}

impl Store {
    fn apply(&mut self, batch: Vec<StoreEvent>) {
        self.batches += 1;
        for event in batch {
            match event {
                StoreEvent::Columns(columns) => self.columns = Some(columns),
                StoreEvent::ListStarted => {
                    self.lists_started += 1;
                    self.listing = Some(HashSet::new());
                }
                StoreEvent::Upsert(rows) => {
                    let columns = self.columns.as_ref().expect("Columns must precede the first Upsert").len();
                    self.upsert_events += 1;
                    self.largest_upsert = self.largest_upsert.max(rows.len());
                    for row in rows {
                        assert_eq!(row.cells.len(), columns, "one cell per column");
                        if let Some(seen) = &mut self.listing {
                            seen.insert(row.uid.clone());
                        }
                        self.rows.insert(row.uid.clone(), row);
                    }
                }
                StoreEvent::Remove(uids) => {
                    for uid in uids {
                        self.rows.remove(&uid);
                    }
                }
                StoreEvent::ListDone => {
                    self.lists_done += 1;
                    let seen = self.listing.take().expect("ListDone without ListStarted");
                    self.rows.retain(|uid, _| seen.contains(uid));
                }
                StoreEvent::Status(status) => self.statuses.push(status),
            }
        }
    }

    fn live(&self) -> bool {
        self.statuses.last() == Some(&WatchStatus::Live)
    }

    fn by_name(&self, name: &str) -> Option<&Row> {
        self.rows.values().find(|row| &*row.name == name)
    }

    /// Applies batches until `done` holds; panics when the watch ends or stalls first.
    async fn pump(&mut self, watch: &mut TableWatch, what: &str, done: impl Fn(&Store) -> bool) {
        let result = tokio::time::timeout(WAIT, async {
            while !done(self) {
                let batch = watch.next_batch().await.unwrap_or_else(|| panic!("watch ended while waiting for: {what}"));
                self.apply(batch);
            }
        })
        .await;
        assert!(result.is_ok(), "timed out waiting for: {what} (statuses: {:?})", self.statuses);
    }
}

fn text(row: &Row, columns: &[ColumnDef], column: &str) -> Option<String> {
    let index = columns.iter().position(|c| &*c.name == column).unwrap_or_else(|| panic!("no column {column}"));
    row.cells[index].as_text().map(str::to_owned)
}

fn pod(name: &str, namespace: &str) -> serde_json::Value {
    json!({"metadata": {"name": name, "namespace": namespace}, "spec": {"containers": [{"name": "c", "image": "pause"}]}, "status": {"phase": "Pending"}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_aggregated_and_legacy_agree() {
    let (_aggregated_cluster, aggregated) = start(MockConfig::small()).await;
    let (legacy_cluster, legacy) = start(MockConfig { aggregated_discovery: false, ..MockConfig::small() }).await;
    let from_aggregated = aggregated.discover().await.expect("aggregated discovery");
    let from_legacy = legacy.discover().await.expect("legacy discovery");
    assert_eq!(from_aggregated, from_legacy);
    assert!(legacy_cluster.total_requests() > 3, "legacy discovery fetches each group version");

    let types = from_aggregated;
    assert!(types.iter().all(|t| !t.key.plural.contains('/')), "no subresources");
    let first_named = types.iter().position(|t| !t.key.group.is_empty()).expect("named groups exist");
    assert!(types[..first_named].iter().all(|t| t.key.group.is_empty()), "core group first");
    let groups: Vec<&str> = types[first_named..].iter().map(|t| &*t.key.group).collect();
    assert!(groups.is_sorted(), "groups alphabetical: {groups:?}");
    for pair in types.windows(2) {
        if pair[0].key.group == pair[1].key.group {
            assert!(pair[0].kind <= pair[1].kind, "kinds sorted within a group");
        }
    }
    let unique: HashSet<_> = types.iter().map(|t| (t.key.group.clone(), t.key.plural.clone())).collect();
    assert_eq!(unique.len(), types.len(), "one entry per (group, resource)");

    let pods = types.iter().find(|t| t.key == pods_key()).expect("pods");
    assert!(pods.namespaced && pods.supports("list") && pods.supports("watch"));
    assert!(pods.short_names.iter().any(|s| &**s == "po"));
    let nodes = types.iter().find(|t| &*t.key.plural == "nodes").expect("nodes");
    assert!(!nodes.namespaced);
    assert!(
        types.iter().any(|t| &*t.key.group == "argoproj.io" && &*t.key.plural == "rollouts"),
        "CRDs are discovered"
    );

    // Re-runnable.
    assert_eq!(aggregated.discover().await.expect("second run"), types);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn list_then_watch_delivers_changes() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    assert_eq!((watch.resource_type(), watch.scope()), (&pods, &Scope::All));
    let mut store = Store::default();
    store.pump(&mut watch, "initial list and live watch", |s| s.live()).await;

    assert_eq!(store.statuses, [WatchStatus::Listing, WatchStatus::Live]);
    assert_eq!((store.lists_started, store.lists_done), (1, 1));
    assert_eq!(store.rows.len(), cluster.object_count(&pods_key()));
    let columns = store.columns.clone().expect("columns");
    assert_eq!(&*columns[0].name, "Name");
    let age = columns.iter().position(|c| &*c.name == "Age").expect("Age column");
    assert_eq!(columns[age].kind, ColumnKind::Age);
    for row in store.rows.values() {
        assert!(row.namespace.is_some() && row.created.is_some() && !row.uid.is_empty());
        assert_eq!(row.cells[0], Cell::Text(row.name.clone()));
        assert_eq!(row.cells[age], Cell::Time(row.created.expect("created")), "Age comes from creationTimestamp");
    }
    assert_eq!(session.stats().active_table_watches, 1);
    assert_eq!(cluster.active_watches(), 1);

    // Added.
    cluster.add_object(&pods_key(), pod("fresh-pod", "default")).expect("add");
    store.pump(&mut watch, "added pod", |s| s.by_name("fresh-pod").is_some()).await;
    let added = store.by_name("fresh-pod").expect("row").clone();
    assert_eq!(added.namespace.as_deref(), Some("default"));
    assert!(!added.deleting);

    // Modified.
    cluster
        .modify_object(&pods_key(), Some("default"), "fresh-pod", |object| {
            object["metadata"]["deletionTimestamp"] = json!("2030-01-01T00:00:00Z");
        })
        .expect("modify");
    store.pump(&mut watch, "modified pod", |s| s.by_name("fresh-pod").is_some_and(|r| r.deleting)).await;
    assert_eq!(store.by_name("fresh-pod").expect("row").uid, added.uid);

    // Deleted.
    cluster.delete_object(&pods_key(), Some("default"), "fresh-pod").expect("delete");
    store.pump(&mut watch, "deleted pod", |s| s.by_name("fresh-pod").is_none()).await;
    assert_eq!(store.rows.len(), cluster.object_count(&pods_key()));

    assert_eq!((store.lists_started, cluster.list_count(&pods_key()), cluster.watch_count(&pods_key())), (1, 1, 1));
    let stats = session.stats();
    assert!(stats.watch_events >= 3 && stats.requests >= 4 && stats.bytes_received > 0, "{stats:?}");
    assert_eq!(stats.relists, 0);

    // Dropping the handle stops the task and closes the connection.
    drop(watch);
    tokio::time::timeout(WAIT, async {
        while session.stats().active_table_watches != 0 || cluster.active_watches() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watch task and connection end after drop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_lists_are_paged_and_streamed() {
    let config = MockConfig { pods_per_namespace: 400, ..MockConfig::small() };
    let (cluster, session) = start(config).await;
    let pods = resource_type(&session, &pods_key()).await;
    let total = cluster.object_count(&pods_key());
    assert_eq!(total, 1600);
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "paged list", |s| s.live()).await;
    assert_eq!(store.rows.len(), total);
    assert_eq!(cluster.list_count(&pods_key()), 2, "500 rows first, then pages of 2,500");
    assert_eq!(store.upsert_events, 2, "each page is handed over as it arrives");
    assert_eq!(store.largest_upsert, 1100);
    assert_eq!(store.lists_done, 1);

    // Repeated cell values share one allocation across pages.
    let status =
        store.columns.as_ref().expect("columns").iter().position(|c| &*c.name == "Status").expect("Status column");
    let mut by_value: HashMap<&str, &Arc<str>> = HashMap::new();
    for row in store.rows.values() {
        if let Cell::Text(text) = &row.cells[status] {
            let first = by_value.entry(text).or_insert(text);
            assert!(Arc::ptr_eq(first, text), "status {text:?} is interned");
        }
    }
    assert!(!by_value.is_empty());
}

/// Scale check: ~20k pods across 300 namespaces arrive complete, in order, in one list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_cluster_lists_completely() {
    let (cluster, session) = start(MockConfig::large()).await;
    let pods = resource_type(&session, &pods_key()).await;
    let total = cluster.object_count(&pods_key());
    assert!(total >= 20_000, "{total}");
    let started = std::time::Instant::now();
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "large list", |s| s.live()).await;
    eprintln!("listed {total} pods in {:?} ({} bytes)", started.elapsed(), session.stats().bytes_received);
    assert_eq!(store.rows.len(), total);
    assert_eq!(store.upsert_events, 1 + (total - 500).div_ceil(2500));
    let namespaces: HashSet<_> = store.rows.values().filter_map(|r| r.namespace.clone()).collect();
    assert_eq!(namespaces.len(), cluster.config().namespaces);
    // Namespaces are interned: one allocation per namespace, not per row.
    let mut canonical: HashMap<&str, &Arc<str>> = HashMap::new();
    for namespace in store.rows.values().filter_map(|r| r.namespace.as_ref()) {
        let first = canonical.entry(namespace).or_insert(namespace);
        assert!(Arc::ptr_eq(first, namespace));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bursts_are_coalesced_and_slow_consumers_lose_nothing() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "initial list", |s| s.live()).await;
    let names: Vec<(String, String)> = store
        .rows
        .values()
        .map(|r| (r.namespace.as_deref().unwrap_or_default().to_owned(), r.name.to_string()))
        .collect();
    let batches_before = store.batches;

    // 6000 modifications while nobody reads. Every pod's final state has a deletionTimestamp
    // exactly when its index is even; an extra pod is created and deleted along the way.
    cluster.add_object(&pods_key(), pod("ephemeral", "default")).expect("add");
    for round in 0..125 {
        for (index, (namespace, name)) in names.iter().enumerate() {
            let terminating = round == 124 && index % 2 == 0;
            cluster
                .modify_object(&pods_key(), Some(namespace), name, |object| {
                    object["metadata"]["annotations"] = json!({"round": round.to_string()});
                    if terminating {
                        object["metadata"]["deletionTimestamp"] = json!("2030-01-01T00:00:00Z");
                    }
                })
                .expect("modify");
        }
        if round % 25 == 0 {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    cluster.delete_object(&pods_key(), Some("default"), "ephemeral").expect("delete");
    cluster.add_object(&pods_key(), pod("sentinel", "default")).expect("add");

    store.pump(&mut watch, "sentinel after the burst", |s| s.by_name("sentinel").is_some()).await;
    let batches = store.batches - batches_before;
    assert!(batches <= 40, "6000 events must arrive coalesced, got {batches} batches");
    assert!(store.by_name("ephemeral").is_none());
    assert_eq!(store.rows.len(), names.len() + 1);
    for (index, (_, name)) in names.iter().enumerate() {
        let row = store.by_name(name).expect("row survives");
        assert_eq!(row.deleting, index % 2 == 0, "{name} must show its final state");
    }
    assert_eq!(store.lists_started, 1, "no re-list was needed");
    assert!(session.stats().watch_events >= 6000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_connections_resume_without_relisting() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "initial list", |s| s.live()).await;

    cluster.drop_watches();
    // Changes made while the stream is down are replayed from the last resource version.
    cluster.add_object(&pods_key(), pod("during-outage", "default")).expect("add");
    let victim = store.rows.values().next().expect("a pod").clone();
    cluster.delete_object(&pods_key(), victim.namespace.as_deref(), &victim.name).expect("delete");
    store
        .pump(&mut watch, "replayed changes", |s| {
            s.by_name("during-outage").is_some() && !s.rows.contains_key(&victim.uid)
        })
        .await;

    assert_eq!(store.lists_started, 1, "resumed, not re-listed");
    assert_eq!(cluster.list_count(&pods_key()), 1);
    assert!(cluster.watch_count(&pods_key()) >= 2);
    assert_eq!(session.stats().relists, 0);
    assert!(store.statuses.iter().all(|s| !matches!(s, WatchStatus::Failed(_))));
    assert!(store.live());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_resource_versions_trigger_a_relist() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "initial list", |s| s.live()).await;
    let victim = store.rows.values().next().expect("a pod").clone();

    // The deletion happens in a gap the watch can never replay: only the re-list reveals it.
    cluster.drop_watches();
    cluster.delete_object(&pods_key(), victim.namespace.as_deref(), &victim.name).expect("delete");
    cluster.expire_resource_versions();
    store.pump(&mut watch, "re-list after 410", |s| s.lists_done == 2 && s.live()).await;

    assert!(!store.rows.contains_key(&victim.uid), "ListDone prunes rows the re-list did not see");
    assert_eq!(store.rows.len(), cluster.object_count(&pods_key()));
    assert_eq!(session.stats().relists, 1);
    assert!(store.statuses.iter().all(|s| !matches!(s, WatchStatus::Failed(_))), "{:?}", store.statuses);
    let listing = store.statuses.iter().filter(|s| **s == WatchStatus::Listing).count();
    assert_eq!(listing, 2, "{:?}", store.statuses);

    // Still live afterwards.
    cluster.add_object(&pods_key(), pod("after-relist", "default")).expect("add");
    store.pump(&mut watch, "event after re-list", |s| s.by_name("after-relist").is_some()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forbidden_lists_fail_permanently_and_distinguishably() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    cluster.fail_next_list(&pods_key(), Fault::Forbidden).expect("fault");
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "failure", |s| matches!(s.statuses.last(), Some(WatchStatus::Failed(_)))).await;

    let [WatchStatus::Listing, WatchStatus::Failed(error)] = &store.statuses[..] else {
        panic!("unexpected statuses: {:?}", store.statuses)
    };
    assert_eq!((error.kind, error.status), (ApiErrorKind::Forbidden, Some(403)));
    assert!(error.message.contains("forbidden"), "{}", error.message);
    assert!(needs_namespace_scope(&pods, watch.scope(), error));
    assert!(store.rows.is_empty() && store.lists_done == 0);
    // The task has stopped: the stream ends instead of retrying.
    assert_eq!(tokio::time::timeout(WAIT, watch.next_batch()).await.expect("stream ends"), None);
    assert!(watch.is_finished());
    assert_eq!(cluster.list_count(&pods_key()), 1);

    // The namespaced watch the UI can offer instead works.
    let mut scoped = session.watch_table(&pods, Scope::Namespace("default".into()), TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut scoped, "namespaced list", |s| s.live()).await;
    assert!(!store.rows.is_empty());
    assert!(store.rows.values().all(|r| r.namespace.as_deref() == Some("default")));
    assert!(store.rows.len() < cluster.object_count(&pods_key()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transient_failures_back_off_and_recover() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    cluster.fail_next_list(&pods_key(), Fault::ServerError).expect("fault");
    cluster.fail_next_watch(&pods_key(), Fault::ServerError).expect("fault");
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "recovery", |s| s.live()).await;

    let retries: Vec<_> = store
        .statuses
        .iter()
        .filter_map(|s| match s {
            WatchStatus::Retrying { error, attempt, retry_in } => Some((error.status, *attempt, *retry_in)),
            _ => None,
        })
        .collect();
    assert_eq!(retries.len(), 2, "{:?}", store.statuses);
    assert!(retries.iter().all(|(status, _, retry_in)| *status == Some(500) && *retry_in <= Duration::from_secs(1)));
    assert_eq!(retries[0].1, 1, "first failure is attempt 1");
    // A list that succeeds proves little (a broken stream falls back to one every time); the
    // backoff is only reset by a stream that stayed up.
    assert_eq!(retries[1].1, 2, "the backoff keeps escalating until a stream proves healthy");
    assert_eq!(store.rows.len(), cluster.object_count(&pods_key()));
    assert_eq!(store.lists_done, 1, "the failed watch open resumes without another list");
    assert!(session.stats().errors >= 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unauthorized_watch_fails_after_the_list() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    cluster.fail_next_watch(&pods_key(), Fault::Unauthorized).expect("fault");
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "failure", |s| matches!(s.statuses.last(), Some(WatchStatus::Failed(_)))).await;
    let Some(WatchStatus::Failed(error)) = store.statuses.last() else { panic!("failed") };
    assert_eq!((error.kind, error.status), (ApiErrorKind::Unauthorized, Some(401)));
    // The rows from the completed list stay with the consumer.
    assert_eq!((store.lists_done, store.rows.len()), (1, cluster.object_count(&pods_key())));
    assert_eq!(tokio::time::timeout(WAIT, watch.next_batch()).await.expect("stream ends"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn servers_without_table_support_fall_back_to_name_and_age() {
    let (cluster, session) = start(MockConfig { table_support: false, ..MockConfig::small() }).await;
    let pods = resource_type(&session, &pods_key()).await;
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "plain list", |s| s.live()).await;

    let columns = store.columns.clone().expect("columns");
    assert_eq!(
        columns.iter().map(|c| (&*c.name, c.kind)).collect::<Vec<_>>(),
        [("Name", ColumnKind::Text), ("Age", ColumnKind::Age)]
    );
    assert_eq!(store.rows.len(), cluster.object_count(&pods_key()));
    for row in store.rows.values() {
        assert_eq!(row.cells[..], [Cell::Text(row.name.clone()), Cell::Time(row.created.expect("created"))]);
        assert!(row.namespace.is_some());
    }

    cluster.add_object(&pods_key(), pod("plain-pod", "default")).expect("add");
    store.pump(&mut watch, "plain ADDED", |s| s.by_name("plain-pod").is_some()).await;
    cluster.delete_object(&pods_key(), Some("default"), "plain-pod").expect("delete");
    store.pump(&mut watch, "plain DELETED", |s| s.by_name("plain-pod").is_none()).await;
    assert_eq!(store.lists_started, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selectors_and_cluster_scoped_types() {
    let (cluster, session) = start(MockConfig::small()).await;
    let types = session.discover().await.expect("discovery");
    let pods = types.iter().find(|t| t.key == pods_key()).expect("pods");
    let nodes = types.iter().find(|t| &*t.key.plural == "nodes" && t.key.group.is_empty()).expect("nodes");

    let target = {
        let mut all = session.watch_table(pods, Scope::All, TableQuery::default());
        let mut store = Store::default();
        store.pump(&mut all, "list", |s| s.live()).await;
        store.rows.values().next().expect("a pod").clone()
    };
    let query = TableQuery { field_selector: Some(format!("metadata.name={}", target.name)), ..TableQuery::default() };
    let mut watch = session.watch_table(pods, Scope::Namespace(target.namespace.clone().expect("namespace")), query);
    let mut store = Store::default();
    store.pump(&mut watch, "selected list", |s| s.live()).await;
    assert_eq!(store.rows.keys().collect::<Vec<_>>(), [&target.uid]);

    // A namespace scope on a cluster-scoped type is ignored rather than producing a bad URL.
    let mut watch = session.watch_table(nodes, Scope::Namespace("default".into()), TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "nodes", |s| s.live()).await;
    assert_eq!(store.rows.len(), cluster.config().nodes);
    assert!(store.rows.values().all(|r| r.namespace.is_none()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn event_tables_have_live_last_seen() {
    let (_cluster, session) = start(MockConfig::small()).await;
    let events = resource_type(&session, &events_key()).await;
    let mut watch = session.watch_table(&events, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "events", |s| s.live()).await;
    let columns = store.columns.clone().expect("columns");
    let last_seen = columns.iter().position(|c| &*c.name == "Last Seen").expect("Last Seen");
    assert_eq!(columns[last_seen].kind, ColumnKind::Age);
    assert!(!store.rows.is_empty());
    assert!(store.rows.values().all(|r| matches!(r.cells[last_seen], Cell::Time(_))));
}

async fn next_object_event(watch: &mut ObjectWatch) -> ObjectEvent {
    tokio::time::timeout(WAIT, watch.next()).await.expect("object event in time").expect("object watch still running")
}

/// Skips status events and returns the next object change.
async fn next_change(watch: &mut ObjectWatch) -> ObjectEvent {
    loop {
        match next_object_event(watch).await {
            ObjectEvent::Status(WatchStatus::Failed(error)) => panic!("object watch failed: {error:?}"),
            ObjectEvent::Status(_) => {}
            change => return change,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn objects_get_watch_yaml_and_events() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    cluster.add_object(&pods_key(), pod("detail-pod", "default")).expect("add");
    let reference = ObjectRef { ty: pods_key(), namespace: Some("default".into()), name: "detail-pod".into() };

    let object = session.get_object(&reference).await.expect("get");
    assert_eq!((object.kind(), object.name(), object.namespace()), (Some("Pod"), Some("detail-pod"), Some("default")));
    let uid = object.uid().expect("uid").to_owned();
    assert!(object.creation_timestamp().is_some());
    let yaml = to_yaml(&object, YamlOptions { hide_managed_fields: true, decode_secrets: false });
    assert!(yaml.contains("apiVersion: v1\nkind: Pod\n"), "{yaml}");
    assert!(yaml.contains("metadata:\n  name: detail-pod\n  namespace: default\n"), "{yaml}");

    let missing = ObjectRef { name: "no-such-pod".into(), ..reference.clone() };
    let error = session.get_object(&missing).await.expect_err("404");
    assert_eq!((error.kind, error.status), (ApiErrorKind::NotFound, Some(404)));

    // Events about the object, newest first.
    for (name, last) in [
        ("detail-pod.old", "2024-01-01T00:00:00Z"),
        ("detail-pod.new", "2024-01-02T00:00:00Z"),
        ("detail-pod.mid", "2024-01-01T12:00:00Z"),
    ] {
        let event = json!({
            "metadata": {"name": name, "namespace": "default"},
            "involvedObject": {"kind": "Pod", "namespace": "default", "name": "detail-pod", "uid": uid},
            "reason": "Tested", "message": name, "type": "Normal", "count": 1,
            "firstTimestamp": "2024-01-01T00:00:00Z", "lastTimestamp": last
        });
        cluster.add_object(&events_key(), event).expect("add event");
    }
    let (columns, rows) = session.object_events(&object).await.expect("events");
    let last_seen = columns.iter().position(|c| &*c.name == "Last Seen").expect("Last Seen");
    assert_eq!(columns[last_seen].kind, ColumnKind::Age);
    assert_eq!(
        rows.iter().map(|r| &*r.name).collect::<Vec<_>>(),
        ["detail-pod.new", "detail-pod.mid", "detail-pod.old"]
    );
    assert!(rows.iter().all(|r| r.cells.len() == columns.len()));

    // Live view of the object.
    let mut watch = session.watch_object(&pods, &reference);
    assert_eq!(next_object_event(&mut watch).await, ObjectEvent::Status(WatchStatus::Listing));
    let ObjectEvent::Updated(first) = next_change(&mut watch).await else { panic!("initial state") };
    assert_eq!(first.uid(), Some(uid.as_str()));
    assert_eq!(session.stats().active_object_watches, 1);

    cluster
        .modify_object(&pods_key(), Some("default"), "detail-pod", |object| {
            object["status"]["phase"] = json!("Running")
        })
        .expect("modify");
    let updated = loop {
        let ObjectEvent::Updated(object) = next_change(&mut watch).await else { panic!("update") };
        if object.value()["status"]["phase"] == "Running" {
            break object;
        }
    };
    assert_ne!(updated.resource_version(), first.resource_version());

    // A dropped connection is resumed; the next change still arrives.
    cluster.drop_watches();
    cluster
        .modify_object(&pods_key(), Some("default"), "detail-pod", |object| {
            object["status"]["phase"] = json!("Succeeded")
        })
        .expect("modify");
    loop {
        let ObjectEvent::Updated(object) = next_change(&mut watch).await else { panic!("update") };
        if object.value()["status"]["phase"] == "Succeeded" {
            break;
        }
    }

    cluster.delete_object(&pods_key(), Some("default"), "detail-pod").expect("delete");
    assert_eq!(next_change(&mut watch).await, ObjectEvent::Deleted);

    // The watch survives the deletion and notices a new object of the same name.
    cluster.add_object(&pods_key(), pod("detail-pod", "default")).expect("re-add");
    let ObjectEvent::Updated(recreated) = next_change(&mut watch).await else { panic!("recreated") };
    assert_ne!(recreated.uid(), Some(uid.as_str()));

    drop(watch);
    tokio::time::timeout(WAIT, async {
        while session.stats().active_object_watches != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("object watch ends after drop");

    // Watching something that does not exist reports Deleted and keeps waiting for it.
    let mut watch = session.watch_object(&pods, &missing);
    assert_eq!(next_change(&mut watch).await, ObjectEvent::Deleted);
    cluster.add_object(&pods_key(), pod("no-such-pod", "default")).expect("add");
    assert!(matches!(next_change(&mut watch).await, ObjectEvent::Updated(_)));
}

/// Names are data: some kinds allow characters that would end the path or start a query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn object_names_are_escaped_in_urls() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    cluster.add_object(&pods_key(), pod("team", "default")).expect("add");
    for name in ["team?admin", "a#b", "my role", "sp\u{e9}cial&x+1;y"] {
        cluster.add_object(&pods_key(), pod(name, "default")).expect("add");
        let reference = ObjectRef { ty: pods_key(), namespace: Some("default".into()), name: name.into() };
        let object = session.get_object(&reference).await.unwrap_or_else(|e| panic!("get {name:?}: {e:?}"));
        assert_eq!(object.name(), Some(name), "the object that was asked for, not a prefix of its name");

        let mut watch = session.watch_object(&pods, &reference);
        let ObjectEvent::Updated(first) = next_change(&mut watch).await else { panic!("{name:?} initial state") };
        assert_eq!((first.name(), first.uid()), (Some(name), object.uid()));
    }
    let missing = ObjectRef { ty: pods_key(), namespace: Some("default".into()), name: "team?nope".into() };
    assert_eq!(session.get_object(&missing).await.expect_err("404").kind, ApiErrorKind::NotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn object_watch_reports_permanent_failures() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    let reference = ObjectRef { ty: pods_key(), namespace: Some("default".into()), name: "whatever".into() };
    cluster.fail_all_requests(Some(Fault::Forbidden));
    let mut watch = session.watch_object(&pods, &reference);
    assert_eq!(next_object_event(&mut watch).await, ObjectEvent::Status(WatchStatus::Listing));
    let ObjectEvent::Status(WatchStatus::Failed(error)) = next_object_event(&mut watch).await else { panic!("failed") };
    assert_eq!(error.kind, ApiErrorKind::Forbidden);
    assert_eq!(tokio::time::timeout(WAIT, watch.next()).await.expect("stream ends"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_session_ends_everything() {
    let (cluster, session) = start(MockConfig::small()).await;
    let pods = resource_type(&session, &pods_key()).await;
    let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut store = Store::default();
    store.pump(&mut watch, "initial list", |s| s.live()).await;
    let reference = ObjectRef {
        ty: pods_key(),
        namespace: store.rows.values().next().and_then(|r| r.namespace.clone()),
        name: store.rows.values().next().expect("pod").name.clone(),
    };
    let mut object_watch = session.watch_object(&pods, &reference);
    assert!(matches!(next_change(&mut object_watch).await, ObjectEvent::Updated(_)));

    session.clone().close().await;
    assert!(session.is_closed());
    let ended = tokio::time::timeout(WAIT, async {
        while watch.next_batch().await.is_some() {}
        while object_watch.next().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "watches end when the session closes");
    let stats = session.stats();
    assert_eq!((stats.active_table_watches, stats.active_object_watches), (0, 0));
    tokio::time::timeout(WAIT, async {
        while cluster.active_watches() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("connections are closed");

    // Everything started afterwards fails cleanly.
    assert_eq!(session.discover().await.expect_err("closed").kind, ApiErrorKind::Other);
    assert!(session.get_object(&reference).await.is_err());
    let mut late = session.watch_table(&pods, Scope::All, TableQuery::default());
    assert!(matches!(late.next_batch().await.as_deref(), Some([StoreEvent::Status(WatchStatus::Failed(_))])));
    assert_eq!(late.next_batch().await, None);
    let mut late = session.watch_object(&pods, &reference);
    assert!(matches!(late.next().await, Some(ObjectEvent::Status(WatchStatus::Failed(_)))));
    assert_eq!(late.next().await, None);
}

/// The UI awaits the engine from GPUI's executor, not from tokio: nothing here may need a
/// tokio context on the calling thread.
#[test]
fn everything_is_awaitable_outside_tokio() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
    let handle = runtime.handle().clone();
    let cluster = MockCluster::start(MockConfig::small(), &handle).expect("start mock cluster");
    let connection = Connection {
        config: cluster.kube_config(),
        display_name: "mock".into(),
        detail: "test".into(),
        default_namespace: None,
        cleanup: None,
    };
    // A plain thread with a non-tokio executor.
    let outcome = std::thread::spawn(move || {
        futures::executor::block_on(async move {
            let session = Session::connect(connection, handle).await.expect("connect");
            let types = session.discover().await.expect("discover");
            let pods = types.iter().find(|t| t.key == pods_key()).expect("pods").clone();
            let mut watch = session.watch_table(&pods, Scope::All, TableQuery::default());
            let mut store = Store::default();
            while !store.live() {
                store.apply(watch.next_batch().await.expect("watch running"));
            }
            assert!(watch.try_next_batch().is_none() && watch.drain().is_empty());
            let row = store.rows.values().next().expect("a pod").clone();
            let reference = ObjectRef { ty: pods_key(), namespace: row.namespace.clone(), name: row.name.clone() };
            let object = session.get_object(&reference).await.expect("get");
            let (_columns, _rows) = session.object_events(&object).await.expect("events");
            let mut object_watch = session.watch_object(&pods, &reference);
            loop {
                if let Some(ObjectEvent::Updated(_)) = object_watch.next().await {
                    break;
                }
            }
            let _ = object_watch.try_next();
            session.close().await;
            store.rows.len()
        })
    })
    .join()
    .expect("non-tokio thread finished without panicking");
    assert_eq!(outcome, cluster.object_count(&pods_key()));
}

/// The related-resource queries of a detail page: children by owner uid (filtered by the
/// engine, the server has no such selector), siblings by label with the label captured as a
/// column, and a single object by name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_and_label_column_queries_follow_an_opensearch_cluster() {
    const CLUSTER: &str = "opster.io/opensearch-cluster";
    const POOL: &str = "opster.io/opensearch-nodepool";
    let (cluster, session) = start(MockConfig { opensearch_clusters: 1, ..MockConfig::small() }).await;
    let ns = "default";
    let scope = || Scope::Namespace(ns.into());
    let sets_key = TypeKey::new("apps", "v1", "statefulsets");
    let pods = resource_type(&session, &pods_key()).await;
    let sets = resource_type(&session, &sets_key).await;
    let owner = cluster
        .object(&TypeKey::new("opensearch.opster.io", "v1", "opensearchclusters"), Some(ns), "search-main")
        .expect("the OpenSearch cluster");
    let owner_uid: Arc<str> = owner["metadata"]["uid"].as_str().expect("uid").into();

    // The namespace's StatefulSets with their owners and pool label as columns: the cluster's
    // children are the rows whose owner cell names it. Nothing is filtered by the engine, so
    // every page looking for children in this namespace shares the watch.
    let query = TableQuery { owner_column: true, label_columns: vec![POOL.into()], ..TableQuery::default() };
    let mut watch = session.watch_table(&sets, scope(), query);
    let mut owned = Store::default();
    owned.pump(&mut watch, "StatefulSets with owners", |s| s.live()).await;
    let columns = owned.columns.clone().expect("columns");
    let last = columns.last().expect("columns");
    assert_eq!((&*last.name, &*last.format), (OWNER_COLUMN, OWNER_FORMAT), "after the label columns");
    let children_of = |store: &Store, columns: &[ColumnDef], uid: &str| -> Vec<String> {
        let mut names: Vec<String> = store
            .rows
            .values()
            .filter(|row| text(row, columns, OWNER_COLUMN).is_some_and(|owners| owners.split(' ').any(|o| o == uid)))
            .map(|row| row.name.to_string())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        children_of(&owned, &columns, &owner_uid),
        ["search-main-masters-green", "search-main-nodes-green"],
        "only the cluster's StatefulSets, not the namespace's others"
    );
    let masters_row = owned.by_name("search-main-masters-green").expect("row");
    assert_eq!(text(masters_row, &columns, POOL).as_deref(), Some("masters"));
    assert!(owned.rows.len() > 2, "the whole namespace is listed once");

    // The pods of one StatefulSet, following a child that appears later.
    let masters = cluster.object(&sets_key, Some(ns), "search-main-masters-green").expect("StatefulSet");
    let masters_uid: Arc<str> = masters["metadata"]["uid"].as_str().expect("uid").into();
    let query = TableQuery { owner_column: true, ..TableQuery::default() };
    let mut watch = session.watch_table(&pods, scope(), query);
    let mut children = Store::default();
    children.pump(&mut watch, "pods with owners", |s| s.live()).await;
    let columns = children.columns.clone().expect("columns");
    assert_eq!(
        children_of(&children, &columns, &masters_uid),
        ["search-main-masters-green-0", "search-main-masters-green-1", "search-main-masters-green-2"]
    );
    let mut child = pod("search-main-masters-green-3", ns);
    child["metadata"]["ownerReferences"] = json!([{"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "search-main-masters-green", "uid": &*masters_uid}]);
    cluster.add_object(&pods_key(), child).expect("add child");
    cluster.add_object(&pods_key(), pod("unrelated", ns)).expect("add stranger");
    children.pump(&mut watch, "the new child", |s| s.by_name("search-main-masters-green-3").is_some()).await;
    assert_eq!(children_of(&children, &columns, &masters_uid).len(), 4);
    cluster.delete_object(&pods_key(), Some(ns), "search-main-masters-green-3").expect("delete child");
    children.pump(&mut watch, "the child going away", |s| s.by_name("search-main-masters-green-3").is_none()).await;
    assert_eq!(children_of(&children, &columns, &masters_uid).len(), 3);

    // Pods by label, the label values captured as columns.
    let query = TableQuery {
        label_selector: Some(format!("{CLUSTER}=search-main")),
        label_columns: vec![POOL.into(), "no-such-label".into()],
        ..TableQuery::default()
    };
    let mut watch = session.watch_table(&pods, scope(), query);
    let mut labelled = Store::default();
    labelled.pump(&mut watch, "pods by label", |s| s.live()).await;
    let columns = labelled.columns.clone().expect("columns");
    assert_eq!(labelled.rows.len(), 6);
    let pool = columns.iter().position(|c| &*c.name == POOL).expect("label column");
    assert!(pool > columns.iter().position(|c| &*c.name == "Status").expect("Status"), "after the server's columns");
    for row in labelled.rows.values() {
        let expected = if row.name.contains("-masters-") { "masters" } else { "nodes" };
        assert_eq!(text(row, &columns, POOL).as_deref(), Some(expected), "{}", row.name);
        assert_eq!(text(row, &columns, "no-such-label"), None, "a missing label is an empty cell");
    }

    // One object by name, with a label column.
    let query = TableQuery {
        field_selector: Some("metadata.name=search-main-nodes-green-1".to_owned()),
        label_columns: vec![POOL.into()],
        ..TableQuery::default()
    };
    let mut watch = session.watch_table(&pods, scope(), query);
    let mut single = Store::default();
    single.pump(&mut watch, "one pod by name", |s| s.live()).await;
    let columns = single.columns.clone().expect("columns");
    assert_eq!(single.rows.len(), 1);
    let row = single.by_name("search-main-nodes-green-1").expect("the pod");
    assert_eq!(text(row, &columns, POOL).as_deref(), Some("nodes"));
}
