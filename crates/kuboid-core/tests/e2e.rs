//! End-to-end tests that drive the engine exactly as the UI does: a provider hands out a
//! connection, `Session::connect`, `discover`, then `watch_table` batches are applied to a
//! `model::TableModel`. The resulting model is compared with an oracle fetched from the mock
//! API server over an independent plain `kube::Client`. Hermetic: everything is on 127.0.0.1.
#![cfg(feature = "mock")]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use kuboid_core::format::{cell_text, parse_rfc3339};
use kuboid_core::kubeconfig::KubeconfigProvider;
use kuboid_core::mock::{Fault, MockCluster, MockConfig, MockProvider};
use kuboid_core::model::{SortKey, TableModel, ViewSpec};
use kuboid_core::object::{KubeObject, ObjectEvent, YamlOptions, to_yaml};
use kuboid_core::provider::{ClusterProvider, ConnectRequest, Connection, ConnectionCleanup, ProviderState};
use kuboid_core::session::Session;
use kuboid_core::types::{
    ApiErrorKind, Cell, ColumnKind, ObjectRef, ResourceType, Scope, StoreEvent, TableQuery, TypeKey, WatchStatus,
};
use kuboid_core::watch::{TableWatch, needs_namespace_scope};
use serde_json::{Value, json};
use tokio::runtime::Handle;

const WAIT: Duration = Duration::from_secs(30);
const TABLE: &str = "application/json;as=Table;v=v1;g=meta.k8s.io";
const JSON: &str = "application/json";

fn key(plural: &str) -> TypeKey {
    match plural {
        "deployments" | "replicasets" | "daemonsets" | "statefulsets" => TypeKey::new("apps", "v1", plural),
        "jobs" | "cronjobs" => TypeKey::new("batch", "v1", plural),
        "rollouts" => TypeKey::new("argoproj.io", "v1alpha1", plural),
        "clusterbackups" => TypeKey::new("demo.kuboid.dev", "v1", plural),
        "customresourcedefinitions" => TypeKey::new("apiextensions.k8s.io", "v1", plural),
        _ => TypeKey::new("", "v1", plural),
    }
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

/// A mock cluster, a session obtained through the real kubeconfig provider, and an independent
/// client used as the oracle.
struct Env {
    cluster: MockCluster,
    session: Session,
    oracle: kube::Client,
    types: Vec<ResourceType>,
    _dir: tempfile::TempDir,
}

impl Env {
    async fn start(config: MockConfig) -> Env {
        let cluster = MockCluster::start(config, &Handle::current()).expect("start mock cluster");
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config");
        let kubeconfig = format!(
            "apiVersion: v1\nkind: Config\ncurrent-context: mock\nclusters:\n- name: local\n  cluster:\n    server: http://{}\n\
             contexts:\n- name: mock\n  context:\n    cluster: local\n    user: tester\n    namespace: kube-system\n\
             - name: other\n  context:\n    cluster: local\n    user: tester\nusers:\n- name: tester\n  user: {{}}\n",
            cluster.addr()
        );
        std::fs::write(&path, kubeconfig).expect("write kubeconfig");

        let provider = KubeconfigProvider::with_path(Handle::current(), &path);
        assert!(matches!(provider.status().await.state, ProviderState::Ready { .. }));
        let entries = provider.list().await.expect("list contexts");
        assert_eq!(entries.iter().map(|e| &*e.id).collect::<Vec<_>>(), ["mock", "other"]);
        let entry = &entries[0];
        assert_eq!((&*entry.title, &*entry.subtitle), ("mock", "tester@local"));
        assert!(entry.tags.iter().any(|tag| &**tag == "current"));
        assert!(provider.options(entry).await.expect("options").is_empty());
        let connection = provider.connect(entry, &ConnectRequest::default()).await.expect("provider connect");
        let session = Session::connect(connection, Handle::current()).await.expect("session connect");
        assert_eq!(&**session.display_name(), "mock");
        assert_eq!(session.default_namespace().map(|ns| &**ns), Some("kube-system"));

        let types = session.discover().await.expect("discovery");
        let oracle = kube::Client::try_from(cluster.kube_config()).expect("oracle client");
        Env { cluster, session, oracle, types, _dir: dir }
    }

    fn ty(&self, plural: &str) -> ResourceType {
        let key = key(plural);
        self.types.iter().find(|t| t.key == key).unwrap_or_else(|| panic!("{key} not discovered")).clone()
    }

    async fn get(&self, path: &str, accept: &str) -> Value {
        let request = http::Request::get(path).header("accept", accept).body(Vec::new()).expect("request");
        let text = self.oracle.request_text(request).await.unwrap_or_else(|e| panic!("oracle GET {path}: {e}"));
        serde_json::from_str(&text).expect("oracle JSON")
    }

    /// What the server says the collection at `path` contains right now.
    async fn expected(&self, path: &str) -> Expected {
        let sep = if path.contains('?') { '&' } else { '?' };
        Expected::from_table(&self.get(&format!("{path}{sep}includeObject=Metadata"), TABLE).await)
    }

    fn watch(&self, plural: &str) -> (TableWatch, TableModel) {
        (self.session.watch_table(&self.ty(plural), Scope::All, TableQuery::default()), TableModel::new())
    }

    /// Pumps until the model equals the server's current content of `path`.
    async fn converge(&self, watch: &mut TableWatch, model: &mut TableModel, path: &str) -> Expected {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let expected = self.expected(path).await;
            // Let everything in flight arrive, then compare; mismatches are retried because
            // the oracle snapshot and the watch are not synchronised.
            settle(watch, model).await;
            match expected.diff(model) {
                Ok(()) => return expected,
                Err(diff) if tokio::time::Instant::now() > deadline => {
                    panic!("model did not converge on {path}: {diff} (status {:?})", model.status())
                }
                Err(_) => {}
            }
        }
    }
}

struct ExpectedRow {
    name: String,
    namespace: Option<String>,
    created: Option<i64>,
    deleting: bool,
    cells: Vec<Value>,
}

struct Expected {
    columns: Vec<String>,
    rows: HashMap<String, ExpectedRow>,
}

impl Expected {
    fn from_table(table: &Value) -> Expected {
        assert_eq!(table["kind"], "Table", "oracle expects a Table");
        let columns = table["columnDefinitions"]
            .as_array()
            .expect("columnDefinitions")
            .iter()
            .map(|c| c["name"].as_str().expect("column name").to_owned())
            .collect();
        let rows = table["rows"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|row| {
                let meta = &row["object"]["metadata"];
                let text = |field: &str| meta[field].as_str().map(str::to_owned);
                let expected = ExpectedRow {
                    name: text("name").expect("name"),
                    namespace: text("namespace"),
                    created: meta["creationTimestamp"].as_str().and_then(parse_rfc3339),
                    deleting: meta["deletionTimestamp"].is_string(),
                    cells: row["cells"].as_array().expect("cells").clone(),
                };
                (text("uid").expect("uid"), expected)
            })
            .collect();
        Expected { columns, rows }
    }

    /// `Ok` when the model holds exactly these rows, cell for cell.
    fn diff(&self, model: &TableModel) -> Result<(), String> {
        let columns = model.columns();
        let headers: Vec<&str> = columns.iter().map(|c| &*c.name).collect();
        if headers != self.columns {
            return Err(format!("columns {headers:?} != {:?}", self.columns));
        }
        if model.len() != self.rows.len() {
            return Err(format!("{} rows != {}", model.len(), self.rows.len()));
        }
        for row in model.rows() {
            let Some(want) = self.rows.get(&*row.uid) else {
                return Err(format!("unexpected row {:?}/{}", row.namespace, row.name));
            };
            let identity = (&*row.name, row.namespace.as_deref(), row.created, row.deleting);
            let wanted = (&*want.name, want.namespace.as_deref(), want.created, want.deleting);
            if identity != wanted {
                return Err(format!("{identity:?} != {wanted:?}"));
            }
            if row.cells.len() != columns.len() {
                return Err(format!("{}: {} cells for {} columns", row.name, row.cells.len(), columns.len()));
            }
            for ((cell, value), column) in row.cells.iter().zip(&want.cells).zip(columns.iter()) {
                let ok = match (column.kind, cell) {
                    // The server prints ages as text ("3d4h"); the client must turn them into
                    // timestamps so they can tick and sort.
                    (ColumnKind::Age, Cell::Time(t)) if &*column.name == "Age" => Some(*t) == want.created,
                    (ColumnKind::Age, Cell::Time(t)) => match value.as_str().and_then(parse_rfc3339) {
                        Some(raw) => raw == *t,
                        None => true,
                    },
                    (ColumnKind::Age, Cell::Empty) => &*column.name != "Age" || want.created.is_none(),
                    (ColumnKind::Age, _) => false,
                    (_, cell) => {
                        let text = match value {
                            Value::Null => String::new(),
                            Value::String(s) => s.clone(),
                            Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
                            other => other.to_string(),
                        };
                        stable(&cell_text(cell, 0)) == stable(&text)
                    }
                };
                if !ok {
                    return Err(format!("{}: column {} is {cell:?}, server sent {value}", row.name, column.name));
                }
            }
        }
        Ok(())
    }
}

/// Blanks the parts of a server-printed cell that depend on when the server printed it
/// (`3 (5m ago)`, a job's running `Duration`): those legitimately differ between two requests.
fn stable(text: &str) -> String {
    let text = match (text.find(" ("), text.ends_with(" ago)")) {
        (Some(at), true) => &text[..at],
        _ => text,
    };
    let duration = text.starts_with(|c: char| c.is_ascii_digit())
        && text.ends_with(['s', 'm', 'h', 'd', 'y'])
        && text.chars().all(|c| c.is_ascii_digit() || "smhdy".contains(c));
    if duration { "<duration>".to_owned() } else { text.to_owned() }
}

async fn next(watch: &mut TableWatch, what: &str) -> Vec<StoreEvent> {
    tokio::time::timeout(WAIT, watch.next_batch())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for: {what}"))
        .unwrap_or_else(|| panic!("watch ended while waiting for: {what}"))
}

/// Applies batches until `done` holds.
async fn pump(watch: &mut TableWatch, model: &mut TableModel, what: &str, done: impl Fn(&TableModel) -> bool) {
    while !done(model) {
        model.apply(next(watch, what).await);
    }
}

fn live(model: &TableModel) -> bool {
    model.has_loaded() && !model.is_loading() && *model.status() == WatchStatus::Live
}

/// Applies whatever arrives until the watch has been quiet for a moment.
async fn settle(watch: &mut TableWatch, model: &mut TableModel) {
    while let Ok(Some(batch)) = tokio::time::timeout(Duration::from_millis(150), watch.next_batch()).await {
        model.apply(batch);
    }
}

fn pod(name: &str, namespace: &str) -> Value {
    json!({
        "metadata": {"name": name, "namespace": namespace, "labels": {"e2e": "yes"}},
        "spec": {"nodeName": "e2e-node", "containers": [{"name": "c", "image": "pause"}]},
        "status": {"phase": "Pending"}
    })
}

fn quiet(config: MockConfig) -> MockConfig {
    MockConfig { churn_per_second: 0.0, ..config }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_type_of_a_small_cluster_converges_with_both_discovery_flavours() {
    let aggregated = Env::start(MockConfig::small()).await;
    let legacy = Env::start(MockConfig { aggregated_discovery: false, ..MockConfig::small() }).await;
    assert_eq!(aggregated.types, legacy.types, "aggregated and legacy discovery agree");
    assert!(aggregated.cluster.request_count("/apis/apps/v1") == 0, "aggregated discovery needs no per-group requests");
    assert!(legacy.cluster.request_count("/apis/apps/v1") > 0, "legacy discovery walks the groups");
    assert!(aggregated.types.iter().all(|t| !t.key.plural.contains('/')), "no subresources");

    for env in [&aggregated, &legacy] {
        // The resource metrics API lists but has no watch and no Table form: it is polled by
        // `kuboid_core::metrics` (tests/metrics_mock.rs), not shown as a live table.
        let polled: Vec<&ResourceType> = env.types.iter().filter(|t| t.listable() && !t.supports("watch")).collect();
        assert!(polled.iter().all(|t| &*t.key.group == "metrics.k8s.io"), "only metrics lack watch");
        assert_eq!(polled.len(), 2, "PodMetrics and NodeMetrics are discovered");
        let listable: Vec<&ResourceType> = env.types.iter().filter(|t| t.listable() && t.supports("watch")).collect();
        assert!(listable.len() >= 17, "all served kinds are discovered: {}", listable.len());
        assert!(env.types.iter().any(|t| !t.listable()), "create-only resources are reported but not listable");
        for ty in listable {
            let mut watch = env.session.watch_table(ty, Scope::All, TableQuery::default());
            let mut model = TableModel::new();
            pump(&mut watch, &mut model, &format!("{} live", ty.key), live).await;
            let expected = env.converge(&mut watch, &mut model, &ty.key.url_path(None)).await;
            assert_eq!(model.len(), env.cluster.object_count(&ty.key), "{}", ty.key);
            let first = if &*ty.key.plural == "events" { "Last Seen" } else { "Name" };
            assert_eq!(&*model.columns()[0].name, first, "{}", ty.key);
            assert_eq!(ty.namespaced, model.rows().iter().all(|r| r.namespace.is_some()), "{}", ty.key);
            assert!(expected.rows.values().all(|r| r.created.is_some()), "{}", ty.key);
        }
    }

    // Pods in detail: identity straight from the plain JSON list, and a typed Age column.
    let env = &aggregated;
    let (mut watch, mut model) = env.watch("pods");
    pump(&mut watch, &mut model, "pods live", live).await;
    let list = env.get("/api/v1/pods", JSON).await;
    let items = list["items"].as_array().expect("items");
    assert_eq!(items.len(), 48);
    for item in items {
        let meta = &item["metadata"];
        let row = model.find(meta["uid"].as_str().expect("uid")).expect("row for every pod");
        assert_eq!(Some(&*row.name), meta["name"].as_str());
        assert_eq!(row.namespace.as_deref(), meta["namespace"].as_str());
        assert_eq!(row.created, meta["creationTimestamp"].as_str().and_then(parse_rfc3339));
    }
    let headers: Vec<&str> = model.default_columns().map(|(_, c)| &*c.name).collect();
    assert_eq!(headers, ["Name", "Ready", "Status", "Restarts", "Age"]);
    assert!(model.wide_columns().any(|(_, c)| &*c.name == "Node"));
    let age = model.column_index("age").expect("Age column");
    assert_eq!(model.columns()[age].kind, ColumnKind::Age);
    assert!(model.rows().iter().all(|r| r.cells[age] == Cell::Time(r.created.expect("created"))));

    // The default view is every row, ordered by namespace then name.
    let view = model.compute_view(&ViewSpec::default());
    assert_eq!(view.len(), 48);
    let order: Vec<_> =
        view.iter().map(|&i| model.row(i as usize).map(|r| (r.namespace.clone(), r.name.clone()))).collect();
    assert!(order.is_sorted());
    let youngest_first = model.compute_view(&ViewSpec { sort: Some((SortKey::Age, false)), ..ViewSpec::default() });
    let ages: Vec<_> = youngest_first.iter().map(|&i| model.row(i as usize).and_then(|r| r.created)).collect();
    assert!(ages.is_sorted_by(|a, b| a >= b));
    assert_eq!(model.namespaces().iter().map(|(_, n)| n).sum::<usize>(), 48);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_20k_pod_cluster_converges_exactly() {
    let env = Env::start(quiet(MockConfig::large())).await;
    let (mut watch, mut model) = env.watch("pods");
    let mut batches = 0;
    let mut largest = 0;
    while !live(&model) {
        let batch = next(&mut watch, "20k pods live").await;
        batches += 1;
        for event in &batch {
            if let StoreEvent::Upsert(rows) = event {
                largest = largest.max(rows.len());
            }
        }
        model.apply(batch);
    }
    assert_eq!(model.len(), 20_400);
    assert!(largest <= 2500, "pages are streamed, not accumulated: {largest}");
    assert!(batches >= 9, "one batch per page: {batches}");
    assert_eq!(env.cluster.list_count(&key("pods")), 9, "20,400 rows: one page of 500, then pages of 2,500");

    env.converge(&mut watch, &mut model, "/api/v1/pods").await;
    let namespaces = model.namespaces();
    assert_eq!(namespaces.len(), 300);
    assert_eq!(namespaces.iter().map(|(_, n)| n).sum::<usize>(), 20_400);
    // Interning: every row of a namespace shares one allocation.
    let mut seen: HashMap<&str, &Arc<str>> = HashMap::new();
    for row in model.rows() {
        let ns = row.namespace.as_ref().expect("namespaced");
        assert!(Arc::ptr_eq(seen.entry(&**ns).or_insert(ns), ns));
    }
    let status = model.column_index("Status").expect("Status");
    let statuses = model.counts_by(status);
    assert!(statuses.len() >= 5 && statuses[0].0.as_ref() == "Running", "{statuses:?}");

    let filtered = model.compute_view(&ViewSpec { text: "kube-system".into(), ..ViewSpec::default() });
    assert!(!filtered.is_empty() && filtered.len() < 20_400);

    // A change in the middle of the big table arrives as a small batch.
    let victim = model.rows()[10_000].clone();
    let namespace = victim.namespace.as_deref();
    env.cluster.delete_object(&key("pods"), namespace, &victim.name).expect("delete");
    pump(&mut watch, &mut model, "deletion", |m| m.find(&victim.uid).is_none()).await;
    assert_eq!(model.len(), 20_399);
    assert_eq!(env.session.stats().relists, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_churn_converges_for_several_types_at_once() {
    let config = MockConfig { churn_per_second: 300.0, namespaces: 8, pods_per_namespace: 40, ..MockConfig::small() };
    let env = Env::start(config).await;
    let plurals = ["pods", "events", "deployments", "configmaps", "namespaces", "nodes", "rollouts"];
    let mut tables: Vec<_> = plurals.iter().map(|plural| (*plural, env.watch(plural))).collect();
    let before = env.cluster.resource_version();
    let churned = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < churned {
        for (_, (watch, model)) in &mut tables {
            model.apply(watch.drain());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    env.cluster.stop_churn();
    let changes = env.cluster.resource_version() - before;
    assert!(changes > 300, "the cluster really churned: {changes} changes");

    for (plural, (watch, model)) in &mut tables {
        pump(watch, model, plural, live).await;
        env.converge(watch, model, &key(plural).url_path(None)).await;
        assert_eq!(model.len(), env.cluster.object_count(&key(plural)), "{plural}");
    }
    let stats = env.session.stats();
    assert_eq!(stats.relists, 0, "churn alone never forces a re-list");
    assert_eq!(stats.active_table_watches, plurals.len());
    assert!(stats.watch_events > 300);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_connections_resume_from_the_last_version_without_relisting() {
    let env = Env::start(MockConfig::small()).await;
    let pods = key("pods");
    let (mut watch, mut model) = env.watch("pods");
    pump(&mut watch, &mut model, "pods live", live).await;
    let lists = env.cluster.list_count(&pods);
    assert_eq!((lists, env.cluster.watch_count(&pods)), (1, 1));

    for round in 0..3 {
        let watches = env.cluster.watch_count(&pods);
        env.cluster.drop_watches();
        // Changes made while the client is (or may be) disconnected must not be lost.
        env.cluster.add_object(&pods, pod(&format!("resumed-{round}"), "default")).expect("add");
        let victim = model.rows()[0].clone();
        env.cluster.delete_object(&pods, victim.namespace.as_deref(), &victim.name).expect("delete");
        pump(&mut watch, &mut model, "reconnect", |m| {
            m.find(&victim.uid).is_none() && m.find_by_name(Some("default"), &format!("resumed-{round}")).is_some()
        })
        .await;
        env.converge(&mut watch, &mut model, "/api/v1/pods").await;
        assert!(env.cluster.watch_count(&pods) > watches, "the watch was re-opened");
        assert_eq!(*model.status(), WatchStatus::Live);
    }
    // Three convergence checks made one oracle list each; the engine made none.
    assert_eq!(env.cluster.list_count(&pods), lists + 3, "resuming must not re-list");
    assert_eq!(env.session.stats().relists, 0);
    assert_eq!(model.len(), 48);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_resource_version_relists_and_prunes_stale_rows() {
    let env = Env::start(MockConfig::small()).await;
    let pods = key("pods");
    let (mut watch, mut model) = env.watch("pods");
    pump(&mut watch, &mut model, "pods live", live).await;
    let lists = env.cluster.list_count(&pods);

    // Take the server away, change the world behind the client's back, and forget history.
    env.cluster.fail_all_requests(Some(Fault::ServerError));
    env.cluster.drop_watches();
    pump(&mut watch, &mut model, "retrying", |m| matches!(m.status(), WatchStatus::Retrying { .. })).await;
    assert_eq!(model.len(), 48, "rows stay visible while the connection is down");
    let stale: Vec<_> = model.rows()[..5].to_vec();
    for row in &stale {
        env.cluster.delete_object(&pods, row.namespace.as_deref(), &row.name).expect("delete");
    }
    env.cluster.add_object(&pods, pod("born-during-outage", "default")).expect("add");
    env.cluster.expire_resource_versions();
    env.cluster.fail_all_requests(None);

    let mut smallest = model.len();
    while !(live(&model) && env.cluster.list_count(&pods) > lists) {
        model.apply(next(&mut watch, "re-list").await);
        smallest = smallest.min(model.len());
        assert!(!matches!(model.status(), WatchStatus::Failed(_)), "410 is handled internally");
    }
    assert!(smallest >= 43, "old rows stay until the re-list completes (saw {smallest})");
    env.converge(&mut watch, &mut model, "/api/v1/pods").await;
    assert!(stale.iter().all(|row| model.find(&row.uid).is_none()), "stale rows are pruned");
    assert!(model.find_by_name(Some("default"), "born-during-outage").is_some());
    assert_eq!(model.len(), 44);
    assert_eq!(env.session.stats().relists, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forbidden_fails_for_good_and_a_namespace_scope_still_works() {
    let env = Env::start(MockConfig::small()).await;
    let pods = env.ty("pods");
    env.cluster.fail_next_list(&pods.key, Fault::Forbidden).expect("fault");
    let mut watch = env.session.watch_table(&pods, Scope::All, TableQuery::default());
    let mut model = TableModel::new();
    pump(&mut watch, &mut model, "failed", |m| matches!(m.status(), WatchStatus::Failed(_))).await;
    let WatchStatus::Failed(error) = model.status().clone() else { unreachable!() };
    assert_eq!((error.kind, error.status), (ApiErrorKind::Forbidden, Some(403)));
    assert!(!error.retryable() && !error.message.is_empty());
    assert!(model.is_empty() && !model.has_loaded());
    assert_eq!(tokio::time::timeout(WAIT, watch.next_batch()).await.expect("ends"), None, "the task stops");
    assert!(watch.is_finished());
    assert!(needs_namespace_scope(&pods, &Scope::All, &error));
    assert!(!needs_namespace_scope(&env.ty("nodes"), &Scope::All, &error));

    env.cluster.reset_counters();
    let scope = Scope::Namespace("kube-system".into());
    let mut watch = env.session.watch_table(&pods, scope, TableQuery::default());
    let mut model = TableModel::new();
    pump(&mut watch, &mut model, "namespaced live", live).await;
    env.converge(&mut watch, &mut model, "/api/v1/namespaces/kube-system/pods").await;
    assert!(!model.is_empty() && model.rows().iter().all(|r| r.namespace.as_deref() == Some("kube-system")));
    assert_eq!(env.cluster.request_count("/api/v1/pods"), 0, "no cluster-wide request");
    assert!(env.cluster.request_count("/api/v1/namespaces/kube-system/pods") >= 2);

    // Only this namespace's changes arrive.
    env.cluster.add_object(&pods.key, pod("elsewhere", "default")).expect("add");
    env.cluster.add_object(&pods.key, pod("here", "kube-system")).expect("add");
    pump(&mut watch, &mut model, "namespaced add", |m| m.find_by_name(Some("kube-system"), "here").is_some()).await;
    env.converge(&mut watch, &mut model, "/api/v1/namespaces/kube-system/pods").await;

    // A namespace scope on a cluster-scoped type is ignored rather than producing a bad URL.
    let mut watch =
        env.session.watch_table(&env.ty("nodes"), Scope::Namespace("kube-system".into()), TableQuery::default());
    let mut model = TableModel::new();
    pump(&mut watch, &mut model, "nodes live", live).await;
    assert_eq!(model.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_table_support_falls_back_to_name_and_age() {
    let env = Env::start(MockConfig { table_support: false, ..MockConfig::small() }).await;
    for plural in ["pods", "nodes", "rollouts"] {
        let (mut watch, mut model) = env.watch(plural);
        pump(&mut watch, &mut model, "fallback live", live).await;
        let columns = model.columns();
        assert_eq!(
            columns.iter().map(|c| (&*c.name, c.kind)).collect::<Vec<_>>(),
            [("Name", ColumnKind::Text), ("Age", ColumnKind::Age)]
        );
        let list = env.get(&key(plural).url_path(None), JSON).await;
        let items = list["items"].as_array().expect("items");
        assert_eq!(model.len(), items.len());
        for item in items {
            let meta = &item["metadata"];
            let row = model.find(meta["uid"].as_str().expect("uid")).expect("row");
            let created = meta["creationTimestamp"].as_str().and_then(parse_rfc3339).expect("created");
            assert_eq!(
                (Some(&*row.name), row.namespace.as_deref()),
                (meta["name"].as_str(), meta["namespace"].as_str())
            );
            assert_eq!(*row.cells, [Cell::Text(row.name.clone()), Cell::Time(created)]);
        }
    }

    // Watch events of plain objects are understood too.
    let (mut watch, mut model) = env.watch("pods");
    pump(&mut watch, &mut model, "fallback live", live).await;
    env.cluster.add_object(&key("pods"), pod("plain", "default")).expect("add");
    pump(&mut watch, &mut model, "plain add", |m| m.find_by_name(Some("default"), "plain").is_some()).await;
    env.cluster.delete_object(&key("pods"), Some("default"), "plain").expect("delete");
    pump(&mut watch, &mut model, "plain delete", |m| m.find_by_name(Some("default"), "plain").is_none()).await;
    assert_eq!(model.len(), 48);
    assert_eq!(env.session.stats().relists, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selectors_filter_lists_and_watches() {
    let env = Env::start(MockConfig::small()).await;
    let pods = env.ty("pods");
    env.cluster.add_object(&pods.key, pod("selected-a", "default")).expect("add");
    env.cluster.add_object(&pods.key, pod("selected-b", "kube-system")).expect("add");

    let query = TableQuery { label_selector: Some("e2e=yes".into()), ..TableQuery::default() };
    let mut watch = env.session.watch_table(&pods, Scope::All, query);
    let mut model = TableModel::new();
    pump(&mut watch, &mut model, "label selector live", live).await;
    env.converge(&mut watch, &mut model, "/api/v1/pods?labelSelector=e2e%3Dyes").await;
    assert_eq!(model.len(), 2);

    // Moving out of / into the selector is a removal / an addition for this table.
    let relabel = |name: &str, value: &str| {
        let value = value.to_owned();
        env.cluster
            .modify_object(&pods.key, Some("default"), name, move |o| o["metadata"]["labels"]["e2e"] = json!(value))
            .expect("modify");
    };
    relabel("selected-a", "no");
    pump(&mut watch, &mut model, "left the selector", |m| m.len() == 1).await;
    relabel("selected-a", "yes");
    pump(&mut watch, &mut model, "re-entered the selector", |m| m.len() == 2).await;
    env.converge(&mut watch, &mut model, "/api/v1/pods?labelSelector=e2e%3Dyes").await;

    let query = TableQuery {
        label_selector: Some("e2e=yes".into()),
        field_selector: Some("spec.nodeName=e2e-node,metadata.namespace!=kube-system".into()),
        ..TableQuery::default()
    };
    let mut watch = env.session.watch_table(&pods, Scope::All, query);
    let mut model = TableModel::new();
    pump(&mut watch, &mut model, "field selector live", live).await;
    assert_eq!(model.rows().iter().map(|r| &*r.name).collect::<Vec<_>>(), ["selected-a"]);

    // A selector the server rejects is a permanent, explained failure — not a retry loop.
    let query = TableQuery { field_selector: Some("spec.bogus=1".into()), ..TableQuery::default() };
    let mut watch = env.session.watch_table(&pods, Scope::All, query);
    let mut model = TableModel::new();
    pump(&mut watch, &mut model, "bad selector", |m| matches!(m.status(), WatchStatus::Failed(_))).await;
    let WatchStatus::Failed(error) = model.status() else { unreachable!() };
    assert_eq!(error.status, Some(400));
    assert!(error.message.contains("spec.bogus"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn objects_get_watch_yaml_and_events() {
    let env = Env::start(MockConfig::small()).await;

    // YAML of real-looking objects parses back to exactly what the server holds.
    for plural in ["pods", "nodes", "secrets", "deployments", "rollouts", "customresourcedefinitions"] {
        let (mut watch, mut model) = env.watch(plural);
        pump(&mut watch, &mut model, plural, live).await;
        let row = &model.rows()[0];
        let reference = ObjectRef { ty: key(plural), namespace: row.namespace.clone(), name: row.name.clone() };
        let object = env.session.get_object(&reference).await.expect("get");
        let stored = env.cluster.object(&key(plural), row.namespace.as_deref(), &row.name).expect("stored");
        assert_eq!(*object.value(), stored, "{plural}: GET returns the stored object");
        assert_eq!(
            (object.uid(), object.name(), object.namespace()),
            (Some(&*row.uid), Some(&*row.name), row.namespace.as_deref())
        );
        assert_eq!(object.creation_timestamp(), row.created);
        let yaml = to_yaml(&object, YamlOptions::default());
        let parsed: Value =
            serde_saphyr::from_str(&yaml).unwrap_or_else(|e| panic!("{plural}: invalid YAML: {e}\n{yaml}"));
        assert_eq!(parsed, stored, "{plural}: YAML round-trips\n{yaml}");
        assert!(yaml.starts_with("apiVersion: "), "{yaml}");
    }

    // An object nobody touched for ages: its own resourceVersion is far outside the server's
    // watch window, so the watch must not start from it (that would be answered 410, forever).
    let nodes = env.ty("nodes");
    let (mut table, mut model) = env.watch("nodes");
    pump(&mut table, &mut model, "nodes", live).await;
    let name = model.rows()[0].name.clone();
    let reference = ObjectRef { ty: nodes.key.clone(), namespace: None, name: name.clone() };
    env.cluster.reset_counters();
    let mut old = env.session.watch_object(&nodes, &reference);
    let mut seen = Vec::new();
    while seen.last() != Some(&ObjectEvent::Status(WatchStatus::Live)) {
        seen.push(tokio::time::timeout(WAIT, old.next()).await.expect("old object").expect("event"));
    }
    assert!(matches!(&seen[..], [ObjectEvent::Status(WatchStatus::Listing), ObjectEvent::Updated(_), _]), "{seen:?}");
    env.cluster
        .modify_object(&nodes.key, None, &name, |o| o["metadata"]["labels"]["touched"] = json!("yes"))
        .expect("modify");
    let ObjectEvent::Updated(touched) = tokio::time::timeout(WAIT, old.next()).await.expect("update").expect("event")
    else {
        panic!("expected the modification")
    };
    assert_eq!(*touched.value(), env.cluster.object(&nodes.key, None, &name).expect("stored"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        (env.cluster.list_count(&nodes.key), env.cluster.watch_count(&nodes.key)),
        (1, 1),
        "one list, one watch"
    );
    assert_eq!(env.session.stats().errors, 0);
    drop(old);

    let pods = env.ty("pods");
    env.cluster.add_object(&pods.key, pod("detail", "default")).expect("add");
    let reference = ObjectRef { ty: pods.key.clone(), namespace: Some("default".into()), name: "detail".into() };
    let mut watch = env.session.watch_object(&pods, &reference);
    let mut latest: Option<Arc<KubeObject>> = None;
    let mut statuses = Vec::new();
    let mut step = async |until: &dyn Fn(Option<&KubeObject>, &[WatchStatus]) -> bool, what: &str| {
        while !until(latest.as_deref(), &statuses) {
            let event = tokio::time::timeout(WAIT, watch.next()).await.unwrap_or_else(|_| panic!("timed out: {what}"));
            match event.unwrap_or_else(|| panic!("object watch ended: {what}")) {
                ObjectEvent::Updated(object) => latest = Some(object),
                ObjectEvent::Deleted => latest = None,
                ObjectEvent::Status(status) => statuses.push(status),
            }
        }
        latest.clone()
    };
    let first =
        step(&|o, s| o.is_some() && s.last() == Some(&WatchStatus::Live), "initial object").await.expect("object");
    // The initial state comes from a list (whose items omit these); they are filled back in.
    assert_eq!((first.api_version(), first.kind()), (Some("v1"), Some("Pod")));
    assert!(to_yaml(&first, YamlOptions::default()).starts_with("apiVersion: v1\nkind: Pod\nmetadata:\n"));
    let phase = |o: Option<&KubeObject>| o.and_then(|o| o.value()["status"]["phase"].as_str().map(str::to_owned));
    assert_eq!(phase(Some(&first)).as_deref(), Some("Pending"));

    let set_phase = |value: &'static str| {
        env.cluster
            .modify_object(&pods.key, Some("default"), "detail", |o| o["status"]["phase"] = json!(value))
            .expect("modify");
    };
    set_phase("Running");
    step(&|o, _| phase(o).as_deref() == Some("Running"), "update").await;
    env.cluster.drop_watches();
    set_phase("Succeeded");
    let last = step(&|o, _| phase(o).as_deref() == Some("Succeeded"), "update after reconnect").await.expect("object");
    assert_eq!(*last.value(), env.cluster.object(&pods.key, Some("default"), "detail").expect("stored"));

    // Events about the object, newest first, with typed timestamps.
    for (name, last_seen) in [("detail.a", "2024-01-01T00:00:00Z"), ("detail.b", "2024-01-03T00:00:00Z")] {
        let event = json!({
            "metadata": {"name": name, "namespace": "default"},
            "involvedObject": {"kind": "Pod", "namespace": "default", "name": "detail", "uid": last.uid()},
            "reason": "Tested", "message": name, "type": "Normal", "count": 1,
            "firstTimestamp": "2024-01-01T00:00:00Z", "lastTimestamp": last_seen
        });
        env.cluster.add_object(&key("events"), event).expect("add event");
    }
    let (columns, rows) = env.session.object_events(&last).await.expect("events");
    assert_eq!(rows.iter().map(|r| &*r.name).collect::<Vec<_>>(), ["detail.b", "detail.a"]);
    let last_seen = columns.iter().position(|c| &*c.name == "Last Seen").expect("Last Seen");
    assert_eq!(columns[last_seen].kind, ColumnKind::Age);
    assert_eq!(rows[0].cells[last_seen], Cell::Time(parse_rfc3339("2024-01-03T00:00:00Z").expect("valid")));

    env.cluster.delete_object(&pods.key, Some("default"), "detail").expect("delete");
    step(&|o, _| o.is_none(), "deletion").await;
    let missing = env.session.get_object(&reference).await.expect_err("404");
    assert_eq!((missing.kind, missing.status), (ApiErrorKind::NotFound, Some(404)));
}

struct CountingCleanup(Arc<AtomicUsize>);

#[async_trait]
impl ConnectionCleanup for CountingCleanup {
    async fn cleanup(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_a_session_runs_cleanup_once_and_stops_every_task() {
    let cluster = MockCluster::start(MockConfig::small(), &Handle::current()).expect("start");
    let cleanups = Arc::new(AtomicUsize::new(0));
    let connection = Connection {
        config: cluster.kube_config(),
        display_name: "mock".into(),
        detail: "test".into(),
        default_namespace: None,
        cleanup: Some(Arc::new(CountingCleanup(cleanups.clone()))),
    };
    let session = Session::connect(connection, Handle::current()).await.expect("connect");
    let types = session.discover().await.expect("discover");
    let find = |plural: &str| types.iter().find(|t| t.key == key(plural)).expect("type").clone();

    let mut tables = Vec::new();
    for plural in ["pods", "nodes", "events", "deployments"] {
        let mut watch = session.watch_table(&find(plural), Scope::All, TableQuery::default());
        let mut model = TableModel::new();
        pump(&mut watch, &mut model, plural, live).await;
        tables.push((watch, model));
    }
    let reference = ObjectRef { ty: key("nodes"), namespace: None, name: tables[1].1.rows()[0].name.clone() };
    let mut object_watch = session.watch_object(&find("nodes"), &reference);
    while !matches!(object_watch.next().await, Some(ObjectEvent::Status(WatchStatus::Live))) {}
    assert_eq!(cluster.active_watches(), 5);
    assert_eq!(cluster.watch_count(&key("nodes")), 2);
    let stats = session.stats();
    assert_eq!((stats.active_table_watches, stats.active_object_watches), (4, 1));
    assert_eq!(cleanups.load(Ordering::SeqCst), 0);

    let clone = session.clone();
    session.close().await;
    clone.close().await;
    session.close().await;
    assert_eq!(cleanups.load(Ordering::SeqCst), 1, "cleanup runs exactly once");
    assert!(session.is_closed() && clone.is_closed());

    for (watch, model) in &mut tables {
        let ended = tokio::time::timeout(WAIT, async {
            while let Some(batch) = watch.next_batch().await {
                model.apply(batch);
            }
        })
        .await;
        assert!(ended.is_ok(), "table watches end");
        assert!(watch.is_finished());
        assert!(!model.is_empty(), "the last rows stay available to the UI");
    }
    let ended = tokio::time::timeout(WAIT, async { while object_watch.next().await.is_some() {} }).await;
    assert!(ended.is_ok(), "object watches end");
    tokio::time::timeout(WAIT, async {
        while cluster.active_watches() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server sees every watch connection close");
    let stats = session.stats();
    assert_eq!((stats.active_table_watches, stats.active_object_watches), (0, 0));

    // Everything started after close fails cleanly instead of hanging.
    let requests = cluster.total_requests();
    assert_eq!(session.discover().await.expect_err("closed").kind, ApiErrorKind::Other);
    assert!(session.get_object(&reference).await.is_err());
    let mut late = session.watch_table(&find("pods"), Scope::All, TableQuery::default());
    assert!(matches!(late.next_batch().await.as_deref(), Some([StoreEvent::Status(WatchStatus::Failed(_))])));
    assert_eq!(late.next_batch().await, None);
    assert_eq!(cluster.total_requests(), requests, "a closed session sends nothing");
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_consumer_gets_the_final_state_from_bounded_batches() {
    let env = Env::start(MockConfig::small()).await;
    let pods = key("pods");
    let (mut watch, mut model) = env.watch("pods");
    pump(&mut watch, &mut model, "pods live", live).await;
    let names: Vec<_> = model.rows().iter().map(|r| (r.namespace.clone(), r.name.clone())).collect();

    // 14,400 modifications plus adds and deletes while the UI is not reading at all.
    const ROUNDS: usize = 300;
    for round in 0..ROUNDS {
        for (namespace, name) in &names {
            env.cluster
                .modify_object(&pods, namespace.as_deref(), name, |o| {
                    o["metadata"]["annotations"] = json!({"round": round.to_string()})
                })
                .expect("modify");
        }
        let short_lived = format!("ephemeral-{round}");
        env.cluster.add_object(&pods, pod(&short_lived, "default")).expect("add");
        env.cluster.delete_object(&pods, Some("default"), &short_lived).expect("delete");
        if round % 50 == 0 {
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }
    env.cluster.add_object(&pods, pod("survivor", "default")).expect("add");
    let gone = names[0].clone();
    env.cluster.delete_object(&pods, gone.0.as_deref(), &gone.1).expect("delete");
    // Give the engine time to read everything the server sent while we still do not consume.
    let events = (ROUNDS * (names.len() + 2)) as u64;
    tokio::time::timeout(WAIT, async {
        while env.session.stats().watch_events < events {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the engine keeps reading while the consumer is idle");

    let (mut batches, mut rows) = (0, 0);
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        while let Ok(Some(batch)) = tokio::time::timeout(Duration::from_millis(200), watch.next_batch()).await {
            batches += 1;
            rows += batch.iter().map(|e| if let StoreEvent::Upsert(rows) = e { rows.len() } else { 0 }).sum::<usize>();
            model.apply(batch);
        }
        match env.expected("/api/v1/pods").await.diff(&model) {
            Ok(()) => break,
            Err(diff) => assert!(tokio::time::Instant::now() < deadline, "final state lost: {diff}"),
        }
    }
    assert_eq!(model.len(), 48);
    assert!(model.find_by_name(Some("default"), "survivor").is_some());
    assert!(model.find_by_name(gone.0.as_deref(), &gone.1).is_none());
    // The channel holds 16 batches and each holds a row at most once, so what was buffered for
    // the idle consumer is bounded by the object count, not by the 14,400 events.
    assert!(batches <= 20, "{batches} batches for {events} events");
    assert!(rows <= 20 * 50, "{rows} buffered rows for {events} events");
    assert_eq!(env.session.stats().relists, 0, "nothing was dropped, so nothing needed a re-list");
    assert_eq!(*model.status(), WatchStatus::Live);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_demo_provider_serves_a_working_cluster_until_the_session_closes() {
    let provider = MockProvider::new(Handle::current());
    assert_eq!((provider.id(), provider.name()), ("demo", "Demo"));
    assert!(matches!(provider.status().await.state, ProviderState::Ready { .. }));
    let entries = provider.list().await.expect("list");
    let entry = entries.iter().find(|e| &*e.id == "demo-small").expect("demo-small");
    let connection = provider.connect(entry, &ConnectRequest::default()).await.expect("connect");
    let address = connection.config.cluster_url.authority().expect("authority").to_string();
    let session = Session::connect(connection, Handle::current()).await.expect("session");
    let types = session.discover().await.expect("discover");
    let pods = types.iter().find(|t| t.key == key("pods")).expect("pods");
    let mut watch = session.watch_table(pods, Scope::All, TableQuery::default());
    let mut model = TableModel::new();
    pump(&mut watch, &mut model, "demo pods", live).await;
    assert!(model.len() >= 40, "{}", model.len());
    assert!(tokio::net::TcpStream::connect(&address).await.is_ok());

    session.close().await;
    assert_eq!(tokio::time::timeout(WAIT, async { while watch.next_batch().await.is_some() {} }).await, Ok(()));
    // The connection's cleanup owns the server: once it ran, nothing listens any more.
    tokio::time::timeout(WAIT, async {
        while tokio::net::TcpStream::connect(&address).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the demo server stops with the session");
}

#[test]
fn the_whole_flow_runs_from_a_non_tokio_executor() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
    let handle = runtime.handle().clone();
    // The UI thread: no tokio context at all, futures driven by a foreign executor.
    let rows = std::thread::spawn(move || {
        futures::executor::block_on(async {
            let provider = MockProvider::new(handle.clone());
            let entries = provider.list().await.expect("list");
            let connection = provider.connect(&entries[0], &ConnectRequest::default()).await.expect("connect");
            let session = Session::connect(connection, handle).await.expect("session");
            let types = session.discover().await.expect("discover");
            let nodes = types.iter().find(|t| t.key == key("nodes")).expect("nodes");
            let mut watch = session.watch_table(nodes, Scope::All, TableQuery::default());
            let mut model = TableModel::new();
            while !live(&model) {
                model.apply(watch.next_batch().await.expect("batch"));
            }
            let reference = ObjectRef { ty: nodes.key.clone(), namespace: None, name: model.rows()[0].name.clone() };
            let object = session.get_object(&reference).await.expect("get");
            assert!(to_yaml(&object, YamlOptions::default()).contains("kind: Node"));
            session.close().await;
            model.len()
        })
    })
    .join()
    .expect("ui thread");
    assert_eq!(rows, 3);
}
