//! Metrics sections: what the built-in pages plan, and what the format refuses.

use serde_json::json;

use super::PageRegistry;
use super::model::SectionBody;
use super::related::SetState;
use super::testing::Case;
use crate::metrics::MetricsDemand;

const POD_HEADERS: &[&str] = &["Name", "Ready", "Status", "Restarts", "Node"];

fn demands(case: &Case) -> Vec<MetricsDemand> {
    let page = case.page();
    let section = page.sections.iter().find(|section| &*section.id == "metrics").expect("a metrics section");
    match &section.body {
        SectionBody::Metrics(block) => block.demands.clone(),
        _ => panic!("not a metrics section"),
    }
}

#[test]
fn a_pod_has_a_line_per_running_container() {
    // The fixture has an init container (`migrate`), a sidecar (`envoy`) and `api`: the
    // one-shot init container reports nothing and has no line.
    let pod = Case::new(include_str!("fixtures/pods_nodes/pod-healthy.json"));
    assert_eq!(
        pod.section("metrics"),
        "== metrics: Metrics (metrics)\n  demands: pod team-search/api-7f6b4d-x2x9p\n  total api-7f6b4d-x2x9p: pod team-search/api-7f6b4d-x2x9p; cpu 300m/1 memory 320Mi/512Mi; sparkline [/api/v1/namespaces/team-search/pods/api-7f6b4d-x2x9p#total]\n  sidecar envoy: container team-search/api-7f6b4d-x2x9p/envoy; cpu 50m/- memory 64Mi/-; sparkline [/api/v1/namespaces/team-search/pods/api-7f6b4d-x2x9p#c/envoy]\n  container api: container team-search/api-7f6b4d-x2x9p/api; cpu 250m/1 memory 256Mi/512Mi; sparkline [/api/v1/namespaces/team-search/pods/api-7f6b4d-x2x9p#c/api]\n"
    );
    // A pod without a name has no page to speak of, and no metrics section.
    assert_eq!(Case::of(json!({"apiVersion": "v1", "kind": "Pod"})).section("metrics"), "");
}

#[test]
fn a_node_is_measured_against_allocatable() {
    let node = Case::new(include_str!("fixtures/pods_nodes/node-ready.json"));
    assert_eq!(
        node.section("metrics"),
        "== metrics: Metrics (metrics)\n  demands: node ip-10-16-0-4.us-west-2.compute.internal\n  node ip-10-16-0-4.us-west-2.compute.internal: node ip-10-16-0-4.us-west-2.compute.internal; allocatable cpu 7.91 memory 60.3Gi; sparkline [/api/v1/nodes/ip-10-16-0-4.us-west-2.compute.internal#total]\n"
    );
}

#[test]
fn a_deployment_sums_its_pods_and_lists_them() {
    let deployment = Case::new(include_str!("fixtures/workloads/deployment-rolling.json")).rows(
        "pods",
        POD_HEADERS,
        &[
            &["api-5d9c7b-x1", "1/1", "Running", "0", "node-a"],
            &["api-5d9c7b-x2", "0/1", "ContainerCreating", "0", "node-b"],
        ],
    );
    // The server narrows by the Deployment's selector, exactly as the related list does; a
    // pod line shares its history with the pod's own page.
    assert_eq!(
        deployment.section("metrics"),
        "== metrics: Metrics (metrics)\n  demands: pods team-search app.kubernetes.io/name=api\n  total Pods: 2 pods; pod-specs; sparkline [/apis/apps/v1/namespaces/team-search/deployments/api#pods/total]\n  pod api-5d9c7b-x1: pod team-search/api-5d9c7b-x1; pod-specs; ->pods/api-5d9c7b-x1 [/api/v1/namespaces/team-search/pods/api-5d9c7b-x1#total]\n  pod api-5d9c7b-x2: pod team-search/api-5d9c7b-x2; pod-specs; ->pods/api-5d9c7b-x2 [/api/v1/namespaces/team-search/pods/api-5d9c7b-x2#total]\n"
    );

    // No pods: the section stays (it is where they will appear) but nothing is polled.
    let empty = Case::new(include_str!("fixtures/workloads/deployment-rolling.json"));
    assert_eq!(
        empty.section("metrics"),
        "== metrics: Metrics (metrics)\n  demands: \n  total Pods: 0 pods; pod-specs; sparkline [/apis/apps/v1/namespaces/team-search/deployments/api#pods/total]\n"
    );
    assert!(demands(&empty).is_empty());

    // A list the user may not read is said so, and nothing is polled.
    let forbidden = Case::new(include_str!("fixtures/workloads/deployment-rolling.json"))
        .state("pods", SetState::Forbidden("pods is forbidden".into()));
    let section = forbidden.section("metrics");
    assert!(section.contains("  problem: The pods could not be listed: pods is forbidden\n"), "{section}");
    assert!(demands(&forbidden).is_empty());
}

#[test]
fn pods_found_by_owner_poll_their_namespace_and_are_capped() {
    // A StatefulSet's pods are kept by ownerReference, which the metrics API cannot narrow
    // by: the namespace is polled once and the page picks its pods out.
    let names: Vec<String> = (0..25).map(|i| format!("kafka-{i}")).collect();
    let cells: Vec<Vec<&str>> = names.iter().map(|name| vec![name.as_str(), "1/1", "Running", "0", "node-a"]).collect();
    let cells: Vec<&[&str]> = cells.iter().map(Vec::as_slice).collect();
    let statefulset = Case::new(include_str!("fixtures/workloads/statefulset.json")).rows("pods", POD_HEADERS, &cells);
    assert_eq!(demands(&statefulset), [MetricsDemand::NamespacePods("team-search".into())]);
    let section = statefulset.section("metrics");
    assert!(section.contains("  total Pods: 25 pods; pod-specs; sparkline"), "{section}");
    // Natural order, the first 20, and how many are left out of the lines (not of the total).
    assert_eq!(section.lines().filter(|line| line.starts_with("  pod ")).count(), 20, "{section}");
    assert!(section.contains("  pod kafka-2: ") && section.contains("  pod kafka-19: "), "{section}");
    assert!(!section.contains("  pod kafka-20: "), "{section}");
    assert!(section.ends_with("  +5 more\n"), "{section}");
}

#[test]
fn an_opensearch_cluster_groups_its_pods_by_node_pool() {
    let cluster = Case::new(include_str!("fixtures/opensearch/search-main.json")).rows(
        "pods",
        &["Name", "Ready", "Status", "label:opster.io/opensearch-nodepool"],
        &[
            &["search-main-masters-green-0", "1/1", "Running", "masters"],
            &["search-main-masters-green-1", "1/1", "Running", "masters"],
            &["search-main-nodes-green-0", "1/1", "Running", "nodes"],
            &["search-main-bootstrap-0", "1/1", "Running", ""],
        ],
    );
    assert_eq!(
        cluster.section("metrics"),
        "== metrics: Metrics (metrics)\n  demands: pods team-search opster.io/opensearch-cluster=search-main\n  total Pods: 4 pods; pod-specs; sparkline [/apis/opensearch.opster.io/v1/namespaces/team-search/opensearchclusters/search-main#pods/total]\n  group masters: 2 pods; pod-specs [/apis/opensearch.opster.io/v1/namespaces/team-search/opensearchclusters/search-main#pods/g/masters]\n  group nodes: 1 pods; pod-specs [/apis/opensearch.opster.io/v1/namespaces/team-search/opensearchclusters/search-main#pods/g/nodes]\n  group (none): 1 pods; pod-specs [/apis/opensearch.opster.io/v1/namespaces/team-search/opensearchclusters/search-main#pods/g/]\n"
    );
}

#[test]
fn the_generic_page_shows_metrics_only_for_pods_it_found() {
    let widget = |replicas: bool| {
        let mut spec = json!({"selector": {"matchLabels": {"app": "w1"}}});
        if replicas {
            spec["replicas"] = json!(2);
        }
        json!({
            "apiVersion": "demo.kuboid.dev/v1", "kind": "Widget",
            "metadata": {"name": "w1", "namespace": "team-search", "uid": "u1"},
            "spec": spec,
        })
    };
    let with_pods = Case::of(widget(true)).rows("pods", &["Name", "Ready", "Status"], &[&["w1-a", "1/1", "Running"]]);
    assert_eq!(
        with_pods.section("metrics"),
        "== metrics: Metrics (metrics)\n  demands: pods team-search app=w1\n  total Pods matching the selector: 1 pods; pod-specs; sparkline [/apis/demo.kuboid.dev/v1/namespaces/team-search/widgets/w1#pods/total]\n  pod w1-a: pod team-search/w1-a; pod-specs; ->pods/w1-a [/api/v1/namespaces/team-search/pods/w1-a#total]\n"
    );
    // No pods (`hide_empty`), or not shaped like a workload (the related query is not
    // planned): no section.
    assert_eq!(Case::of(widget(true)).section("metrics"), "");
    assert_eq!(Case::of(widget(false)).section("metrics"), "");
}

fn errors(yaml: &str) -> Vec<String> {
    PageRegistry::with_user_sources(vec![("page.yaml".to_owned(), yaml.to_owned())])
        .errors()
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_user_page_can_show_metrics() {
    let yaml = "match: {group: demo.kuboid.dev, kind: Widget}\nrelated:\n  workers:\n    kind: Pod\n    selector: {labels: {widget: \"{.metadata.name}\"}}\n    labels: [tier]\nsections:\n  - title: Usage\n    metrics: {of: workers, group_by: tier, limit: 5}\n";
    assert_eq!(errors(yaml), Vec::<String>::new());
    let registry = PageRegistry::with_user_sources(vec![("page.yaml".to_owned(), yaml.to_owned())]);
    let case = Case::of(json!({
        "apiVersion": "demo.kuboid.dev/v1", "kind": "Widget",
        "metadata": {"name": "w1", "namespace": "team-search", "uid": "u1"},
    }))
    .registry(registry)
    .rows(
        "workers",
        &["Name", "Ready", "Status", "label:tier"],
        &[&["w1-a", "1/1", "Running", "web"], &["w1-b", "1/1", "Running", "web"], &["w1-c", "1/1", "Running", "batch"]],
    );
    assert_eq!(
        case.section("usage"),
        "== usage: Usage (metrics)\n  demands: pods team-search widget=w1\n  total Pods: 3 pods; pod-specs; sparkline [/apis/demo.kuboid.dev/v1/namespaces/team-search/widgets/w1#workers/total]\n  group batch: 1 pods; pod-specs [/apis/demo.kuboid.dev/v1/namespaces/team-search/widgets/w1#workers/g/batch]\n  group web: 2 pods; pod-specs [/apis/demo.kuboid.dev/v1/namespaces/team-search/widgets/w1#workers/g/web]\n"
    );
}

/// Every way a `metrics` section is refused, with the messages docs/custom-pages.md shows.
#[test]
fn what_the_format_refuses() {
    let head = "match: {group: demo.kuboid.dev, kind: Widget}\n";
    let pods =
        "related:\n  workers: {kind: Pod, owned: true, labels: [tier]}\n  configs: {kind: ConfigMap, owned: true}\n";
    let one = |yaml: String| {
        let found = errors(&yaml);
        assert_eq!(found.len(), 1, "{yaml}\n{found:?}");
        found.into_iter().next().unwrap_or_default()
    };
    let guide = include_str!("../../../../docs/custom-pages.md");
    let promised = |message: &str| {
        assert!(guide.contains(message), "docs/custom-pages.md does not show this message:\n{message}");
    };

    let own = one(format!("{head}sections:\n  - title: M\n    metrics: self\n"));
    assert!(own.contains("`metrics: self` is for pages of the core kinds Pod and Node"), "{own}");
    promised(&own);
    let word = one(format!("{head}sections:\n  - title: M\n    metrics: pods\n"));
    assert!(word.contains("expected `self` or `{of: <related id>}`, found \"pods\""), "{word}");
    let unknown = one(format!("{head}{pods}sections:\n  - title: M\n    metrics: {{of: worker}}\n"));
    assert!(unknown.contains("worker"), "{unknown}");
    let not_pods = one(format!("{head}{pods}sections:\n  - title: M\n    metrics: {{of: configs}}\n"));
    assert!(not_pods.contains("related.configs does not list pods"), "{not_pods}");
    promised(&not_pods);
    let label = one(format!("{head}{pods}sections:\n  - title: M\n    metrics: {{of: workers, group_by: zone}}\n"));
    assert!(label.contains("the label \"zone\" is not captured by related.workers"), "{label}");
    let zero = one(format!("{head}{pods}sections:\n  - title: M\n    metrics: {{of: workers, limit: 0}}\n"));
    assert!(zero.contains("`limit` must be at least 1"), "{zero}");
    let many = one(format!("{head}{pods}sections:\n  - title: M\n    metrics: {{of: workers, limit: 51}}\n"));
    assert!(many.contains("`limit` can be at most 50"), "{many}");
    let two_bodies =
        one(format!("{head}{pods}sections:\n  - title: M\n    metrics: {{of: workers}}\n    related: workers\n"));
    assert!(two_bodies.contains("metrics"), "{two_bodies}");
    let misspelled = one(format!("{head}{pods}sections:\n  - title: M\n    metrics: {{of: workers, groupby: tier}}\n"));
    assert!(!misspelled.is_empty());

    // On the pages of pods and nodes `self` is fine.
    assert_eq!(errors("match: {kind: Pod}\nsections:\n  - {title: M, metrics: self}\n"), Vec::<String>::new());
    assert_eq!(errors("match: {kind: Node}\nsections:\n  - {title: M, metrics: self}\n"), Vec::<String>::new());
}
