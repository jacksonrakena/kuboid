//! Turns a full object into the plain data the detail pane's header and Overview tab render.
//! Built once per object update (never per frame); every field tolerates missing data.

use gpui::SharedString;
use kuboid_core::dashboard::Tone;
use kuboid_core::format::parse_rfc3339;
use kuboid_core::object::KubeObject;
use kuboid_core::types::{ObjectRef, ResourceType};
use serde_json::Value;

use crate::session_state::resolve_kind;

/// Most top-level scalar `spec`/`status` fields shown before the list is cut off.
const MAX_SCALARS: usize = 24;

pub(super) struct Badge {
    pub text: SharedString,
    pub tone: Tone,
}

/// A name that links to its object when the type is known to discovery.
pub(super) struct Link {
    pub text: SharedString,
    pub target: Option<ObjectRef>,
}

pub(super) struct Owner {
    pub kind: SharedString,
    pub link: Link,
    pub controller: bool,
}

pub(super) struct Condition {
    pub ty: SharedString,
    pub status: Badge,
    pub reason: SharedString,
    pub message: SharedString,
    pub transitioned: Option<i64>,
}

pub(super) struct Container {
    pub name: SharedString,
    pub init: bool,
    pub image: SharedString,
    pub state: Badge,
    pub ready: Option<bool>,
    pub restarts: i64,
    /// Why the previous instance ended, e.g. `OOMKilled · exit 137`.
    pub last_termination: Option<SharedString>,
    pub last_terminated_at: Option<i64>,
}

pub(super) struct PodInfo {
    pub node: Option<Link>,
    pub pod_ip: Option<SharedString>,
    pub qos: Option<SharedString>,
    pub service_account: Option<Link>,
    pub containers: Vec<Container>,
}

pub(super) struct Summary {
    pub kind: SharedString,
    pub api_version: SharedString,
    pub uid: Option<SharedString>,
    pub resource_version: Option<SharedString>,
    pub created: Option<i64>,
    pub deleting: Option<i64>,
    /// Obvious status for the header: `status.phase`, else the `Ready` condition.
    pub badges: Vec<Badge>,
    pub namespace: Option<Link>,
    pub labels: Vec<(SharedString, SharedString)>,
    pub annotations: Vec<(SharedString, SharedString)>,
    pub owners: Vec<Owner>,
    pub finalizers: Vec<SharedString>,
    pub conditions: Vec<Condition>,
    pub pod: Option<PodInfo>,
    pub spec: Vec<(SharedString, SharedString)>,
    pub status: Vec<(SharedString, SharedString)>,
    /// The most recent timestamp shown as an age, to schedule the next repaint.
    pub youngest: Option<i64>,
}

pub(super) fn summarize(obj: &KubeObject, r: &ObjectRef, types: &[ResourceType]) -> Summary {
    let value = obj.value();
    let namespace = obj.namespace();
    let core = |plural: &str, namespace: Option<&str>, name: &str| Link {
        text: shared(name),
        target: types.iter().find(|t| t.key.group.is_empty() && &*t.key.plural == plural).map(|t| ObjectRef {
            ty: t.key.clone(),
            namespace: namespace.filter(|_| t.namespaced).map(Into::into),
            name: name.into(),
        }),
    };

    let conditions = conditions(value);
    let phase = value.pointer("/status/phase").and_then(Value::as_str);
    let mut badges = Vec::new();
    if let Some(phase) = phase {
        badges.push(Badge { text: shared(phase), tone: phase_tone(phase) });
    }
    if let Some(ready) = conditions.iter().find(|c| &*c.ty == "Ready") {
        let is_ready = &*ready.status.text == "True";
        // A pod that ran to completion is not ready by design, and a failed one says so already.
        let finished = phase.is_some_and(|p| matches!(p, "Succeeded" | "Failed")) || &*ready.reason == "PodCompleted";
        // A phase already says "fine"; only add the condition when it disagrees.
        if phase.is_none() || !is_ready && !finished && phase.is_some_and(|p| phase_tone(p) == Tone::Good) {
            badges.push(Badge {
                text: if is_ready { "Ready" } else { "Not ready" }.into(),
                tone: if is_ready { Tone::Good } else { Tone::Warn },
            });
        }
    }

    let owners = obj
        .owner_references()
        .into_iter()
        .map(|owner| Owner {
            kind: shared(owner.kind),
            controller: owner.controller,
            link: Link {
                text: shared(owner.name),
                target: resolve_kind(types, owner.api_version, owner.kind).map(|t| ObjectRef {
                    ty: t.key.clone(),
                    namespace: namespace.filter(|_| t.namespaced).map(Into::into),
                    name: owner.name.into(),
                }),
            },
        })
        .collect();

    let pod = (r.ty.group.is_empty() && &*r.ty.plural == "pods").then(|| pod_info(value, namespace, &core));
    let created = obj.creation_timestamp();
    let youngest = [created]
        .into_iter()
        .chain(conditions.iter().map(|c| c.transitioned))
        .chain(pod.iter().flat_map(|p| p.containers.iter().map(|c| c.last_terminated_at)))
        .flatten()
        .max();

    Summary {
        kind: shared(obj.kind().unwrap_or_default()),
        api_version: shared(obj.api_version().unwrap_or_default()),
        uid: obj.uid().map(shared),
        resource_version: obj.resource_version().map(shared),
        created,
        deleting: obj.deletion_timestamp(),
        badges,
        namespace: namespace.map(|ns| core("namespaces", None, ns)),
        labels: pairs(obj.labels()),
        annotations: pairs(obj.annotations()),
        owners,
        finalizers: strings(value.pointer("/metadata/finalizers")),
        conditions,
        pod,
        spec: scalars(value.get("spec")),
        status: scalars(value.get("status")),
        youngest,
    }
}

fn shared(text: &str) -> SharedString {
    SharedString::from(text.to_owned())
}

fn pairs<'a>(items: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<(SharedString, SharedString)> {
    items.map(|(k, v)| (shared(k), shared(v))).collect()
}

fn strings(value: Option<&Value>) -> Vec<SharedString> {
    list(value).iter().filter_map(Value::as_str).map(shared).collect()
}

fn list(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn time(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_str).and_then(parse_rfc3339)
}

fn phase_tone(phase: &str) -> Tone {
    match phase {
        "Running" | "Active" | "Bound" | "Succeeded" | "Available" | "Ready" | "Healthy" => Tone::Good,
        "Pending" | "Terminating" | "Released" | "Progressing" => Tone::Warn,
        "Failed" | "Lost" | "Error" | "Degraded" => Tone::Bad,
        _ => Tone::Neutral,
    }
}

/// Conditions where `True` is the bad state.
fn is_negative_condition(ty: &str) -> bool {
    ty.ends_with("Pressure")
        || ty.ends_with("Unavailable")
        || ty.ends_with("Failure")
        || ty.ends_with("Failed")
        || ty.ends_with("Degraded")
        || matches!(
            ty,
            "Stalled"
                | "Suspended"
                | "DisruptionTarget"
                | "FailureTarget"
                | "ScalingLimited"
                | "Terminating"
                | "NonStructuralSchema"
                | "NamesNotAccepted"
                | "Unschedulable"
        )
}

/// Conditions where `True` is known to be the good state. Anything else is not judged: a
/// controller is free to invent a condition whose `True` means trouble.
fn is_positive_condition(ty: &str) -> bool {
    ty.ends_with("Ready")
        || ty.ends_with("Available")
        || ty.ends_with("Initialized")
        || ty.ends_with("Scheduled")
        || ty.ends_with("Established")
        || ty.ends_with("Accepted")
        || ty.ends_with("Succeeded")
        || ty.ends_with("Healthy")
        || ty.ends_with("Synced")
        || ty.ends_with("Reconciled")
        || ty.ends_with("Resolved")
        || ty.ends_with("Bound")
        || ty.ends_with("Programmed")
        || matches!(
            ty,
            "Complete"
                | "Progressing"
                | "AbleToScale"
                | "ScalingActive"
                | "Approved"
                | "Issued"
                | "SuccessCriteriaMet"
                | "PodReadyToStartContainers"
        )
}

fn condition_tone(ty: &str, status: &str) -> Tone {
    match (status, is_negative_condition(ty), is_positive_condition(ty)) {
        ("True", true, _) => Tone::Bad,
        ("False", true, _) | ("True", false, true) => Tone::Good,
        ("False", false, true) => Tone::Warn,
        _ => Tone::Neutral,
    }
}

fn conditions(value: &Value) -> Vec<Condition> {
    list(value.pointer("/status/conditions"))
        .iter()
        .filter(|c| c.is_object())
        .map(|c| {
            let (ty, status) = (text(c, "type"), text(c, "status"));
            let tone = condition_tone(ty, status);
            Condition {
                ty: shared(ty),
                status: Badge { text: shared(if status.is_empty() { "Unknown" } else { status }), tone },
                reason: shared(text(c, "reason")),
                message: shared(text(c, "message")),
                transitioned: time(c, "lastTransitionTime").or_else(|| time(c, "lastUpdateTime")),
            }
        })
        .collect()
}

fn pod_info(value: &Value, namespace: Option<&str>, core: &impl Fn(&str, Option<&str>, &str) -> Link) -> PodInfo {
    let field = |pointer: &str| value.pointer(pointer).and_then(Value::as_str).filter(|s| !s.is_empty());
    let mut containers = Vec::new();
    for (init, spec, statuses) in [
        (true, "/spec/initContainers", "/status/initContainerStatuses"),
        (false, "/spec/containers", "/status/containerStatuses"),
    ] {
        let statuses = list(value.pointer(statuses));
        for spec in list(value.pointer(spec)) {
            let name = text(spec, "name");
            let status = statuses.iter().find(|s| text(s, "name") == name);
            containers.push(container(name, init, text(spec, "image"), status));
        }
    }
    PodInfo {
        node: field("/spec/nodeName").map(|node| core("nodes", None, node)),
        pod_ip: field("/status/podIP").map(shared),
        qos: field("/status/qosClass").map(shared),
        service_account: field("/spec/serviceAccountName")
            .or_else(|| field("/spec/serviceAccount"))
            .map(|sa| core("serviceaccounts", namespace, sa)),
        containers,
    }
}

fn container(name: &str, init: bool, image: &str, status: Option<&Value>) -> Container {
    let state = status.and_then(|s| s.get("state")).and_then(Value::as_object);
    let state = match state.and_then(|s| s.iter().next()) {
        Some((kind, detail)) => {
            let reason = text(detail, "reason");
            let exit = detail.get("exitCode").and_then(Value::as_i64);
            let (label, tone) = match kind.as_str() {
                "running" => ("Running", Tone::Good),
                "terminated" if exit == Some(0) => ("Terminated", Tone::Neutral),
                "terminated" => ("Terminated", Tone::Bad),
                "waiting" if reason.contains("BackOff") || reason.contains("Err") => ("Waiting", Tone::Bad),
                _ => ("Waiting", Tone::Warn),
            };
            let text = if reason.is_empty() { label.into() } else { format!("{label}: {reason}").into() };
            Badge { text, tone }
        }
        None => Badge { text: "Unknown".into(), tone: Tone::Neutral },
    };
    let last = status.and_then(|s| s.pointer("/lastState/terminated")).filter(|t| t.is_object());
    Container {
        name: shared(name),
        init,
        image: shared(image),
        state,
        ready: status.and_then(|s| s.get("ready")).and_then(Value::as_bool),
        restarts: status.and_then(|s| s.get("restartCount")).and_then(Value::as_i64).unwrap_or(0),
        last_termination: last.map(|t| {
            let reason = Some(text(t, "reason")).filter(|r| !r.is_empty()).unwrap_or("Terminated");
            match t.get("exitCode").and_then(Value::as_i64) {
                Some(code) => format!("{reason} · exit {code}").into(),
                None => shared(reason),
            }
        }),
        last_terminated_at: last.and_then(|t| time(t, "finishedAt")),
    }
}

/// Top-level scalar fields of `spec` or `status`, in server order.
fn scalars(value: Option<&Value>) -> Vec<(SharedString, SharedString)> {
    let Some(fields) = value.and_then(Value::as_object) else { return Vec::new() };
    fields
        .iter()
        .filter_map(|(key, value)| {
            let text = match value {
                Value::String(s) if !s.is_empty() => shared(s),
                Value::Number(n) => n.to_string().into(),
                Value::Bool(b) => b.to_string().into(),
                _ => return None,
            };
            Some((shared(key), text))
        })
        .take(MAX_SCALARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use kuboid_core::types::TypeKey;
    use serde_json::json;

    use super::*;

    fn ty(group: &str, version: &str, plural: &str, kind: &str, namespaced: bool) -> ResourceType {
        ResourceType {
            key: TypeKey::new(group, version, plural),
            kind: kind.into(),
            namespaced,
            verbs: Vec::new(),
            short_names: Vec::new(),
            categories: Vec::new(),
        }
    }

    #[test]
    fn summarizes_a_pod() {
        let types = [
            ty("", "v1", "pods", "Pod", true),
            ty("", "v1", "nodes", "Node", false),
            ty("", "v1", "namespaces", "Namespace", false),
            ty("apps", "v1beta1", "replicasets", "ReplicaSet", true),
            ty("apps", "v1", "replicasets", "ReplicaSet", true),
        ];
        let pod = KubeObject::new(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {
                "name": "api-0", "namespace": "prod", "uid": "u1",
                "creationTimestamp": "2024-01-01T00:00:00Z",
                "labels": {"app": "api"},
                "finalizers": ["example.com/hold"],
                "ownerReferences": [
                    {"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "api", "uid": "u2", "controller": true},
                    {"apiVersion": "example.com/v1", "kind": "Widget", "name": "w", "uid": "u3"}
                ]
            },
            "spec": {
                "nodeName": "node-1", "serviceAccountName": "api", "restartPolicy": "Always",
                "initContainers": [{"name": "init", "image": "busybox"}],
                "containers": [{"name": "app", "image": "api:1"}, {"name": "sidecar", "image": "envoy"}]
            },
            "status": {
                "phase": "Running", "podIP": "10.0.0.1", "qosClass": "Burstable",
                "conditions": [
                    {"type": "Ready", "status": "False", "reason": "ContainersNotReady",
                     "lastTransitionTime": "2024-01-02T00:00:00Z"},
                    {"type": "DiskPressure", "status": "False"}
                ],
                "initContainerStatuses": [
                    {"name": "init", "ready": true, "restartCount": 0,
                     "state": {"terminated": {"reason": "Completed", "exitCode": 0}}}
                ],
                "containerStatuses": [{
                    "name": "app", "ready": false, "restartCount": 4,
                    "state": {"waiting": {"reason": "CrashLoopBackOff"}},
                    "lastState": {"terminated": {"reason": "OOMKilled", "exitCode": 137,
                                                 "finishedAt": "2024-01-03T00:00:00Z"}}
                }]
            }
        }));
        let r = ObjectRef { ty: types[0].key.clone(), namespace: Some("prod".into()), name: "api-0".into() };
        let s = summarize(&pod, &r, &types);

        let badges: Vec<_> = s.badges.iter().map(|b| (&*b.text, b.tone)).collect();
        assert_eq!(badges, [("Running", Tone::Good), ("Not ready", Tone::Warn)]);
        assert_eq!(s.namespace.as_ref().and_then(|l| l.target.as_ref()).map(|t| &*t.name), Some("prod"));
        assert_eq!(s.labels.len(), 1);
        assert_eq!(s.finalizers.len(), 1);

        // The exact apiVersion wins over another served version; unknown kinds stay unlinked.
        let owner = s.owners[0].link.target.as_ref().expect("resolved owner");
        assert_eq!((&*owner.ty.version, owner.namespace.as_deref()), ("v1", Some("prod")));
        assert!(s.owners[0].controller && s.owners[1].link.target.is_none());

        assert_eq!((s.conditions[0].status.tone, s.conditions[1].status.tone), (Tone::Warn, Tone::Good));

        let pod = s.pod.expect("pod info");
        let node = pod.node.and_then(|l| l.target).expect("node link");
        assert_eq!((&*node.name, node.namespace), ("node-1", None));
        assert!(pod.service_account.is_some_and(|l| l.target.is_none()));
        let [init, app, sidecar] = &pod.containers[..] else { panic!("three containers") };
        assert!(init.init && init.state.tone == Tone::Neutral);
        assert_eq!((&*app.state.text, app.state.tone, app.restarts), ("Waiting: CrashLoopBackOff", Tone::Bad, 4));
        assert_eq!(app.last_termination.as_deref(), Some("OOMKilled · exit 137"));
        assert_eq!((&*sidecar.state.text, sidecar.ready), ("Unknown", None));

        assert_eq!(s.youngest, app.last_terminated_at);
        assert!(s.spec.iter().any(|(k, v)| &**k == "restartPolicy" && &**v == "Always"));
    }

    #[test]
    fn a_completed_pod_is_not_flagged_as_not_ready() {
        let r = ObjectRef { ty: TypeKey::new("", "v1", "pods"), namespace: Some("jobs".into()), name: "x".into() };
        let badges = |phase: &str, reason: &str| {
            let pod = KubeObject::new(json!({
                "apiVersion": "v1", "kind": "Pod", "metadata": {"name": "x", "namespace": "jobs"},
                "status": {"phase": phase, "conditions": [{"type": "Ready", "status": "False", "reason": reason}]}
            }));
            summarize(&pod, &r, &[]).badges.into_iter().map(|b| (b.text.to_string(), b.tone)).collect::<Vec<_>>()
        };
        assert_eq!(badges("Succeeded", "PodCompleted"), [("Succeeded".to_string(), Tone::Good)]);
        assert_eq!(badges("Failed", "PodFailed"), [("Failed".to_string(), Tone::Bad)]);
        // Still running but not ready: the condition is what tells the user.
        assert_eq!(
            badges("Running", "ContainersNotReady"),
            [("Running".to_string(), Tone::Good), ("Not ready".to_string(), Tone::Warn)]
        );
    }

    #[test]
    fn condition_tones_follow_the_polarity_of_the_type() {
        // True is bad for these, whatever the resource.
        for ty in ["DiskPressure", "NetworkUnavailable", "ReplicaFailure", "DisruptionTarget", "FailureTarget"] {
            assert_eq!((condition_tone(ty, "True"), condition_tone(ty, "False")), (Tone::Bad, Tone::Good), "{ty}");
        }
        assert_eq!(condition_tone("ScalingLimited", "True"), Tone::Bad);
        assert_eq!(condition_tone("Failed", "True"), Tone::Bad);
        // True is good for the well-known positive ones.
        for ty in ["Ready", "ContainersReady", "PodScheduled", "Initialized", "Available", "Complete", "Established"] {
            assert_eq!((condition_tone(ty, "True"), condition_tone(ty, "False")), (Tone::Good, Tone::Warn), "{ty}");
        }
        // An unknown type is shown without a verdict.
        assert_eq!(condition_tone("PodReadyToStartContainers", "True"), Tone::Good);
        assert_eq!(condition_tone("SomethingCustom", "True"), Tone::Neutral);
        assert_eq!(condition_tone("SomethingCustom", "False"), Tone::Neutral);
        assert_eq!(condition_tone("Ready", "Unknown"), Tone::Neutral);
    }

    #[test]
    fn tolerates_an_empty_object() {
        let r = ObjectRef { ty: TypeKey::new("", "v1", "pods"), namespace: None, name: "x".into() };
        let s = summarize(&KubeObject::new(json!({})), &r, &[]);
        assert!(s.badges.is_empty() && s.conditions.is_empty() && s.created.is_none());
        assert!(s.pod.is_some_and(|p| p.containers.is_empty() && p.node.is_none()));
    }
}
