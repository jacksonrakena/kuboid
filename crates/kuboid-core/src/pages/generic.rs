//! The fallback page (`generic.yaml`) and the children lookup behind `builtin: children`.

use super::PageContext;
use super::related::{QueryScope, RelatedQuery, TypeRef, plural_title, resolve_type};
use crate::object::KubeObject;

pub(super) const YAML: &str = include_str!("generic.yaml");

/// The kinds a controller commonly creates for its objects. Each is one list of the namespace
/// (with owner uids captured), shared by every object page open there. Pods are deliberately
/// not probed: a namespace can hold tens of thousands, and the pods of a custom resource are
/// reached through its workloads or a `selector` in a definition of its own. Neither are
/// Secrets.
const CHILD_KINDS: [(&str, &str); 7] = [
    ("apps", "Deployment"),
    ("apps", "StatefulSet"),
    ("apps", "DaemonSet"),
    ("batch", "Job"),
    ("", "Service"),
    ("", "ConfigMap"),
    ("", "PersistentVolumeClaim"),
];

/// One children query per common kind that discovery offers, in the object's namespace (ids
/// `children/<plural>`). Nothing for cluster-scoped objects: that would list whole
/// collections.
pub(super) fn children_queries(obj: &KubeObject, cx: &PageContext, out: &mut Vec<RelatedQuery>) {
    let (Some(namespace), Some(uid)) = (obj.namespace(), obj.uid()) else { return };
    for (group, kind) in CHILD_KINDS {
        let target = TypeRef::new(group, kind);
        let Some(ty) = resolve_type(cx.types, &target).filter(|ty| ty.namespaced && ty.listable()) else { continue };
        let mut query = RelatedQuery::new(
            format!("children/{}", ty.key.plural),
            plural_title(kind),
            target,
            QueryScope::Namespace(namespace.into()),
        );
        query.select.owner_uid = Some(uid.into());
        out.push(query);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use crate::pages::testing::Case;
    use crate::types::{Scope, TableQuery};

    fn object(kind: &str, spec: Json, status: Json) -> Json {
        json!({
            "apiVersion": "example.com/v1", "kind": kind,
            "metadata": {"name": "w1", "namespace": "team-search", "uid": "uid-w1", "generation": 4},
            "spec": spec, "status": status,
        })
    }

    trait TapName {
        fn tap_name(self, name: &str) -> Json;
    }

    impl TapName for Json {
        /// The object renamed, with the uid `uid-<name>`.
        fn tap_name(mut self, name: &str) -> Json {
            self["metadata"]["name"] = json!(name);
            self["metadata"]["uid"] = json!(format!("uid-{name}"));
            self
        }
    }

    /// Ids of the convention queries that would be sent (those without a problem).
    fn sent(case: &Case) -> Vec<String> {
        case.queries()
            .iter()
            .filter(|q| q.problem.is_none() && &*q.id != "self" && !q.id.starts_with("children/"))
            .map(|q| q.id.to_string())
            .collect()
    }

    #[test]
    fn a_crd_with_a_selector_and_replicas() {
        // An Argo-Rollout-like kind: pods are owned by ReplicaSets, so only the selector finds them.
        let case = Case::of(object(
            "Widget",
            json!({"replicas": 3, "selector": {"matchLabels": {"app": "w1"}}, "serviceAccountName": "w1"}),
            json!({"readyReplicas": 2, "availableReplicas": 2, "observedGeneration": 3, "phase": "Progressing"}),
        ))
        .rows(
            "pods",
            &["Name", "Ready", "Status", "Restarts", "Node"],
            &[&["w1-a", "1/1", "Running", "0", "node-a"], &["w1-b", "0/1", "Pending", "0", ""]],
        );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "replicas", "spec", "status", "reconciliation", "references", "metrics", "pods"]);
        assert_eq!(
            case.section("replicas"),
            "== replicas: Replicas (progress)\n  Ready 2/3 warn\n  Available 2/3 warn\n"
        );
        assert_eq!(
            case.section("reconciliation"),
            "== reconciliation: Reconciliation (fields)\n  Generation: 3 observed of 4\n"
        );
        assert_eq!(case.section("references"), "== references: References (fields)\n  Service account: ->w1\n");
        assert!(
            case.section("pods").starts_with(
                "== pods: Pods matching the selector (related) [1/2 ready warn]\n  (ready) 1/2 ready warn\n  [Pending warn] w1-b "
            ),
            "{dump}"
        );
        // The selector goes to the server; the list is not rolled up into the header because
        // the page cannot know that the selector means "my pods".
        let query = case.query("pods");
        let ty = crate::pages::resolve_type(&case.types, &query.target).expect("pods");
        assert_eq!(
            query.watches(ty),
            [(
                Scope::Namespace("team-search".into()),
                TableQuery { label_selector: Some("app=w1".into()), ..TableQuery::default() }
            )]
        );
        assert!(!dump.contains("Pods matching the selector 1/2"), "{dump}");

        // No ready replicas reported at all reads 0 of 3, not a missing bar.
        let none = Case::of(object("Widget", json!({"replicas": 3}), json!({})));
        assert_eq!(none.section("replicas"), "== replicas: Replicas (progress)\n  Ready 0/3 warn\n");
        assert!(none.page().diagnostics.is_empty());
    }

    #[test]
    fn selectors_that_select_nothing_useful_are_not_sent() {
        // An empty selector means "everything": never asked for, and no section.
        let all = Case::of(object("Widget", json!({"replicas": 1, "selector": {}}), json!({})));
        assert_eq!((sent(&all), all.section("pods")), (Vec::new(), String::new()));
        // Not a label selector at all.
        let odd = Case::of(object("Widget", json!({"replicas": 1, "selector": "app=w1"}), json!({})));
        assert_eq!(odd.section("pods"), "");
        assert!(odd.page().diagnostics.is_empty());
        // A plain label map (as a Service has) works like matchLabels.
        let map = Case::of(object(
            "Widget",
            json!({"template": {"spec": {}}, "selector": {"app": "w1", "tier": "db"}}),
            json!({}),
        ));
        assert_eq!(map.query("pods").select.labels.as_deref(), Some("app=w1,tier=db"));
    }

    #[test]
    fn a_selector_is_about_pods_only_on_objects_shaped_like_a_workload() {
        // A ServiceMonitor's selector selects Services: pods sharing the labels are not its.
        let monitor = Case::of(object("Widget", json!({"selector": {"matchLabels": {"app": "api"}}}), json!({})));
        assert!(!monitor.queries().iter().any(|q| &*q.id == "pods"), "no pod watch is planned");
        assert_eq!(monitor.section("pods"), "");
        // A replica count (even zero) or a pod template makes it a workload.
        for spec in [
            json!({"replicas": 0, "selector": {"matchLabels": {"app": "api"}}}),
            json!({"template": {"spec": {}}, "selector": {"matchLabels": {"app": "api"}}}),
        ] {
            let workload = Case::of(object("Widget", spec, json!({})));
            assert_eq!(workload.query("pods").select.labels.as_deref(), Some("app=api"));
        }
    }

    #[test]
    fn children_share_one_list_per_kind_and_namespace() {
        let child = |name: &str| object("Widget", json!({}), json!({})).tap_name(name);
        let (a, b) = (Case::of(child("a")), Case::of(child("b")));
        let watches = |case: &Case| -> Vec<(Scope, TableQuery)> {
            case.queries()
                .iter()
                .filter(|q| q.id.starts_with("children/"))
                .flat_map(|q| q.watches(crate::pages::resolve_type(&case.types, &q.target).expect("served")))
                .collect()
        };
        assert_eq!(watches(&a).len(), 7);
        assert_eq!(watches(&a), watches(&b), "two objects of a namespace ask for the same lists");
        assert!(watches(&a).iter().all(|(_, query)| query.owner_column && query.label_selector.is_none()));
        assert!(
            !a.queries().iter().any(|q| &*q.id == "children/pods"),
            "the pods of a namespace are never listed on a guess"
        );
        // Each page picks its own children out of the shared rows.
        let headers = ["Name", "Type", "owner:"];
        let rows: [&[&str]; 3] =
            [&["of-a", "ClusterIP", "uid-a"], &["of-b", "ClusterIP", "uid-b"], &["orphan", "ClusterIP", ""]];
        let a = a.rows("children/services", &headers, &rows);
        let b = b.rows("children/services", &headers, &rows);
        assert!(a.section("children").contains("Service/of-a") && !a.section("children").contains("of-b"));
        assert!(b.section("children").contains("Service/of-b") && !b.section("children").contains("orphan"));
    }

    #[test]
    fn target_references_are_looked_up_by_name() {
        // A KEDA-ScaledObject-like kind.
        let scaled = Case::of(object(
            "Widget",
            json!({"scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "api"}}),
            json!({}),
        ))
        .rows("scale_target", &["Name", "Ready", "Up-to-date", "Available"], &[&["api", "2/3", "3", "2"]]);
        let query = scaled.query("scale_target");
        assert_eq!(
            (&*query.target.group, &*query.target.kind, query.select.names[0].name.as_ref()),
            ("apps", "Deployment", "api")
        );
        assert_eq!(
            scaled.section("scale_target"),
            "== scale_target: Scale target (related) [0/1 ready warn]\n  (ready) 0/1 ready warn\n  [2/3 warn] api  2/3 | 3 | 2\n"
        );
        // A VPA-like kind whose target does not exist.
        let vpa = Case::of(object(
            "Widget",
            json!({"targetRef": {"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "db"}}),
            json!({}),
        ));
        assert!(vpa.section("target").contains("[Not found warn] db"), "{}", vpa.dump());
        // A reference without a kind is not guessed at.
        let vague = Case::of(object("Widget", json!({"targetRef": {"name": "db"}}), json!({})));
        assert_eq!((sent(&vague), vague.section("target")), (Vec::new(), String::new()));
    }

    #[test]
    fn an_object_with_nothing_but_a_name() {
        let case = Case::of(json!({"apiVersion": "example.com/v1", "kind": "Widget", "metadata": {"name": "w1"}}));
        let page = case.page();
        assert!(page.diagnostics.is_empty(), "{}", case.dump());
        assert!(page.sections.iter().all(|s| &*s.id == "metadata"), "{}", case.dump());
    }
}
