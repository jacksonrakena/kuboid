//! The built-in pages resolved against the in-process mock API server: what a page plans is
//! run as real Table watches (label and field selectors on the server, owner filtering and
//! label columns in the engine), and the page is built from the rows that come back. This
//! is the same loop the app's resolver runs, without the UI.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Handle;

use super::testing::{NOW, dump};
use super::{Page, PageContext, PageRegistry, RelatedData, RelatedQuery, RelatedSet, SetState, resolve_type};
use crate::mock::{MockCluster, MockConfig};
use crate::provider::Connection;
use crate::session::Session;
use crate::types::{ColumnDef, ObjectRef, ResourceType, Row, StoreEvent, TypeKey, WatchStatus};

struct Loaded {
    ty: Option<ResourceType>,
    state: SetState,
    columns: Arc<[ColumnDef]>,
    rows: Vec<Row>,
}

struct Env {
    _cluster: MockCluster,
    session: Session,
    types: Vec<ResourceType>,
}

impl Env {
    async fn start(config: MockConfig) -> Self {
        let cluster =
            MockCluster::start(MockConfig { base_time: Some(NOW), ..config }, &Handle::current()).expect("mock");
        let connection = Connection {
            config: cluster.kube_config(),
            display_name: "mock".into(),
            detail: "test".into(),
            default_namespace: None,
            cleanup: None,
        };
        let session = Session::connect(connection, Handle::current()).await.expect("connect");
        let types = session.discover().await.expect("discovery");
        Self { _cluster: cluster, session, types }
    }

    /// Runs the watches of one query until each is live and merges their rows.
    async fn load(&self, query: &RelatedQuery) -> Loaded {
        let mut loaded = Loaded { ty: None, state: SetState::Ready, columns: Arc::from([]), rows: Vec::new() };
        let Some(ty) = resolve_type(&self.types, &query.target) else { return loaded };
        loaded.ty = Some(ty.clone());
        for (scope, table_query) in query.watches(ty) {
            let mut watch = self.session.watch_table(ty, scope, table_query);
            let mut rows: HashMap<Arc<str>, Row> = HashMap::new();
            let outcome = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    for event in watch.next_batch().await.expect("the watch keeps running") {
                        match event {
                            StoreEvent::Columns(columns) => loaded.columns = columns,
                            StoreEvent::Upsert(batch) => {
                                rows.extend(batch.into_iter().map(|row| (row.uid.clone(), row)))
                            }
                            StoreEvent::Remove(uids) => uids.iter().for_each(|uid| drop(rows.remove(uid))),
                            StoreEvent::Status(WatchStatus::Live) => return None,
                            StoreEvent::Status(WatchStatus::Failed(error)) => return Some(error),
                            _ => {}
                        }
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the watch of {} never became live", query.id));
            if let Some(error) = outcome {
                loaded.state = SetState::Failed(error.message.as_str().into());
            }
            loaded.rows.extend(rows.into_values());
        }
        loaded.rows.sort_by(|a, b| a.name.cmp(&b.name));
        loaded
    }

    /// The page of one object, resolved the way the app resolves it. Also returns the ids of
    /// the queries the page planned.
    async fn page(&self, key: TypeKey, namespace: Option<&str>, name: &str) -> (Page, Vec<String>) {
        let ty = self.types.iter().find(|ty| ty.key == key).unwrap_or_else(|| panic!("{key} not discovered"));
        let reference = ObjectRef { ty: key, namespace: namespace.map(Arc::from), name: name.into() };
        let object = self.session.get_object(&reference).await.expect("the object");
        let registry = PageRegistry::builtin();
        let spec = registry.page_for(ty);
        let cx = PageContext { ty, types: &self.types, now: NOW, object_name: name };
        let queries = spec.queries(&object, &cx);
        let mut loaded = Vec::new();
        for query in &queries {
            loaded.push(self.load(query).await);
        }
        let sets = queries
            .iter()
            .zip(&loaded)
            .map(|(query, loaded)| RelatedSet {
                query,
                ty: loaded.ty.as_ref(),
                state: loaded.state.clone(),
                columns: &loaded.columns,
                rows: loaded.rows.iter().collect(),
            })
            .collect();
        let page = spec.build(&object, &RelatedData { sets }, &cx);
        (page, queries.iter().map(|query| query.id.to_string()).collect())
    }
}

fn opensearch() -> TypeKey {
    TypeKey::new("opensearch.opster.io", "v1", "opensearchclusters")
}

fn key(group: &str, plural: &str) -> TypeKey {
    TypeKey::new(group, "v1", plural)
}

/// Asserts that every needle is a substring of the page's dump.
#[track_caller]
fn assert_shows(page: &Page, needles: &[&str]) {
    let text = dump(page);
    for needle in needles {
        assert!(text.contains(needle), "the page does not show {needle:?}:\n{text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_opensearch_page_finds_what_belongs_to_a_cluster() {
    let env = Env::start(MockConfig { opensearch_clusters: 2, ..MockConfig::small() }).await;

    // A healthy cluster: pods and claims by label, StatefulSets, services, ConfigMap and Job
    // by owner; the namespace's other workloads never show up.
    let (page, ids) = env.page(opensearch(), Some("default"), "search-main").await;
    assert_eq!(
        ids,
        [
            "pods",
            "statefulsets",
            "services",
            "pvcs",
            "deployments",
            "config",
            "secrets",
            "budgets",
            "jobs",
            "pods_blue",
            "pods_green"
        ]
    );
    assert_shows(
        &page,
        &[
            "source: builtin:opensearch/opensearchcluster.yaml",
            "badges: [green good] [RUNNING good]\n",
            "Pods 6/6 ready (good) -> pods · StatefulSets 2/2 ready (good) -> statefulsets · Volume claims 6/6 ready (good) -> pvcs",
            "| `masters` | cluster_manager | 3/3 good | 3/3 good | - | ->search-main-masters-green (good) | ->opensearch-masters (neutral) | 3/3 good |",
            "| `masters` | 3 | 20Gi | ->gp3 |",
            "| `nodes` | data, ingest | 3/3 good | 3/3 good | - | ->search-main-nodes-green (good) | ->opensearch-nodes (neutral) | 3/3 good |",
            "| `nodes` | 3 | 200Gi | ->gp3 |",
            "  Nodes in the cluster 6/6 good\n",
            "  Service: ->opensearch\n",
            "  Credentials: ->search-main-dashboards-credentials\n",
            "== pods: Pods (related) [6/6 ready good]\n",
            "  -- masters 3/3 ready\n  [Running good] search-main-masters-green-0 ",
            "== services: Services (related) [5 neutral]\n",
            "  [ neutral] search-main-discovery  ClusterIP | None | 9300/TCP\n",
            "== pvcs: Volume claims (related) [6/6 ready good] collapsed\n",
            "  [Bound good] data-search-main-nodes-green-2  Bound | 200Gi | gp3\n",
            "  [ neutral] search-main-config  1\n",
            "  [Complete good] search-main-securityconfig-update  Complete | 1/1 | 42s\n",
        ],
    );
    let pods = page.related("pods").expect("the pods list");
    assert_eq!(pods.items().count(), 6, "only the cluster's pods, not the 12 others in the namespace");
    // The disruption budget the operator makes for the cluster is found by owner.
    assert_eq!(page.related("budgets").map(|budgets| budgets.items().count()), Some(1));
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);

    // A cluster with a crash-looping data pod: the pool, its StatefulSet and the header say so.
    let (page, _) = env.page(opensearch(), Some("kube-system"), "logs").await;
    assert_shows(
        &page,
        &[
            "badges: [yellow warn] [RUNNING good] [Unstable warn]\n",
            "Nodes 5 (neutral) · Pods 5/6 ready (bad) -> pods · StatefulSets 1/2 ready (warn) -> statefulsets",
            "| `masters` | cluster_manager | 3/3 good | 3/3 good | - | ->logs-masters-green (good) | ->opensearch-masters (neutral) | 3/3 good |",
            "| `nodes` | data, ingest | 2/3 bad | 2/3 bad | - | ->logs-nodes-green (warn) | ->opensearch-nodes (neutral) | 3/3 good |",
            "  -- nodes 2/3 ready\n  [CrashLoopBackOff bad] logs-nodes-green-1  6/7 | CrashLoopBackOff |",
            "  [2/3 warn] logs-nodes-green  2/3\n",
        ],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owners_children_and_single_objects_resolve() {
    let env = Env::start(MockConfig { opensearch_clusters: 2, ..MockConfig::small() }).await;

    // A StatefulSet of the cluster: its pods by its selector and by owner uid, the claims made
    // from its claim template by the selector alone, and its owner by name.
    let (page, ids) = env.page(key("apps", "statefulsets"), Some("default"), "search-main-nodes-green").await;
    assert_eq!(ids, ["pods", "pvcs", "services", "autoscalers", "owners/0"]);
    assert_shows(
        &page,
        &[
            "source: builtin:workloads/statefulset.yaml\n",
            "badges: [Complete good]\n",
            "Pods 3/3 ready (good) -> pods · Volume claims 3/3 ready (good) -> pvcs",
            "  Owners: ->OpenSearchCluster/search-main (good)\n",
            "  [Running good] search-main-nodes-green-0 ",
            "  [Bound good] data-search-main-nodes-green-2  Bound | 200Gi | gp3\n",
        ],
    );
    assert_eq!(page.related("pods").expect("pods").items().count(), 3);
    assert_eq!(page.related("pvcs").expect("claims").items().count(), 3);

    // A pod: its node and its owner are single objects watched by name, and their state
    // colours the links.
    let (page, ids) = env.page(key("", "pods"), Some("kube-system"), "logs-nodes-green-1").await;
    assert_eq!(ids, ["pvcs", "configmaps", "secrets", "services", "node", "owners/0"]);
    assert_shows(
        &page,
        &[
            "source: builtin:pods_nodes/pod.yaml\n",
            "badges: [CrashLoopBackOff bad]\n",
            "  Owners: ->StatefulSet/logs-nodes-green (warn)\n",
            "  Node: ->ip-10-",
            ".compute.internal (good)\n",
            "| `opensearch` | `registry.example.com/opensearch:2.17.1` | [Waiting: CrashLoopBackOff bad] | No |",
            "| Error · exit 1 |",
        ],
    );

    // A Deployment: ReplicaSets by owner uid, pods by the Deployment's own selector.
    let (page, ids) = env.page(key("apps", "deployments"), Some("default"), "api-gateway").await;
    assert_eq!(ids, ["replicasets", "pods", "services", "autoscalers"]);
    let replicas = page.related("pods").expect("the pods list").items().count();
    assert!(
        replicas > 0
            && page.related("pods").expect("pods").items().all(|pod| pod.target.name.starts_with("api-gateway-"))
    );
    assert_shows(
        &page,
        &[
            "source: builtin:workloads/deployment.yaml\n",
            "  -- Current revision 1\n",
            "== rollout: Rollout (progress)\n",
        ],
    );
    assert_eq!(page.related("replicasets").expect("ReplicaSets").items().count(), 1);

    // A Secret: its type and key names with sizes, never a value.
    let (page, _) = env.page(key("", "secrets"), Some("default"), "search-main-dashboards-credentials").await;
    let text = dump(&page);
    assert!(
        text.contains("source: builtin:config_storage/secret.yaml\n") && text.contains("  Type: `Opaque`\n"),
        "{text}"
    );
    assert!(
        !text.contains("ZGVtbw") && !text.contains("cmVkYWN0ZWQ"),
        "a Secret's data never enters the page:\n{text}"
    );
}

// -- workloads pages ---------------------------------------------------------------------------

/// Every workload page against the mock's `default` namespace: one Deployment (with its
/// ReplicaSet and Service), one StatefulSet with claims, one DaemonSet, one CronJob and its Job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_workload_pages_resolve() {
    let env = Env::start(MockConfig::small()).await;
    let names = |page: &Page, id: &str| -> Vec<String> {
        page.related(id).map(|view| view.items().map(|item| item.target.name.to_string()).collect()).unwrap_or_default()
    };

    // Deployment: of the namespace's Services and autoscalers only the ones that target it.
    let (page, _) = env.page(key("apps", "deployments"), Some("default"), "api-gateway").await;
    assert_eq!(names(&page, "services"), ["api-gateway"], "{}", dump(&page));
    assert_eq!(names(&page, "autoscalers"), ["api-gateway"], "{}", dump(&page));
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    assert_shows(
        &page,
        &[
            "== template: Pod template (fields)\n  Service account: ->api-gateway\n",
            "| `api-gateway` | `ghcr.io/acme/api-gateway:",
        ],
    );

    // Its ReplicaSet: the Deployment as the live owner, the same pods through the narrower
    // selector.
    let replicaset = names(&page, "replicasets").pop().expect("one ReplicaSet");
    let pods = names(&page, "pods");
    let (page, ids) = env.page(key("apps", "replicasets"), Some("default"), &replicaset).await;
    assert_eq!(ids, ["pods", "owners/0"]);
    assert_eq!(names(&page, "pods"), pods);
    assert_shows(&page, &["source: builtin:workloads/replicaset.yaml\n", "  Owners: ->Deployment/api-gateway ("]);

    // StatefulSet: pods named by ordinal, and the claim made from its template (found by the
    // selector's label; it has no owner).
    let (page, ids) = env.page(key("apps", "statefulsets"), Some("default"), "postgres").await;
    assert_eq!(ids, ["pods", "pvcs", "services", "autoscalers"]);
    assert!(!names(&page, "pods").is_empty() && names(&page, "pods").iter().all(|pod| pod.starts_with("postgres-")));
    assert_eq!(names(&page, "pvcs"), ["data-postgres-0"]);
    assert_shows(
        &page,
        &[
            "source: builtin:workloads/statefulset.yaml\n",
            "  Governing service: ->postgres\n",
            "  | `data` | 10Gi | ->gp3 | ReadWriteOnce |\n",
        ],
    );

    // DaemonSet.
    let (page, ids) = env.page(key("apps", "daemonsets"), Some("default"), "node-exporter").await;
    assert_eq!(ids, ["pods", "services"]);
    assert!(
        !names(&page, "pods").is_empty() && names(&page, "pods").iter().all(|pod| pod.starts_with("node-exporter-"))
    );
    assert_shows(
        &page,
        &["source: builtin:workloads/daemonset.yaml\n", "== rollout: Rollout (progress)\n  Scheduled "],
    );

    // CronJob: the Job it owns, and that Job's pods and owner.
    let (page, ids) = env.page(key("batch", "cronjobs"), Some("default"), "db-backup").await;
    assert_eq!(ids, ["jobs"]);
    let jobs = names(&page, "jobs");
    assert_eq!(jobs.len(), 1, "{}", dump(&page));
    assert_shows(
        &page,
        &["source: builtin:workloads/cronjob.yaml\n", " · Last job ", " -> jobs\n", "  Restart policy: OnFailure\n"],
    );
    let (page, ids) = env.page(key("batch", "jobs"), Some("default"), &jobs[0]).await;
    assert_eq!(ids, ["pods", "owners/0"]);
    assert!(!names(&page, "pods").is_empty() && names(&page, "pods").iter().all(|pod| pod.starts_with(&jobs[0])));
    assert_shows(
        &page,
        &["source: builtin:workloads/job.yaml\n", "  Owners: ->CronJob/db-backup (", "stats: Succeeded "],
    );
}

// -- networking pages (begin) -------------------------------------------------------------------

/// Names of the items the related section `id` lists.
fn listed(page: &Page, id: &str) -> Vec<String> {
    page.related(id).map(|view| view.items().map(|item| item.target.name.to_string()).collect()).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_networking_pages_resolve_against_the_mock() {
    let env = Env::start(MockConfig::small()).await;
    let networking = |plural: &str| key("networking.k8s.io", plural);

    // Service: its pods by selector, its EndpointSlice by the service-name label, and the
    // namespace's Ingresses.
    let (page, ids) = env.page(key("", "services"), Some("default"), "api-gateway").await;
    assert_eq!(ids, ["pods", "slices", "ingresses"]);
    let pods = listed(&page, "pods");
    assert!(!pods.is_empty() && pods.iter().all(|pod| pod.starts_with("api-gateway-")), "{}", dump(&page));
    let slices = listed(&page, "slices");
    assert_eq!(slices.len(), 1, "{}", dump(&page));
    assert_eq!(listed(&page, "ingresses"), ["api-gateway"]);
    assert_shows(
        &page,
        &[
            "source: builtin:networking/service.yaml\n",
            "badges: [ClusterIP neutral]\n",
            " · Ports 80 (neutral) · Pods ",
            "  Selector: app.kubernetes.io/name=api-gateway\n",
            "  | `http` | 80 | TCP | 8080 | - | - |\n",
            // The pod list shows the Table API's wide IP column.
            " | Running | 10.",
        ],
    );

    // EndpointSlice: one endpoint per pod that has an address, linked to that pod; the owning
    // Service is resolved.
    let (page, ids) = env.page(key("discovery.k8s.io", "endpointslices"), Some("default"), &slices[0]).await;
    assert_eq!(ids, ["owners/0"]);
    let Some(super::SectionBody::Table(endpoints)) = page.section("endpoints").map(|section| &section.body) else {
        panic!("no endpoints table:\n{}", dump(&page));
    };
    let mut targets: Vec<String> = endpoints
        .rows
        .iter()
        .filter_map(|row| {
            row[4].first_link().and_then(|link| link.target.as_ref()).map(|target| target.name.to_string())
        })
        .collect();
    targets.sort();
    let mut expected = pods.clone();
    expected.sort();
    assert_eq!(targets, expected, "the endpoints are the Service's pods:\n{}", dump(&page));
    assert_shows(
        &page,
        &[
            "source: builtin:networking/endpointslice.yaml\n",
            "stats: Service api-gateway (neutral) · Address type IPv4 (neutral)\n",
            "  Owners: ->Service/api-gateway (",
            "  Service: ->api-gateway (neutral)\n",
            "  | `http` | 8080 | TCP | - |\n",
        ],
    );
    let ready = endpoints.rows.iter().filter(|row| super::testing::value(&row[1]) == "[Yes good]").count();
    assert_eq!(page.header.badges[0].text.as_ref(), format!("{ready}/{} ready", endpoints.rows.len()));

    // Ingress: the backend Services and the TLS Secret by name.
    let (page, ids) = env.page(networking("ingresses"), Some("default"), "api-gateway").await;
    assert_eq!(ids, ["services", "secrets", "class"]);
    assert_eq!(listed(&page, "services"), ["api-gateway", "auth-service"]);
    assert_eq!(listed(&page, "secrets"), ["api-gateway-tls"]);
    assert_shows(
        &page,
        &[
            "source: builtin:networking/ingress.yaml\n",
            "stats: Class nginx (neutral) · Hosts api-gateway.default.example.com (neutral)",
            " · Backend services 2 (neutral) -> services\n",
            "  | `api-gateway.default.example.com` | `/` | Prefix | ->api-gateway (neutral) | 80 | [TLS good] |\n",
            "  | `api-gateway.default.example.com` | `/api` | Prefix | ->auth-service (neutral) | http | [TLS good] |\n",
            "  | api-gateway.default.example.com | ->api-gateway-tls (neutral) |\n",
            "  [ neutral] api-gateway-tls  kubernetes.io/tls\n",
        ],
    );

    // NetworkPolicy: the pods its selector matches; a default-deny policy lists none.
    let (page, ids) = env.page(networking("networkpolicies"), Some("default"), "allow-api-gateway").await;
    assert_eq!(ids, ["pods"]);
    assert_eq!(listed(&page, "pods").len(), pods.len());
    assert_shows(
        &page,
        &[
            "source: builtin:networking/networkpolicy.yaml\n",
            "badges: [Ingress neutral] [Egress neutral]\n",
            "stats: Affected pods ",
            "  Applies to: `Pods app.kubernetes.io/name=api-gateway`\n",
            "  | 1 | Pods app.kubernetes.io/name=auth-service, Namespaces kubernetes.io/metadata.name=kube-system | `TCP 8080` |\n",
            "  | 2 | 10.0.0.0/8 except 10.255.0.0/16 | `TCP 443` |\n",
        ],
    );
    let (page, _) = env.page(networking("networkpolicies"), Some("default"), "default-deny-ingress").await;
    assert!(page.section("pods").is_none(), "{}", dump(&page));
    assert_shows(
        &page,
        &[
            "badges: [Denies all ingress warn]\n",
            "  info: Applies to every pod in default\n",
            "  Inbound: [All denied warn]\n",
        ],
    );
}

// -- networking pages (end) ---------------------------------------------------------------------

// -- pods_nodes pages ---------------------------------------------------------------------------

/// A Deployment's pod (its controller chain, the Services selecting it, what it mounts) and the
/// node it runs on (its pods through one `spec.nodeName` field selector).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_pod_and_node_pages_resolve() {
    let env = Env::start(MockConfig::small()).await;
    let (deployment, _) = env.page(key("apps", "deployments"), Some("default"), "api-gateway").await;
    let pods = deployment.related("pods").expect("the pods of the deployment");
    let pod = pods.items().find(|pod| &*pod.status.text == "Running").expect("a running pod").target.name.clone();

    let (page, ids) = env.page(key("", "pods"), Some("default"), &pod).await;
    assert_eq!(ids, ["pvcs", "configmaps", "secrets", "services", "node", "owners/0", "controller"]);
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    assert_shows(
        &page,
        &[
            "source: builtin:pods_nodes/pod.yaml\n",
            "badges: [Running good]\n",
            "stats: Containers ",
            // The Deployment is found by the name of the ReplicaSet, the ReplicaSet by owner.
            "  Controlled by: ->Deployment/api-gateway (",
            "), ->ReplicaSet/api-gateway-",
            "Liveness: HTTP :http/healthz every 10s, Readiness: HTTP :http/ready every 5s |\n",
            // Mounted objects exist in the namespace: links carry their status.
            "| Config map | ->api-gateway-config (neutral) | ",
            "| Secret | ->api-gateway-tls (neutral) | ",
            "| Projected | Service account token, ->kube-root-ca.crt, Downward API | ",
            "== configmaps: Config maps (related) [1 neutral]\n",
            // Of the namespace's Services, the one whose selector matches the pod's labels.
            "== services: Services selecting this pod (related) [1 neutral]\n",
        ],
    );
    let services = page.related("services").expect("the selecting services");
    assert_eq!(services.items().map(|item| &*item.target.name).collect::<Vec<_>>(), ["api-gateway"]);

    // The node of that pod: only the pods bound to it, from every namespace.
    let super::SectionBody::Fields(fields) = &page.section("pod").expect("the pod section").body else {
        panic!("fields")
    };
    let node = fields.iter().find(|field| &*field.label == "Node").and_then(|field| field.value.first_link());
    let node = node.expect("a link to the node").text.clone();
    let (page, ids) = env.page(key("", "nodes"), None, &node).await;
    assert_eq!(ids, ["pods"]);
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    assert_shows(
        &page,
        &[
            "source: builtin:pods_nodes/node.yaml\n",
            "stats: Roles ",
            " · Pods ",
            "  | Memory | 61.3 GiB | 61.3 GiB |\n",
            "== pod-slots: Pod slots (progress)\n  Pods ",
            "/110 neutral\n",
            "  Kubelet: `v1.35.0`\n",
        ],
    );
    let on_node = page.related("pods").expect("the pods of the node");
    assert!(on_node.items().any(|item| item.target.name == pod && item.target.namespace.as_deref() == Some("default")));
    let total = on_node.rollup.total;
    assert!(total > 0 && total < 48, "{total} of the cluster's 48 pods run on one of its 3 nodes");
    let namespaces: std::collections::BTreeSet<&str> = on_node.items().map(|item| &*item.cells[0]).collect();
    assert!(namespaces.len() > 1, "pods of several namespaces, each labelled: {namespaces:?}");
}

// -- pods_nodes pages (end) ---------------------------------------------------------------------

// -- config & storage pages --------------------------------------------------------------------

/// The config and storage pages against the mock's `default` namespace: a claim with its
/// volume, class and pod; an autoscaler and its target; a budget and a service account with
/// their pods; the namespace with everything in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_config_and_storage_pages_resolve() {
    let env = Env::start(MockConfig::small()).await;
    let names = |page: &Page, id: &str| -> Vec<String> {
        page.related(id).map(|view| view.items().map(|item| item.target.name.to_string()).collect()).unwrap_or_default()
    };

    // A StatefulSet's claim: the volume and the class by name (cluster-scoped), and the pod
    // the claim was made for, found by its name among three guesses.
    let (page, ids) = env.page(key("", "persistentvolumeclaims"), Some("default"), "data-postgres-0").await;
    assert_eq!(ids, ["pods", "volume", "storageclass"]);
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    assert_shows(
        &page,
        &[
            "source: builtin:config_storage/persistentvolumeclaim.yaml\nbadges: [Bound good]\n",
            "  Storage class: ->gp3 (neutral)\n",
            "== pods: Pods (matched by name) (related) [1/1 ready good]\n",
        ],
    );
    assert_eq!(names(&page, "pods"), ["postgres-0"]);
    let volume = names(&page, "volume").pop().expect("the bound volume");
    assert!(dump(&page).contains(&format!("  Volume: ->{volume} (good)\n")), "{}", dump(&page));

    // That volume: back to the claim in its namespace, and what it is made of.
    let (page, ids) = env.page(key("", "persistentvolumes"), None, &volume).await;
    assert_eq!(ids, ["claim", "storageclass"]);
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    assert_shows(
        &page,
        &[
            "source: builtin:config_storage/persistentvolume.yaml\nbadges: [Bound good]\n",
            "  Claim: ->data-postgres-0 (good)\n  Claim namespace: ->default\n",
            "== source: Source (fields)\n  Type: CSI\n  Driver: `ebs.csi.aws.com`\n",
            "  [Bound good] data-postgres-0  Bound | ",
        ],
    );

    // The default class (the server prints its name as "gp3 (default)"; the lookups above
    // found it by its real name).
    let (page, ids) = env.page(key("storage.k8s.io", "storageclasses"), None, "gp3").await;
    assert!(ids.is_empty());
    assert_shows(
        &page,
        &["badges: [Default info] [Expandable neutral]\n", "  Volume binding mode: WaitForFirstConsumer\n"],
    );

    // An autoscaler: its Deployment through the apiVersion of the reference.
    let autoscalers = TypeKey::new("autoscaling", "v2", "horizontalpodautoscalers");
    let (page, ids) = env.page(autoscalers, Some("default"), "api-gateway").await;
    assert_eq!(ids, ["target"]);
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    assert_eq!(names(&page, "target"), ["api-gateway"]);
    assert_shows(
        &page,
        &[
            "source: builtin:config_storage/horizontalpodautoscaler.yaml\n",
            "  Target: ->Deployment/api-gateway (",
            "== metrics: Metrics (table)\n  | Metric* | Type | Current | Target |\n  | `cpu` | Resource | ",
        ],
    );

    // A disruption budget: exactly the pods its selector covers.
    let (page, ids) = env.page(key("policy", "poddisruptionbudgets"), Some("default"), "postgres-pdb").await;
    assert_eq!(ids, ["pods"]);
    assert_eq!(names(&page, "pods"), ["postgres-0", "postgres-1"]);
    assert_shows(&page, &["stats: Pods 2/2 ready (good) -> pods\n", "  Selector: app.kubernetes.io/name=postgres\n"]);

    // A service account: the pods that run as it (a field selector on the server), and the
    // pull secret that no longer exists is flagged.
    let (page, ids) = env.page(key("", "serviceaccounts"), Some("default"), "api-gateway").await;
    assert_eq!(ids, ["pods", "pullsecrets", "tokens"]);
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    let pods = names(&page, "pods");
    assert!(pods.len() == 3 && pods.iter().all(|pod| pod.starts_with("api-gateway-")), "{pods:?}");
    assert_shows(
        &page,
        &[
            "  Image pull secrets: ->auth-service-credentials (neutral), ->legacy-registry (warn)\n",
            "  [Not found warn] legacy-registry  \n",
        ],
    );

    // The namespace: quota, limits and a rollup of every workload kind and the pods.
    let (page, ids) = env.page(key("", "namespaces"), None, "default").await;
    assert_eq!(ids, ["quotas", "limits", "deployments", "statefulsets", "daemonsets", "pods"]);
    assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
    assert_eq!(page.related("pods").expect("pods").rollup.total, 12, "the namespace's pods, not the cluster's 48");
    assert_eq!(page.related("pods").expect("pods").items().count(), 10, "the list is capped");
    assert_shows(
        &page,
        &[
            "source: builtin:config_storage/namespace.yaml\nbadges: [Active good]\nstats: Deployments ",
            "  [ neutral] compute-quota  requests.cpu: ",
            "== limits: Limit ranges (related) [1 neutral]\n",
            "  open: Pods of namespace/default\n",
        ],
    );

    // A ConfigMap and a Secret: keys and sizes.
    let (page, _) = env.page(key("", "configmaps"), Some("default"), "kube-root-ca.crt").await;
    assert_shows(
        &page,
        &["stats: Keys 1 (neutral) -> keys", "  | `ca.crt` | 66 B | 3 | `-----BEGIN CERTIFICATE-----` |\n"],
    );
}

// -- config & storage pages (end) --------------------------------------------------------------
