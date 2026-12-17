//! Pages for the OpenSearch operator (`opensearch.opster.io`): OpenSearchCluster and its
//! sibling kinds (OpensearchUser, OpensearchRole, OpensearchUserRoleBinding, OpensearchTenant,
//! OpensearchActionGroup, OpenSearchISMPolicy, OpensearchIndexTemplate,
//! OpensearchComponentTemplate).
//!
//! Definitions live in `opensearch/*.yaml`, fixtures in `../fixtures/opensearch/*.json`. Every
//! page here is plain YAML with no hook: they are the model for a page of your own CRD
//! (`docs/custom-pages.md` walks through the cluster page).

use crate::pages::registry::Builtin;

macro_rules! page {
    ($file:literal) => {
        Builtin::yaml(concat!("opensearch/", $file), include_str!(concat!("opensearch/", $file)))
    };
}

pub(super) fn pages() -> Vec<Builtin> {
    vec![
        page!("opensearchcluster.yaml"),
        page!("opensearchuser.yaml"),
        page!("opensearchrole.yaml"),
        page!("opensearchuserrolebinding.yaml"),
        page!("opensearchtenant.yaml"),
        page!("opensearchactiongroup.yaml"),
        page!("opensearchismpolicy.yaml"),
        page!("opensearchindextemplate.yaml"),
        page!("opensearchcomponenttemplate.yaml"),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use crate::pages::SetState;
    use crate::pages::testing::{Case, NOW, ty, types};
    use crate::types::{Scope, TableQuery};

    const CLUSTER: &str = "opster.io/opensearch-cluster";
    const POOL: &str = "label:opster.io/opensearch-nodepool";
    const POD_HEADERS: &[&str] =
        &["Name", "Ready", "Status", "Restarts", "Node", POOL, "label:opster.io/opensearch-nodepool-type"];
    const COLOUR_HEADERS: &[&str] = &["Name", "Ready", "Status", POOL];
    const STS_HEADERS: &[&str] = &["Name", "Ready", POOL];
    const SVC_HEADERS: &[&str] = &["Name", "Type", "Cluster-IP", "Port(s)", POOL];
    const PVC_HEADERS: &[&str] = &["Name", "Status", "Capacity", "StorageClass", POOL];
    /// The printer columns of the OpenSearchCluster CRD.
    const CLUSTER_HEADERS: &[&str] = &["Name", "health", "nodes", "version", "stable", "error+", "reason+"];

    fn fixture(name: &str) -> Json {
        let text = match name {
            "cluster" => include_str!("../fixtures/opensearch/search-main.json"),
            "user" => include_str!("../fixtures/opensearch/user.json"),
            "role" => include_str!("../fixtures/opensearch/role.json"),
            "binding" => include_str!("../fixtures/opensearch/userrolebinding.json"),
            "tenant" => include_str!("../fixtures/opensearch/tenant.json"),
            "actiongroup" => include_str!("../fixtures/opensearch/actiongroup.json"),
            "ismpolicy" => include_str!("../fixtures/opensearch/ismpolicy.json"),
            "indextemplate" => include_str!("../fixtures/opensearch/indextemplate.json"),
            "componenttemplate" => include_str!("../fixtures/opensearch/componenttemplate.json"),
            other => panic!("no fixture {other}"),
        };
        serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn cluster() -> Json {
        fixture("cluster")
    }

    /// The notes' example: pools `nodes` and `masters`, three replicas each, one data pod
    /// crash-looping.
    fn example() -> Case {
        Case::of(cluster())
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["search-main-masters-green-0", "1/1", "Running", "0", "node-a", "masters", "green"],
                    &["search-main-masters-green-1", "1/1", "Running", "0", "node-b", "masters", "green"],
                    &["search-main-masters-green-2", "1/1", "Running", "0", "node-c", "masters", "green"],
                    &["search-main-nodes-green-0", "1/1", "Running", "0", "node-a", "nodes", "green"],
                    &["search-main-nodes-green-1", "0/1", "CrashLoopBackOff", "12", "node-b", "nodes", "green"],
                    &["search-main-nodes-green-2", "1/1", "Running", "1", "node-c", "nodes", "green"],
                ],
            )
            .rows(
                "pods_green",
                COLOUR_HEADERS,
                &[
                    &["search-main-masters-green-0", "1/1", "Running", "masters"],
                    &["search-main-masters-green-1", "1/1", "Running", "masters"],
                    &["search-main-masters-green-2", "1/1", "Running", "masters"],
                    &["search-main-nodes-green-0", "1/1", "Running", "nodes"],
                    &["search-main-nodes-green-1", "0/1", "CrashLoopBackOff", "nodes"],
                    &["search-main-nodes-green-2", "1/1", "Running", "nodes"],
                ],
            )
            .rows(
                "statefulsets",
                STS_HEADERS,
                &[&["search-main-masters-green", "3/3", "masters"], &["search-main-nodes-green", "2/3", "nodes"]],
            )
            .rows(
                "pvcs",
                PVC_HEADERS,
                &[
                    &["data-search-main-masters-green-0", "Bound", "20Gi", "gp3", "masters"],
                    &["data-search-main-masters-green-1", "Bound", "20Gi", "gp3", "masters"],
                    &["data-search-main-masters-green-2", "Bound", "20Gi", "gp3", "masters"],
                    &["data-search-main-nodes-green-0", "Bound", "200Gi", "gp3", "nodes"],
                    &["data-search-main-nodes-green-1", "Bound", "200Gi", "gp3", "nodes"],
                    &["data-search-main-nodes-green-2", "Bound", "200Gi", "gp3", "nodes"],
                ],
            )
            .rows(
                "services",
                SVC_HEADERS,
                &[
                    &["opensearch", "ClusterIP", "10.0.12.7", "9200/TCP,9300/TCP", ""],
                    &["opensearch-masters", "ClusterIP", "None", "9200/TCP,9300/TCP", "masters"],
                    &["opensearch-nodes", "ClusterIP", "None", "9200/TCP,9300/TCP", "nodes"],
                    &["search-main-discovery", "ClusterIP", "None", "9300/TCP", ""],
                ],
            )
            .rows(
                "jobs",
                &["Name", "Status", "Completions", "Duration"],
                &[&["search-main-securityconfig-update", "Complete", "1/1", "42s"]],
            )
            .rows(
                "budgets",
                &["Name", "Min Available", "Max Unavailable", "Allowed Disruptions"],
                &[&["search-main-green-pdb", "2", "N/A", "0"]],
            )
            .rows(
                "deployments",
                &["Name", "Ready", "Up-to-date", "Available"],
                &[&["search-main-dashboards", "1/1", "1", "1"]],
            )
    }

    #[test]
    fn the_queries_of_a_cluster() {
        let case = Case::of(cluster());
        let types = types();
        let planned: Vec<(String, Vec<(Scope, TableQuery)>)> = case
            .queries()
            .iter()
            .map(|q| (q.id.to_string(), q.watches(crate::pages::resolve_type(&types, &q.target).expect("served"))))
            .collect();
        let ns = || Scope::Namespace("team-search".into());
        let by_label = |selector: &str, labels: &[&str]| TableQuery {
            label_selector: Some(selector.into()),
            label_columns: labels.iter().map(|l| (*l).into()).collect(),
            ..TableQuery::default()
        };
        let owned = |labels: &[&str]| TableQuery {
            owner_column: true,
            label_columns: labels.iter().map(|l| (*l).into()).collect(),
            ..TableQuery::default()
        };
        let pool = "opster.io/opensearch-nodepool";
        let mine = format!("{CLUSTER}=search-main");
        // Four label-selector watches (never wider than the cluster's own label), seven
        // owner-filtered ones, all in the cluster's namespace; none for owners because the
        // cluster has none.
        let expected = [
            ("pods", by_label(&mine, &[pool, "opster.io/opensearch-nodepool-type"])),
            ("statefulsets", owned(&[pool])),
            ("services", owned(&[pool])),
            ("pvcs", by_label(&mine, &[pool])),
            ("deployments", owned(&[])),
            ("config", owned(&[])),
            ("secrets", owned(&[])),
            ("budgets", owned(&[])),
            ("jobs", owned(&[])),
            ("pods_blue", by_label(&format!("{mine},opster.io/opensearch-nodepool-type=blue"), &[pool])),
            ("pods_green", by_label(&format!("{mine},opster.io/opensearch-nodepool-type=green"), &[pool])),
        ];
        let expected: Vec<(String, Vec<(Scope, TableQuery)>)> =
            expected.into_iter().map(|(id, query)| (id.to_owned(), vec![(ns(), query)])).collect();
        assert_eq!(planned, expected);
        assert_eq!(case.query("pods").want, Some(6), "the sum of the pools' replicas");
        assert_eq!(&*case.query("budgets").target.group, "policy");
    }

    #[test]
    fn the_example_cluster() {
        let case = example();
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:opensearch/opensearchcluster.yaml\nbadges: [yellow warn] [RUNNING good]\nstats: Version 2.19.6 (neutral) · Nodes 5 (neutral) · Pods 5/6 ready (bad) -> pods · StatefulSets 1/2 ready (warn) -> statefulsets · Volume claims 6/6 ready (good) -> pvcs · Deployments 1/1 ready (good) -> deployments\n"
            ),
            "{dump}"
        );
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(
            ids,
            [
                "metadata",
                "cluster",
                "nodes",
                "state",
                "node-pools",
                "node-pool-resources",
                "components",
                "security",
                "operator",
                "dashboards",
                "metrics",
                "pods",
                "statefulsets",
                "services",
                "pvcs",
                "deployments",
                "budgets",
                "jobs"
            ],
            "no Problem and no snapshot repositories; the empty ConfigMap and Secret lists are hidden"
        );
        assert_eq!(
            case.section("node-pools"),
            "== node-pools: Node pools (table)\n  | Pool | Roles | Pods | Green | Blue | StatefulSet | Service | Volumes |\n  | `nodes` | data, ingest | 2/3 bad | 2/3 bad | - | ->search-main-nodes-green (warn) | ->opensearch-nodes (neutral) | 3/3 good |\n  | `masters` | cluster_manager | 3/3 good | 3/3 good | - | ->search-main-masters-green (good) | ->opensearch-masters (neutral) | 3/3 good |\n"
        );
        assert_eq!(
            case.section("node-pool-resources"),
            "== node-pool-resources: Node pool resources (table)\n  | Pool | Replicas | Disk | Storage class | Volume autoscaling | JVM | CPU | Memory | Memory limit | Disruption budget | Priority class |\n  | `nodes` | 3 | 200Gi | ->gp3 | 200Gi to 500Gi | `-Xmx8g -Xms8g` | 4 | 16Gi | 16Gi | Yes | - |\n  | `masters` | 3 | 20Gi | ->gp3 | - | `-Xmx2g -Xms2g` | 1 | 4Gi | 4Gi | Yes | - |\n"
        );
        assert_eq!(
            case.section("cluster"),
            "== cluster: Cluster (fields)\n  Health: [yellow warn]\n  Phase: [RUNNING good]\n  Version: `2.19.6`\n  Available nodes: 5\n  Service: ->opensearch\n  HTTP port: 9200\n  Service account: ->opensearch\n  Image: `registry.example.com/opensearch:2.19.6`\n  Plugins: repository-s3, analysis-icu\n  Zone awareness: Yes\n  Drain data nodes: Yes\n  Monitoring: Yes\n  Updates blocked: [No neutral]\n"
        );
        assert_eq!(case.section("nodes"), "== nodes: Nodes (progress)\n  Nodes in the cluster 5/6 warn\n");
        assert_eq!(
            case.section("state"),
            "== state: State (badges)\n  [Stable good] [Initialized good] [Bootstrap started neutral]\n"
        );
        assert_eq!(
            case.section("components"),
            "== components: Components (table)\n  | Component | Status | Conditions | Description* |\n  | ClusterSetter | [EnforcedZoneAwareness neutral] | - | - |\n"
        );
        assert_eq!(
            case.section("security"),
            "== security: Security (fields)\n  Generated CA expires: @2104662318 (neutral)\n  Transport certificates: Generated by the operator\n  HTTP certificate: ->search-main-http-cert\n  HTTP CA: ->search-main-ca\n  Admin credentials: ->search-main-admin-credentials\n  Security configuration: ->search-main-securityconfig\n"
        );
        assert_eq!(
            case.section("operator"),
            "== operator: Operator (fields)\n  Operator version: `2.8.8480`\n  Generation: 50 observed of 51\n  Retry count: [0 neutral]\n  Oldest host node: @1749509193\n  Smart scaler: Yes\n"
        );
        assert_eq!(
            case.section("dashboards"),
            "== dashboards: Dashboards (fields)\n  Enabled: Yes\n  Version: `2.19.6`\n  Replicas: 1\n  Service type: ClusterIP\n  Credentials: ->dashboards-credentials\n"
        );
        // Two groups; the crash-looping pod first in its group.
        assert_eq!(
            case.section("pods"),
            "== pods: Pods (related) [5/6 ready bad]\n  (ready) 5/6 ready bad\n  -- masters 3/3 ready\n  [Running good] search-main-masters-green-0  1/1 | Running | 0 | node-a\n  [Running good] search-main-masters-green-1  1/1 | Running | 0 | node-b\n  [Running good] search-main-masters-green-2  1/1 | Running | 0 | node-c\n  -- nodes 2/3 ready\n  [CrashLoopBackOff bad] search-main-nodes-green-1  0/1 | CrashLoopBackOff | 12 | node-b\n  [Running good] search-main-nodes-green-0  1/1 | Running | 0 | node-a\n  [Running good] search-main-nodes-green-2  1/1 | Running | 1 | node-c\n  open: Pods of opensearchcluster/search-main\n"
        );
        let open = page.related("pods").and_then(|view| view.open.clone()).expect("open table");
        assert_eq!(open.query.label_selector.as_deref(), Some("opster.io/opensearch-cluster=search-main"));
        assert_eq!((open.namespace.as_deref(), &*open.ty.plural), (Some("team-search"), "pods"));
        assert!(
            case.section("pvcs").starts_with("== pvcs: Volume claims (related) [6/6 ready good] collapsed\n"),
            "{dump}"
        );
        assert!(
            case.section("jobs").contains("[Complete good] search-main-securityconfig-update  Complete | 1/1 | 42s"),
            "{dump}"
        );
        assert!(case.section("budgets").contains("search-main-green-pdb  2 | N/A | 0"), "{dump}");
        assert!(case.section("deployments").contains("[1/1 good] search-main-dashboards  1/1 | 1 | 1"), "{dump}");
        // The colour queries only feed the pool table: no sections, no header roll-up.
        assert!(page.section("pods_green").is_none() && !dump.contains("Green pods"), "{dump}");
        // The future CA expiry does not drive the ticker; the rows created an hour ago do.
        assert_eq!(page.youngest, Some(NOW - 3600));
    }

    #[test]
    fn a_blue_green_rollout_shows_both_colours() {
        // The data pool is moving from green to blue: one blue pod is up, one is starting.
        let case = example().rows(
            "pods_blue",
            COLOUR_HEADERS,
            &[
                &["search-main-nodes-blue-0", "1/1", "Running", "nodes"],
                &["search-main-nodes-blue-1", "0/1", "Pending", "nodes"],
            ],
        );
        let table = case.section("node-pools");
        assert!(table.contains("| `nodes` | data, ingest | 2/3 bad | 2/3 bad | 1/2 warn |"), "{table}");
        assert!(table.contains("| `masters` | cluster_manager | 3/3 good | 3/3 good | - |"), "{table}");
    }

    #[test]
    fn a_pod_that_is_missing_altogether_still_counts() {
        // Five pods exist and all are ready: still not 6/6.
        let case = Case::of(cluster()).rows(
            "pods",
            POD_HEADERS,
            &[
                &["search-main-masters-green-0", "1/1", "Running", "0", "node-a", "masters", "green"],
                &["search-main-masters-green-1", "1/1", "Running", "0", "node-b", "masters", "green"],
                &["search-main-masters-green-2", "1/1", "Running", "0", "node-c", "masters", "green"],
                &["search-main-nodes-green-0", "1/1", "Running", "0", "node-a", "nodes", "green"],
                &["search-main-nodes-green-2", "1/1", "Running", "1", "node-c", "nodes", "green"],
            ],
        );
        let dump = case.dump();
        assert!(dump.contains("Pods 5/6 ready (warn) -> pods"), "{dump}");
        assert!(
            case.section("node-pools").contains("| `nodes` | data, ingest | 2/3 warn | - | - | - | - | - |"),
            "{dump}"
        );
    }

    #[test]
    fn a_red_cluster_with_an_error() {
        let mut value = cluster();
        value["status"]["health"] = json!("red");
        value["status"]["error"] = json!(true);
        value["status"]["reason"] = json!("failed to reconcile nodepool nodes");
        value["status"]["retryCount"] = json!(4);
        value["status"]["stable"] = json!(false);
        value["status"]["rollingRestarting"] = json!(true);
        value["status"]["hostNodes"]["hostNodesBaseImageOutdated"] = json!(true);
        value["spec"]["general"]["blockUpdates"] = json!(true);
        let case = Case::of(value);
        let page = case.page();
        let dump = case.dump();
        assert!(
            dump.contains(
                "badges: [red bad] [RUNNING good] [Error bad] [Rolling restart info] [Unstable warn] [Host image outdated warn] [Updates blocked warn]\n"
            ),
            "{dump}"
        );
        assert_eq!(page.header.badges[2].tooltip.as_deref(), Some("failed to reconcile nodepool nodes"));
        assert_eq!(page.sections[1].id.as_ref(), "problem", "right after the metadata");
        assert_eq!(
            case.section("problem"),
            "== problem: Problem (message)\n  bad: The operator reports an error\n  failed to reconcile nodepool nodes (retries: 4)\n"
        );
        assert!(
            case.section("cluster")
                .contains("  Updates blocked: [Yes warn]\n  Reason: failed to reconcile nodepool nodes\n")
        );
        assert!(case.section("operator").contains("  Retry count: [4 warn]\n"));
        assert_eq!(
            case.section("state"),
            "== state: State (badges)\n  [Unstable warn] [Initialized good] [Bootstrap started neutral] [Rolling restart in progress info] [Host node image outdated warn] [Error bad]\n"
        );
        // Nothing answered with rows: the wanted pods are a warning, not a silent zero.
        assert!(dump.contains("Pods 0/6 ready (warn) -> pods"), "{dump}");
    }

    #[test]
    fn a_cluster_without_status_is_initializing() {
        let mut value = cluster();
        value.as_object_mut().expect("object").remove("status");
        let case = Case::of(value).loading();
        let page = case.page();
        let dump = case.dump();
        assert!(dump.contains("badges: [Initializing info]\nstats: \n"), "{dump}");
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            case.section("cluster").starts_with(
                "== cluster: Cluster (fields)\n  Health: -\n  Desired version: `2.19.6`\n  Available nodes: -\n  Service: ->opensearch\n"
            ),
            "{dump}"
        );
        assert_eq!(
            case.section("state"),
            "== state: State (badges)\n  [Not initialized info]\n",
            "a cluster that is still coming up is not called unstable"
        );
        assert_eq!(case.section("nodes"), "", "no made-up 0 of 6 before the operator reports");
        assert_eq!(case.section("components"), "", "no rows and no `empty` text: no section");
        assert!(!case.section("security").contains("CA expires"), "{dump}");
        assert!(!case.section("operator").contains("Operator version"), "{dump}");
        // While the lists load the pool table shows no made-up numbers.
        assert!(case.section("node-pools").contains("| `nodes` | data, ingest | - | - | - | - | - | - |"), "{dump}");
        assert!(case.section("pods").contains("(loading)"));
    }

    #[test]
    fn a_cluster_with_nothing_but_a_name() {
        let case = Case::of(json!({
            "apiVersion": "opensearch.opster.io/v1", "kind": "OpenSearchCluster",
            "metadata": {"name": "bare", "namespace": "team-search"},
        }));
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(dump.contains("badges: [Initializing info]\nstats: \n"), "{dump}");
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        // Owned lists cannot be asked for without a uid: their sections say so or hide.
        assert_eq!(
            ids,
            ["metadata", "cluster", "state", "node-pools", "metrics", "pods", "statefulsets", "services", "pvcs"]
        );
        assert_eq!(
            case.section("node-pools"),
            "== node-pools: Node pools (table)\n  | Pool | Roles | Pods | Green | Blue | StatefulSet | Service | Volumes |\n  (No node pools)\n"
        );
        assert!(case.section("statefulsets").contains("(unavailable: The object has no uid yet)"), "{dump}");

        // Odd shapes do not break it either: a pool list that is not a list, a status of the
        // wrong type.
        let odd = Case::of(json!({
            "apiVersion": "opensearch.opster.io/v1", "kind": "OpenSearchCluster",
            "metadata": {"name": "odd", "namespace": "team-search", "uid": "u"},
            "spec": {"nodePools": [{"replicas": "three"}, "nodes", null], "general": "x", "dashboards": []},
            "status": {"health": 7, "componentsStatus": {"a": 1}, "availableNodes": "many", "generatorCAExpiry": "soon"},
        }));
        let dump = odd.dump();
        assert!(dump.contains("badges: [7 neutral] [Initializing info]\n"), "{dump}");
        assert!(odd.section("security").contains("  Generated CA expires: soon\n"), "{dump}");
    }

    #[test]
    fn lists_the_operator_may_not_read() {
        let case = example().state("pvcs", SetState::Forbidden("persistentvolumeclaims is forbidden".into()));
        let dump = case.dump();
        assert!(!dump.contains("Volume claims 6/6"), "a forbidden list is not rolled up: {dump}");
        assert!(case.section("pvcs").contains("(forbidden: persistentvolumeclaims is forbidden)"));
        assert!(
            case.section("node-pools").contains("| ->opensearch-nodes (neutral) | 3/3 good |"),
            "rows already held stay: {dump}"
        );
        // Secrets are often off limits: the section says so instead of failing the page.
        let case = example().state("secrets", SetState::Forbidden("secrets is forbidden".into()));
        assert!(case.section("secrets").contains("(forbidden: secrets is forbidden)"), "{}", case.dump());
        assert!(case.page().diagnostics.is_empty());
    }

    // -- the sibling kinds ----------------------------------------------------------------------

    const SIBLINGS: [(&str, &str); 8] = [
        ("user", "opensearchuser"),
        ("role", "opensearchrole"),
        ("binding", "opensearchuserrolebinding"),
        ("tenant", "opensearchtenant"),
        ("actiongroup", "opensearchactiongroup"),
        ("ismpolicy", "opensearchismpolicy"),
        ("indextemplate", "opensearchindextemplate"),
        ("componenttemplate", "opensearchcomponenttemplate"),
    ];

    /// Discovery with every kind of the operator.
    fn operator_types() -> Vec<crate::types::ResourceType> {
        let mut all = types();
        for (plural, kind) in [
            ("opensearchuserrolebindings", "OpensearchUserRoleBinding"),
            ("opensearchtenants", "OpensearchTenant"),
            ("opensearchactiongroups", "OpensearchActionGroup"),
            ("opensearchismpolicies", "OpenSearchISMPolicy"),
            ("opensearchindextemplates", "OpensearchIndexTemplate"),
            ("opensearchcomponenttemplates", "OpensearchComponentTemplate"),
        ] {
            all.push(ty("opensearch.opster.io", "v1", plural, kind, true));
        }
        all
    }

    /// A sibling whose cluster exists and is green.
    fn sibling(value: Json) -> Case {
        Case::with_types(value, operator_types()).rows(
            "cluster",
            CLUSTER_HEADERS,
            &[&["search-main", "green", "6", "2.19.6", "true", "false", ""]],
        )
    }

    #[test]
    fn every_sibling_links_back_to_its_cluster() {
        for (name, file) in SIBLINGS {
            let case = sibling(fixture(name));
            let page = case.page();
            let dump = case.dump();
            assert!(page.diagnostics.is_empty(), "{name}: {dump}");
            assert!(
                dump.starts_with(&format!(
                    "source: builtin:opensearch/{file}.yaml\nbadges: [CREATED good]\nstats: Cluster search-main (good) => opensearchclusters/search-main\n"
                )),
                "{name}: {dump}"
            );
            // One watch by name, in the object's namespace, whatever the namespace filter says.
            let query = case.query("cluster");
            assert_eq!(
                (&*query.target.kind, &*query.target.group, query.select.names[0].name.as_ref()),
                ("OpenSearchCluster", "opensearch.opster.io", "search-main"),
                "{name}"
            );
            assert_eq!(
                case.section("cluster"),
                "== cluster: OpenSearch cluster (related) [1/1 ready good]\n  (ready) 1/1 ready good\n  [green good] search-main  green | 6 | 2.19.6\n",
                "{name}: {dump}"
            );
            let cluster = page.related("cluster").and_then(|view| view.items().next().cloned()).expect("the cluster");
            assert_eq!((&*cluster.target.ty.plural, &*cluster.target.name), ("opensearchclusters", "search-main"));
            assert!(case.section("status").contains("  State: [CREATED good]\n"), "{name}: {dump}");
            assert_eq!(case.section("operator-message"), "", "{name}: no message while all is well");
        }
    }

    #[test]
    fn every_sibling_reports_what_the_operator_refused() {
        for (name, _) in SIBLINGS {
            let mut value = fixture(name);
            value["status"]["state"] = json!("ERROR");
            value["status"]["reason"] = json!("failed to get the cluster: connection refused");
            // The cluster it names is yellow.
            let case = Case::with_types(value, operator_types()).rows(
                "cluster",
                CLUSTER_HEADERS,
                &[&["search-main", "yellow", "5", "2.19.6", "false", "false", ""]],
            );
            let page = case.page();
            let dump = case.dump();
            assert!(dump.contains("badges: [ERROR bad]\n"), "{name}: {dump}");
            assert_eq!(
                page.header.badges[0].tooltip.as_deref(),
                Some("failed to get the cluster: connection refused"),
                "{name}"
            );
            assert_eq!(page.sections[1].id.as_ref(), "operator-message", "{name}: right after the metadata");
            assert_eq!(
                case.section("operator-message"),
                "== operator-message: Operator message (message)\n  bad: The operator reports: ERROR\n  failed to get the cluster: connection refused\n",
                "{name}"
            );
            assert!(
                case.section("status")
                    .contains("  State: [ERROR bad]\n  Reason: failed to get the cluster: connection refused\n"),
                "{name}: {dump}"
            );
            assert!(
                case.section("cluster").contains("[1/1 ready warn]")
                    || case.section("cluster").contains("[0/1 ready warn]"),
                "{name}: {dump}"
            );
            assert!(case.section("cluster").contains("[yellow warn] search-main"), "{name}: {dump}");

            // IGNORED (the thing already existed in OpenSearch) is a warning, PENDING is progress.
            let mut value = fixture(name);
            value["status"]["state"] = json!("IGNORED");
            assert!(sibling(value).dump().contains("badges: [IGNORED warn]\n"), "{name}");
            let mut value = fixture(name);
            value["status"]["state"] = json!("PENDING");
            assert!(sibling(value).dump().contains("badges: [PENDING info]\n"), "{name}");
        }
    }

    #[test]
    fn a_sibling_with_nothing_but_a_name() {
        for (name, file) in SIBLINGS {
            let kind = fixture(name)["kind"].clone();
            let case = Case::with_types(
                json!({
                    "apiVersion": "opensearch.opster.io/v1", "kind": kind,
                    "metadata": {"name": "bare", "namespace": "team-search"},
                }),
                operator_types(),
            );
            let page = case.page();
            let dump = case.dump();
            assert!(page.diagnostics.is_empty(), "{name}: {dump}");
            assert!(
                dump.starts_with(&format!(
                    "source: builtin:opensearch/{file}.yaml\nbadges: [Not reconciled info]\nstats: \n"
                )),
                "{name}: {dump}"
            );
            // No cluster named: nothing is looked up and no empty section is left behind.
            assert_eq!(case.query("cluster").problem.as_deref(), Some("Nothing is referenced"), "{name}");
            assert_eq!(case.section("cluster"), "", "{name}: {dump}");
            assert_eq!(case.section("status"), "== status: Status (fields)\n  State: -\n", "{name}");
        }
    }

    #[test]
    fn a_sibling_whose_cluster_is_gone() {
        let case = Case::with_types(fixture("user"), operator_types());
        assert_eq!(
            case.section("cluster"),
            "== cluster: OpenSearch cluster (related) [0/1 ready warn]\n  (ready) 0/1 ready warn\n  [Not found warn] search-main   |  | \n"
        );
        let denied = Case::with_types(fixture("user"), operator_types())
            .state("cluster", SetState::Forbidden("opensearchclusters is forbidden".into()));
        assert!(denied.section("cluster").contains("(forbidden: opensearchclusters is forbidden)"));
    }

    #[test]
    fn a_user() {
        let case = sibling(fixture("user"));
        assert_eq!(
            case.section("user"),
            "== user: User (fields)\n  Password secret: ->ingest-writer-password\n  Password key: `password`\n  Security roles: logs-writer\n  Backend roles: ingest, pipelines\n  Attributes: team=search, tier=service\n"
        );
        assert_eq!(
            case.section("status"),
            "== status: Status (fields)\n  State: [CREATED good]\n  Managed cluster uid: `uid-search-main`\n"
        );
    }

    #[test]
    fn a_role() {
        let case = sibling(fixture("role"));
        assert_eq!(
            case.section("cluster-permissions"),
            "== cluster-permissions: Cluster permissions (fields)\n  Allowed actions: cluster_composite_ops, cluster_monitor\n"
        );
        assert_eq!(
            case.section("index-permissions"),
            "== index-permissions: Index permissions (table)\n  | Index patterns | Allowed actions* | Document filter | Field filter | Masked fields |\n  | logs-* | index, create_index, indices:admin/mapping/put | - | - | - |\n  | audit-* | read | `{\"term\": {\"team\": \"search\"}}` | ~password | email |\n"
        );
        assert_eq!(
            case.section("tenant-permissions"),
            "== tenant-permissions: Tenant permissions (table)\n  | Tenant patterns | Allowed actions* |\n  | search-team | kibana_all_write |\n"
        );
        // A role that was in OpenSearch before the operator saw it is not managed.
        let mut value = fixture("role");
        value["status"]["existingRole"] = json!(true);
        assert!(sibling(value).section("status").contains("  Existed before the operator: [Yes warn]\n"));
        // A role with cluster permissions only shows no empty tables.
        let mut value = fixture("role");
        value["spec"]
            .as_object_mut()
            .expect("spec")
            .retain(|key, _| key == "opensearchCluster" || key == "clusterPermissions");
        let case = sibling(value);
        assert_eq!(
            (case.section("index-permissions"), case.section("tenant-permissions")),
            (String::new(), String::new())
        );
    }

    #[test]
    fn a_role_binding_links_the_users_and_roles_that_are_resources() {
        let case = sibling(fixture("binding")).rows("users", &["Name"], &[&["ingest-writer"], &["someone-else"]]).rows(
            "roles",
            &["Name"],
            &[&["logs-writer"]],
        );
        // `all_access` and `admin` are built into OpenSearch: plain names, no dead links.
        assert_eq!(
            case.section("bound-roles"),
            "== bound-roles: Roles (table)\n  | Role | Resource |\n  | `logs-writer` | ->logs-writer (neutral) |\n  | `all_access` | - |\n"
        );
        assert_eq!(
            case.section("bound-users"),
            "== bound-users: Users (table)\n  | User | Resource |\n  | `ingest-writer` | ->ingest-writer (neutral) |\n  | `admin` | - |\n"
        );
        assert_eq!(
            case.section("backend-roles"),
            "== backend-roles: Backend roles (fields)\n  Backend roles: ingest\n"
        );
        assert!(
            case.section("status").contains(
                "  Provisioned roles: logs-writer, all_access\n  Provisioned users: ingest-writer, admin\n  Provisioned backend roles: ingest\n"
            ),
            "{}",
            case.dump()
        );
        // Both lookups list the namespace's users / roles: no selector, no owner.
        for id in ["users", "roles"] {
            let query = case.query(id);
            let watches = query.watches(crate::pages::resolve_type(&case.types, &query.target).expect("served"));
            assert_eq!(watches, [(Scope::Namespace("team-search".into()), TableQuery::default())], "{id}");
        }
    }

    #[test]
    fn a_tenant_and_an_action_group() {
        assert_eq!(
            sibling(fixture("tenant")).section("tenant"),
            "== tenant: Tenant (fields)\n  Description: Dashboards of the search team\n"
        );
        assert_eq!(
            sibling(fixture("actiongroup")).section("action-group"),
            "== action-group: Action group (fields)\n  Type: index\n  Description: Write access to log indices\n  Allowed actions: index, create_index, indices:data/write/bulk*\n"
        );
    }

    #[test]
    fn an_ism_policy() {
        let case = sibling(fixture("ismpolicy"));
        assert_eq!(
            case.section("policy"),
            "== policy: Policy (fields)\n  Policy id: `logs-retention`\n  Description: Roll over daily, delete after 30 days\n  Default state: `hot`\n  Apply to existing indices: Yes\n  Index patterns: logs-*\n  Template priority: 100\n"
        );
        assert_eq!(
            case.section("states"),
            "== states: States (table)\n  | State | Next states | Actions* |\n  | `hot` | warm | `[{\"rollover\":{\"minIndexAge\":\"1d\",\"minSize\":\"50gb\"}}]` |\n  | `warm` | delete | `[{\"replicaCount\":{\"numberOfReplicas\":1}},{\"forceMerge\":{\"maxNumSegments\":1}}]` |\n  | `delete` | - | `[{\"delete\":{}}]` |\n"
        );
        assert!(case.section("status").contains("  Policy id in OpenSearch: `logs-retention`\n"));
    }

    #[test]
    fn index_and_component_templates() {
        let case = sibling(fixture("indextemplate")).rows("components", &["Name"], &[&["logs-settings"]]);
        assert_eq!(
            case.section("index-template"),
            "== index-template: Index template (fields)\n  Name in OpenSearch: `logs`\n  Index patterns: logs-*\n  Priority: 200\n  Version: 3\n  Data stream: `{}`\n  Metadata: `{\"owner\":\"search\"}`\n"
        );
        assert_eq!(
            case.section("composed-of"),
            "== composed-of: Composed of (table)\n  | Component template | Resource |\n  | `logs-settings` | ->logs-settings (neutral) |\n  | `ecs-mappings` | - |\n"
        );
        assert_eq!(
            case.section("template"),
            "== template: Template (fields)\n  Settings: `{\"number_of_shards\":3,\"number_of_replicas\":1}`\n  Mappings: `{\"properties\":{\"@timestamp\":{\"type\":\"date\"}}}`\n"
        );
        let case = sibling(fixture("componenttemplate"));
        assert_eq!(
            case.section("component-template"),
            "== component-template: Component template (fields)\n  Name in OpenSearch: `logs-settings`\n  Version: 2\n  Allow auto create: No\n  Metadata: `{\"owner\":\"search\"}`\n"
        );
        assert!(
            case.section("template").contains("  Settings: `{\"number_of_shards\":3,\"refresh_interval\":\"30s\"}`\n")
        );
    }

    // -- the user guide -------------------------------------------------------------------------

    const GUIDE: &str = include_str!("../../../../../docs/custom-pages.md");

    /// The ```yaml blocks of the guide: `(heading they are under, text without the fence's indent)`.
    fn guide_blocks() -> Vec<(String, String)> {
        let mut blocks = Vec::new();
        let mut heading = String::new();
        let mut open: Option<(usize, String)> = None;
        for line in GUIDE.lines() {
            let indent = line.len() - line.trim_start().len();
            match &mut open {
                None if line.trim_start() == "```yaml" => open = Some((indent, String::new())),
                None => {
                    if let Some(title) = line.strip_prefix("## ") {
                        heading = title.to_owned();
                    }
                }
                Some((_, text)) if line.trim_start() == "```" => {
                    blocks.push((heading.clone(), std::mem::take(text)));
                    open = None;
                }
                Some((fence, text)) => {
                    text.push_str(line.get(*fence..).unwrap_or_default());
                    text.push('\n');
                }
            }
        }
        blocks
    }

    #[test]
    fn the_guide_shows_definitions_that_load() {
        let blocks = guide_blocks();
        let complete: Vec<&(String, String)> = blocks.iter().filter(|(_, text)| text.starts_with("match:")).collect();
        assert!(complete.len() >= 2, "the quick start and the worked example's `match`");
        for (heading, text) in &complete {
            let registry = crate::pages::PageRegistry::with_user_sources(vec![("guide.yaml".to_owned(), text.clone())]);
            let errors: Vec<String> = registry.errors().iter().map(ToString::to_string).collect();
            assert!(errors.is_empty(), "under {heading:?}: {errors:#?}\n{text}");
            assert_eq!(registry.counts().1, 1, "under {heading:?}");
        }
        // The worked example quotes the built-in definitions: every line is really in them.
        let builtin =
            [include_str!("opensearch/opensearchcluster.yaml"), include_str!("opensearch/opensearchuser.yaml")];
        let quoted: Vec<&(String, String)> =
            blocks.iter().filter(|(heading, _)| heading == "Worked example: OpenSearchCluster").collect();
        assert!(quoted.len() >= 6, "{}", quoted.len());
        for (_, text) in quoted {
            for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                assert!(
                    builtin.iter().any(|yaml| yaml.lines().any(|known| known.trim() == line)),
                    "the guide quotes a line the built-in page does not have: {line}"
                );
            }
        }
    }

    #[test]
    fn the_quick_start_page_of_the_guide() {
        let (_, text) =
            guide_blocks().into_iter().find(|(heading, _)| heading == "Quick start").expect("the quick start");
        let registry = crate::pages::PageRegistry::with_user_sources(vec![("certificate.yaml".to_owned(), text)]);
        let mut all = types();
        all.push(ty("cert-manager.io", "v1", "certificates", "Certificate", true));
        all.push(ty("cert-manager.io", "v1", "certificaterequests", "CertificateRequest", true));
        all.push(ty("cert-manager.io", "v1", "clusterissuers", "ClusterIssuer", false));
        let case = Case::with_types(
            json!({
                "apiVersion": "cert-manager.io/v1", "kind": "Certificate",
                "metadata": {"name": "api-tls", "namespace": "team-search", "uid": "uid-api-tls"},
                "spec": {
                    "commonName": "api.example.com", "dnsNames": ["api.example.com", "api.internal"],
                    "secretName": "api-tls", "issuerRef": {"name": "letsencrypt", "kind": "ClusterIssuer"},
                },
                "status": {
                    "notAfter": "2025-09-01T00:00:00Z", "renewalTime": "2025-08-01T00:00:00Z",
                    "conditions": [{"type": "Ready", "status": "True", "reason": "Ready"}],
                },
            }),
            all,
        )
        .registry(registry)
        .rows("requests", &["Name", "Approved", "Denied", "Ready"], &[&["api-tls-1", "True", "", "True"]]);
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(dump.starts_with("source: user:certificate.yaml\nbadges: [Ready good]\n"), "{dump}");
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "certificate", "requests", "conditions"]);
        assert_eq!(
            case.section("certificate"),
            "== certificate: Certificate (fields)\n  Common name: api.example.com\n  DNS names: api.example.com, api.internal\n  Secret: ->api-tls\n  Issuer: ->letsencrypt\n  Renews: @1754006400\n  Expires: @1756684800\n"
        );
        assert!(case.section("requests").contains("[True good] api-tls-1"), "{dump}");
        assert_eq!(case.query("requests").select.owner_uid.as_deref(), Some("uid-api-tls"));
    }

    #[test]
    fn the_certificate_authority_warns_before_it_expires() {
        // `as: age` with tones: keyed on how far away the time is.
        let at = |seconds_from_now: i64| {
            let mut value = cluster();
            let unix = crate::pages::testing::NOW + seconds_from_now;
            // The operator writes RFC 3339; a unix time in seconds reads the same.
            value["status"]["generatorCAExpiry"] = json!(unix);
            let security = Case::of(value).section("security");
            security.lines().find(|line| line.contains("Generated CA expires")).unwrap_or_default().to_owned()
        };
        let day = 86_400;
        assert!(at(400 * day).ends_with("(neutral)"), "{}", at(400 * day));
        assert!(at(29 * day).ends_with("(warn)"), "{}", at(29 * day));
        assert!(at(-day).ends_with("(bad)"), "{}", at(-day));
    }

    /// The example messages of docs/custom-pages.md ("Errors and limits"), word for word.
    #[test]
    fn the_errors_the_guide_promises() {
        let errors = |yaml: &str| -> Vec<String> {
            crate::pages::PageRegistry::with_user_sources(vec![("certificate.yaml".to_owned(), yaml.to_owned())])
                .errors()
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        let guide = include_str!("../../../../../docs/custom-pages.md");
        let promised = |message: &str| {
            assert!(guide.contains(message), "docs/custom-pages.md does not show this message:\n{message}");
        };
        let head = "match: {group: cert-manager.io, kind: Certificate}\n";
        let misspelled =
            errors(&format!("{head}sections:\n  - title: A\n    fields:\n      - {{lable: X, value: y}}\n"));
        assert_eq!(misspelled.len(), 1, "{misspelled:?}");
        promised(&misspelled[0]);
        let uncaptured = errors(&format!(
            "{head}related:\n  pods: {{kind: Pod, owned: true}}\nsections:\n  - title: T\n    table:\n      rows: .spec.pools\n      columns:\n        - title: Pods\n          join: {{related: pods, label: pool, equals: \"{{.name}}\"}}\n"
        ));
        assert_eq!(uncaptured.len(), 1, "{uncaptured:?}");
        promised(&uncaptured[0]);
        // The ids the page itself uses cannot be taken by a related query.
        for id in crate::pages::compile::RESERVED_RELATED_IDS {
            let reserved = errors(&format!("{head}related:\n  {id}: {{kind: Pod, owned: true}}\n"));
            assert_eq!(reserved.len(), 1, "{id}: {reserved:?}");
            assert!(guide.contains(&format!("`{id}`")), "the guide does not list the reserved id {id}");
        }
        let reserved = errors(&format!("{head}related:\n  children: {{kind: Pod, owned: true}}\n"));
        promised(&reserved[0]);
    }
}
