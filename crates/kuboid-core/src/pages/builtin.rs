//! What every page gets without describing it: the Metadata section, owners, conditions with
//! a verdict, scalar `spec` / `status` fields, printer columns and the default header badges.
//! Also the pod container table, which the Pod page and anything else showing containers of a
//! live pod can reuse.

use std::sync::Arc;

use serde_json::Value as Json;

use super::PageContext;
use super::model::{Badge, Condition, DataTable, Field, Link, Section, SectionBody, Tone, Value, limits};
use super::related::{RelatedData, RelatedSet, TypeRef, resolve_type};
use super::template::{clip, default_tone};
use crate::format::parse_rfc3339;
use crate::object::KubeObject;
use crate::types::{Cell, ObjectRef, ResourceType};

fn list(value: Option<&Json>) -> &[Json] {
    value.and_then(Json::as_array).map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Json, key: &str) -> &'a str {
    value.get(key).and_then(Json::as_str).unwrap_or_default()
}

fn time(value: &Json, key: &str) -> Option<i64> {
    value.get(key).and_then(Json::as_str).and_then(parse_rfc3339)
}

/// A link to the object `name` of kind `r`, unresolved (plain text) when discovery does not
/// offer the kind or a namespaced kind has no namespace to look in.
pub fn link_to(types: &[ResourceType], r: &TypeRef, namespace: Option<&str>, name: &str) -> Link {
    let target = resolve_type(types, r).and_then(|ty| {
        let namespace = namespace.filter(|_| ty.namespaced).map(Arc::from);
        (!ty.namespaced || namespace.is_some()).then(|| ObjectRef { ty: ty.key.clone(), namespace, name: name.into() })
    });
    Link { text: name.into(), target, prefix: None, tone: None }
}

/// The live status of `target` when some by-name related query looked it up: its health, or
/// warn when the lookup answered and the object is not there (or is another object).
pub fn live_tone(related: &RelatedData, target: &ObjectRef) -> Option<Tone> {
    related.sets.iter().filter(|set| set.query.is_by_name()).find_map(|set| {
        let ty = set.ty.filter(|ty| ty.key == target.ty)?;
        let expected = set.query.select.names.iter().find(|n| n.name == target.name)?;
        let found = |row: &&&crate::types::Row| {
            row.name == target.name && (!ty.namespaced || row.namespace == target.namespace)
        };
        match set.rows.iter().find(found) {
            Some(row) if expected.uid.as_ref().is_some_and(|uid| **uid != *row.uid) => Some(Tone::Warn),
            Some(row) => Some(set.health(row).tone),
            None => set.is_ready().then_some(Tone::Warn),
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------------------------

/// The annotation `kubectl apply` leaves behind: a copy of the whole object, data included.
pub const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
/// What a page shows instead of the [`LAST_APPLIED`] annotation of a Secret.
pub const LAST_APPLIED_HIDDEN: &str = "(hidden: it repeats the secret data)";

/// How many bytes a base64 text decodes to, from its length and padding alone: the content is
/// never decoded (or even looked at beyond the trailing `=`).
pub fn decoded_len(encoded: &str) -> usize {
    let bytes = encoded.trim_end().as_bytes();
    let padding = bytes.iter().rev().take(2).take_while(|b| **b == b'=').count();
    let unpadded = bytes.len() - padding;
    unpadded / 4 * 3 + [0, 0, 1, 2][unpadded % 4]
}

/// A core `Secret` as pages are allowed to see it; `None` for any other kind.
///
/// Every value of `data` is replaced by its decoded size in bytes and every value of
/// `stringData` by its length (numbers, so `as: bytes` works), and the last-applied
/// annotation, which repeats the data, by a note. This is what [`super::PageSpec`] evaluates
/// for a Secret, so no definition (built-in or a user's), hook or default section can put a
/// secret value, encoded or decoded, into the page model.
pub fn redacted(obj: &KubeObject, cx: &PageContext) -> Option<KubeObject> {
    if !(cx.ty.key.group.is_empty() && cx.ty.kind.eq_ignore_ascii_case("Secret")) {
        return None;
    }
    let sizes = |value: &Json, size: fn(&str) -> usize| match value {
        Json::Object(map) => Json::Object(
            map.iter().map(|(key, value)| (key.clone(), Json::from(value.as_str().map_or(0, size)))).collect(),
        ),
        // Not a map: nothing of it is kept.
        _ => Json::Null,
    };
    let Json::Object(fields) = obj.value() else { return Some(KubeObject::new(Json::Null)) };
    let mut out = serde_json::Map::with_capacity(fields.len());
    for (key, value) in fields {
        let value = match key.as_str() {
            "data" => sizes(value, decoded_len),
            "stringData" => sizes(value, str::len),
            "metadata" => {
                let mut metadata = value.clone();
                if let Some(hidden) = metadata.pointer_mut("/annotations").and_then(|a| a.get_mut(LAST_APPLIED)) {
                    *hidden = Json::from(LAST_APPLIED_HIDDEN);
                }
                metadata
            }
            _ => value.clone(),
        };
        out.insert(key.clone(), value);
    }
    Some(KubeObject::new(Json::Object(out)))
}

// ---------------------------------------------------------------------------------------------
// Header badges
// ---------------------------------------------------------------------------------------------

fn phase_tone(phase: &str) -> Tone {
    match phase {
        "Running" | "Active" | "Bound" | "Succeeded" | "Available" | "Ready" | "Healthy" => Tone::Good,
        "Pending" | "Terminating" | "Released" | "Progressing" => Tone::Warn,
        "Failed" | "Lost" | "Error" | "Degraded" => Tone::Bad,
        _ => Tone::Neutral,
    }
}

/// The obvious status for the header when a definition names no badges: `status.phase`, and
/// the `Ready` condition when there is no phase or when it disagrees with a healthy phase.
pub fn default_badges(value: &Json) -> Vec<Badge> {
    let phase = value.pointer("/status/phase").and_then(Json::as_str).filter(|phase| !phase.is_empty());
    let mut badges = Vec::new();
    if let Some(phase) = phase {
        badges.push(Badge::new(phase, phase_tone(phase)));
    }
    let conditions = list(value.pointer("/status/conditions"));
    if let Some(ready) = conditions.iter().find(|c| text(c, "type") == "Ready") {
        let is_ready = text(ready, "status") == "True";
        // A pod that ran to completion is not ready by design, and a failed one says so already.
        let finished =
            phase.is_some_and(|p| matches!(p, "Succeeded" | "Failed")) || text(ready, "reason") == "PodCompleted";
        // A phase already says "fine"; only add the condition when it disagrees.
        if phase.is_none() || !is_ready && !finished && phase.is_some_and(|p| phase_tone(p) == Tone::Good) {
            badges.push(if is_ready { Badge::new("Ready", Tone::Good) } else { Badge::new("Not ready", Tone::Warn) });
        }
    }
    badges
}

// ---------------------------------------------------------------------------------------------
// Conditions
// ---------------------------------------------------------------------------------------------

/// Conditions where `True` is the bad state. `ScalingLimited` (an autoscaler resting at its
/// minimum or maximum) and `Suspended` (a Job someone paused) are deliberately not here: they
/// describe a state, not a fault, and the page's header says what it means.
fn is_negative_condition(ty: &str) -> bool {
    ty.ends_with("Pressure")
        || ty.ends_with("Unavailable")
        || ty.ends_with("Failure")
        || ty.ends_with("Failed")
        || ty.ends_with("Degraded")
        || matches!(
            ty,
            "Stalled"
                | "DisruptionTarget"
                | "FailureTarget"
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

/// The verdict on a condition: good, warn, bad, or neutral when its type is not known. A
/// condition of a known type whose status is `Unknown` (a node that stopped reporting) is a
/// warning: nobody can vouch for it.
pub fn condition_tone(ty: &str, status: &str) -> Tone {
    match (status, is_negative_condition(ty), is_positive_condition(ty)) {
        ("True", true, _) => Tone::Bad,
        ("False", true, _) | ("True", false, true) => Tone::Good,
        ("False", false, true) => Tone::Warn,
        ("Unknown", true, _) | ("Unknown", _, true) => Tone::Warn,
        _ => Tone::Neutral,
    }
}

/// A `conditions` array as the page shows it.
pub fn conditions(items: &[Json]) -> Vec<Condition> {
    items
        .iter()
        .filter(|c| c.is_object())
        .take(limits::MAX_TABLE_ROWS)
        .map(|c| {
            let (ty, status) = (text(c, "type"), text(c, "status"));
            Condition {
                ty: ty.into(),
                status: Badge::new(if status.is_empty() { "Unknown" } else { status }, condition_tone(ty, status)),
                reason: text(c, "reason").into(),
                message: clip(text(c, "message"), limits::MAX_TEXT),
                transitioned: time(c, "lastTransitionTime").or_else(|| time(c, "lastUpdateTime")),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Sections
// ---------------------------------------------------------------------------------------------

/// Age, namespace, uid, resource version, labels, annotations, owners (with their live status
/// when the page looked them up) and finalizers.
pub fn metadata(obj: &KubeObject, related: &RelatedData, cx: &PageContext) -> Section {
    let mut fields = Vec::new();
    if let Some(created) = obj.creation_timestamp() {
        fields.push(Field::new("Created", Value::Time(created)));
    }
    if let Some(deleting) = obj.deletion_timestamp() {
        fields.push(Field::new("Deletion requested", Value::Time(deleting)));
    }
    if let Some(namespace) = obj.namespace() {
        fields.push(Field::new(
            "Namespace",
            Value::Link(link_to(cx.types, &TypeRef::new("", "Namespace"), None, namespace)),
        ));
    }
    if let Some(uid) = obj.uid() {
        fields.push(Field::new("UID", Value::mono(uid)));
    }
    if let Some(version) = obj.resource_version() {
        fields.push(Field::new("Resource version", Value::mono(version)));
    }
    if let Some(generation) = obj.value().pointer("/metadata/generation").and_then(Json::as_i64) {
        fields.push(Field::new("Generation", Value::text(generation.to_string())));
    }
    let pairs = |items: &mut dyn Iterator<Item = (&str, &str)>| -> Vec<(Arc<str>, Arc<str>)> {
        items.map(|(k, v)| (Arc::from(k), Arc::from(v))).collect()
    };
    let labels = pairs(&mut obj.labels());
    if !labels.is_empty() {
        fields.push(Field::new("Labels", Value::Pairs(labels)));
    }
    let annotations = pairs(&mut obj.annotations());
    if !annotations.is_empty() {
        fields.push(Field::new("Annotations", Value::Pairs(annotations)));
    }
    let owners: Vec<Value> = owner_links(obj, related, cx).into_iter().map(Value::Link).collect();
    if !owners.is_empty() {
        fields.push(Field::new("Owners", Value::List(owners)));
    }
    let finalizers: Vec<Value> =
        list(obj.value().pointer("/metadata/finalizers")).iter().filter_map(Json::as_str).map(Value::mono).collect();
    if !finalizers.is_empty() {
        fields.push(Field::new("Finalizers", Value::List(finalizers)));
    }
    Section::new("metadata", "Metadata", SectionBody::Fields(fields))
}

/// One link per `metadata.ownerReferences` entry: the kind as a prefix, the exact apiVersion
/// preferred over another served version, and a status dot once the owner was looked up.
pub fn owner_links(obj: &KubeObject, related: &RelatedData, cx: &PageContext) -> Vec<Link> {
    obj.owner_references()
        .into_iter()
        .filter(|owner| !owner.name.is_empty())
        .map(|owner| {
            let mut link = link_to(
                cx.types,
                &TypeRef::from_api_version(owner.api_version, owner.kind),
                obj.namespace(),
                owner.name,
            );
            link.prefix = Some(owner.kind.into());
            link.tone = link.target.as_ref().and_then(|target| live_tone(related, target));
            link
        })
        .collect()
}

/// Top-level scalar fields of `spec` or `status`, in server order.
pub fn scalars(value: Option<&Json>) -> Vec<Field> {
    let Some(fields) = value.and_then(Json::as_object) else { return Vec::new() };
    fields
        .iter()
        .filter_map(|(key, value)| {
            let text = match value {
                Json::String(s) if !s.is_empty() => clip(s, limits::MAX_TEXT),
                Json::Number(n) => n.to_string().into(),
                Json::Bool(b) => b.to_string().into(),
                _ => return None,
            };
            Some(Field::new(key.as_str(), Value::Text(text)))
        })
        .take(limits::MAX_SCALARS)
        .collect()
}

/// The printer columns of the object's own Table row (the `self` query), as fields: what
/// `kubectl get -o wide` prints, live. `Name`, `Age` and `Namespace` are skipped.
pub fn printer_columns(set: &RelatedSet) -> Vec<Field> {
    let Some(row) = set.rows.first() else { return Vec::new() };
    let skipped = |name: &str| ["name", "age", "namespace"].iter().any(|skip| name.eq_ignore_ascii_case(skip));
    set.columns
        .iter()
        .zip(row.cells.iter())
        .filter(|(column, _)| !skipped(&column.name) && !matches!(&*column.format, "label" | "owner"))
        .filter_map(|(column, cell)| {
            let value = match cell {
                Cell::Empty => return None,
                Cell::Time(unix) => Value::Time(*unix),
                Cell::Bool(b) => Value::text(if *b { "Yes" } else { "No" }),
                Cell::Int(n) => Value::text(n.to_string()),
                Cell::Num(n) => Value::text(n.to_string()),
                Cell::Text(text) => {
                    let text = text.trim();
                    if text.is_empty() || text == "<none>" {
                        return None;
                    }
                    let status =
                        ["status", "phase", "health", "state"].iter().any(|s| column.name.eq_ignore_ascii_case(s));
                    match default_tone(text) {
                        tone if status && tone != Tone::Neutral => Value::badge(text, tone),
                        _ => Value::Text(clip(text, limits::MAX_TEXT)),
                    }
                }
            };
            Some(Field::new(column.name.clone(), value))
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Pod containers
// ---------------------------------------------------------------------------------------------

/// One row per container of a pod (`spec.initContainers` then `spec.containers`), joined with
/// its status: state, readiness, restarts and why the previous instance ended.
///
/// Columns: Name, Image, State, Ready, Restarts, Last termination, Ended.
pub fn pod_containers(pod: &Json) -> DataTable {
    let mut rows = Vec::new();
    for (init, spec, statuses) in [
        (true, "/spec/initContainers", "/status/initContainerStatuses"),
        (false, "/spec/containers", "/status/containerStatuses"),
    ] {
        let statuses = list(pod.pointer(statuses));
        for spec in list(pod.pointer(spec)) {
            let name = text(spec, "name");
            let status = statuses.iter().find(|s| text(s, "name") == name);
            rows.push(container_row(name, init, text(spec, "image"), status));
        }
    }
    DataTable::sized(
        &["Name", "Image", "State", "Ready", "Restarts", "Last termination", "Ended"],
        Some(1),
        rows,
        "No containers",
    )
}

/// The state of a container as a badge: `Running`, `Waiting: CrashLoopBackOff`,
/// `Terminated: Completed`, or `Unknown` without a status.
pub fn container_state(status: Option<&Json>) -> Badge {
    let state = status.and_then(|s| s.get("state")).and_then(Json::as_object);
    match state.and_then(|s| s.iter().next()) {
        Some((kind, detail)) => {
            let reason = text(detail, "reason");
            let exit = detail.get("exitCode").and_then(Json::as_i64);
            let (label, tone) = match kind.as_str() {
                "running" => ("Running", Tone::Good),
                "terminated" if exit == Some(0) => ("Terminated", Tone::Neutral),
                "terminated" => ("Terminated", Tone::Bad),
                "waiting" if reason.contains("BackOff") || reason.contains("Err") => ("Waiting", Tone::Bad),
                _ => ("Waiting", Tone::Warn),
            };
            Badge::new(if reason.is_empty() { label.to_owned() } else { format!("{label}: {reason}") }, tone)
        }
        None => Badge::new("Unknown", Tone::Neutral),
    }
}

/// Why the previous instance of a container ended (`OOMKilled · exit 137`) and when.
pub fn last_termination(status: Option<&Json>) -> Option<(String, Option<i64>)> {
    let last = status.and_then(|s| s.pointer("/lastState/terminated")).filter(|t| t.is_object())?;
    let reason = Some(text(last, "reason")).filter(|r| !r.is_empty()).unwrap_or("Terminated");
    let why = match last.get("exitCode").and_then(Json::as_i64) {
        Some(code) => format!("{reason} · exit {code}"),
        None => reason.to_owned(),
    };
    Some((why, time(last, "finishedAt")))
}

fn container_row(name: &str, init: bool, image: &str, status: Option<&Json>) -> Vec<Value> {
    let ready = status.and_then(|s| s.get("ready")).and_then(Json::as_bool);
    let restarts = status.and_then(|s| s.get("restartCount")).and_then(Json::as_i64).unwrap_or(0);
    let last = last_termination(status);
    let name = if init {
        Value::List(vec![Value::mono(name), Value::badge("init", Tone::Neutral)])
    } else {
        Value::mono(name)
    };
    vec![
        name,
        Value::mono(image),
        Value::Badge(container_state(status)),
        match ready {
            Some(true) => Value::text("Yes"),
            Some(false) => Value::text("No"),
            None => Value::Missing,
        },
        if restarts > 0 { Value::badge(restarts.to_string(), Tone::Warn) } else { Value::text("0") },
        last.as_ref().map_or(Value::Missing, |(why, _)| Value::text(why.as_str())),
        last.and_then(|(_, at)| at).map_or(Value::Missing, Value::Time),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::pages::testing::{self, Case};

    // The four tests of the old `detail_summary.rs`, on the page model.

    #[test]
    fn summarizes_a_pod() {
        let types = vec![
            testing::ty("", "v1", "pods", "Pod", true),
            testing::ty("", "v1", "nodes", "Node", false),
            testing::ty("", "v1", "namespaces", "Namespace", false),
            testing::ty("apps", "v1beta1", "replicasets", "ReplicaSet", true),
            testing::ty("apps", "v1", "replicasets", "ReplicaSet", true),
        ];
        let pod = json!({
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
        });
        let case = Case::with_types(pod.clone(), types);
        let page = case.page();

        let badges: Vec<_> = page.header.badges.iter().map(|b| (&*b.text, b.tone)).collect();
        // The Pod page names the status as `kubectl get` does: what the failing container says.
        assert_eq!(badges, [("CrashLoopBackOff", Tone::Bad)]);

        let SectionBody::Fields(fields) = &page.section("metadata").expect("metadata").body else { panic!("fields") };
        let field =
            |label: &str| &fields.iter().find(|f| &*f.label == label).unwrap_or_else(|| panic!("{label}")).value;
        let Value::Link(namespace) = field("Namespace") else { panic!("namespace link") };
        assert_eq!(namespace.target.as_ref().map(|t| (&*t.name, t.namespace.clone())), Some(("prod", None)));
        assert!(matches!(field("Labels"), Value::Pairs(pairs) if pairs.len() == 1));
        assert!(matches!(field("Finalizers"), Value::List(items) if items.len() == 1));

        // The exact apiVersion wins over another served version; unknown kinds stay unlinked.
        let Value::List(owners) = field("Owners") else { panic!("owners") };
        let [Value::Link(replicaset), Value::Link(widget)] = &owners[..] else { panic!("two owners") };
        let owner = replicaset.target.as_ref().expect("resolved owner");
        assert_eq!((&*owner.ty.version, owner.namespace.as_deref()), ("v1", Some("prod")));
        assert_eq!((replicaset.prefix.as_deref(), widget.target.is_none()), (Some("ReplicaSet"), true));

        let SectionBody::Conditions(conditions) = &page.section("conditions").expect("conditions").body else {
            panic!("conditions")
        };
        assert_eq!((conditions[0].status.tone, conditions[1].status.tone), (Tone::Warn, Tone::Good));

        let table = pod_containers(&pod);
        let [init, app, sidecar] = &table.rows[..] else { panic!("three containers") };
        assert!(matches!(&init[0], Value::List(parts) if parts.len() == 2), "init containers are marked");
        assert_eq!(init[2], Value::badge("Terminated: Completed", Tone::Neutral));
        assert_eq!(app[2], Value::badge("Waiting: CrashLoopBackOff", Tone::Bad));
        assert_eq!(app[4], Value::badge("4", Tone::Warn));
        assert_eq!(app[5], Value::text("OOMKilled · exit 137"));
        assert_eq!((&sidecar[2], &sidecar[3]), (&Value::badge("Unknown", Tone::Neutral), &Value::Missing));
        let ended = parse_rfc3339("2024-01-03T00:00:00Z").expect("time");
        assert_eq!(app[6], Value::Time(ended));

        // The pod page shows that table, and its newest timestamp drives the ticker.
        assert!(
            matches!(&page.section("containers").expect("containers").body, SectionBody::Table(t) if t.rows.len() == 3)
        );
        assert_eq!(page.youngest, Some(ended));
        let spec = scalars(pod.get("spec"));
        assert!(spec.iter().any(|f| &*f.label == "restartPolicy" && f.value == Value::text("Always")));
    }

    #[test]
    fn a_completed_pod_is_not_flagged_as_not_ready() {
        let badges = |phase: &str, reason: &str| {
            let pod = json!({
                "apiVersion": "v1", "kind": "Pod", "metadata": {"name": "x", "namespace": "jobs"},
                "status": {"phase": phase, "conditions": [{"type": "Ready", "status": "False", "reason": reason}]}
            });
            default_badges(&pod).into_iter().map(|b| (b.text.to_string(), b.tone)).collect::<Vec<_>>()
        };
        assert_eq!(badges("Succeeded", "PodCompleted"), [("Succeeded".to_string(), Tone::Good)]);
        assert_eq!(badges("Failed", "PodFailed"), [("Failed".to_string(), Tone::Bad)]);
        // Still running but not ready: the condition is what tells the user.
        assert_eq!(
            badges("Running", "ContainersNotReady"),
            [("Running".to_string(), Tone::Good), ("Not ready".to_string(), Tone::Warn)]
        );
        // No phase: the Ready condition is the status.
        let widget = json!({"status": {"conditions": [{"type": "Ready", "status": "True"}]}});
        assert_eq!(default_badges(&widget), [Badge::new("Ready", Tone::Good)]);
    }

    #[test]
    fn condition_tones_follow_the_polarity_of_the_type() {
        // True is bad for these, whatever the resource.
        for ty in ["DiskPressure", "NetworkUnavailable", "ReplicaFailure", "DisruptionTarget", "FailureTarget"] {
            assert_eq!((condition_tone(ty, "True"), condition_tone(ty, "False")), (Tone::Bad, Tone::Good), "{ty}");
        }
        assert_eq!(condition_tone("Failed", "True"), Tone::Bad);
        // States, not faults: an autoscaler resting at its minimum, a Job someone paused.
        assert_eq!(condition_tone("ScalingLimited", "True"), Tone::Neutral);
        assert_eq!(condition_tone("Suspended", "True"), Tone::Neutral);
        // Nobody can vouch for a known condition whose status is Unknown.
        assert_eq!(condition_tone("Ready", "Unknown"), Tone::Warn);
        assert_eq!(condition_tone("MemoryPressure", "Unknown"), Tone::Warn);
        assert_eq!(condition_tone("SomethingCustom", "Unknown"), Tone::Neutral);
        // True is good for the well-known positive ones.
        for ty in ["Ready", "ContainersReady", "PodScheduled", "Initialized", "Available", "Complete", "Established"] {
            assert_eq!((condition_tone(ty, "True"), condition_tone(ty, "False")), (Tone::Good, Tone::Warn), "{ty}");
        }
        // An unknown type is shown without a verdict.
        assert_eq!(condition_tone("PodReadyToStartContainers", "True"), Tone::Good);
        assert_eq!(condition_tone("SomethingCustom", "True"), Tone::Neutral);
        assert_eq!(condition_tone("SomethingCustom", "False"), Tone::Neutral);
        let shown = conditions(&[json!({"type": "Ready"}), json!("not an object")]);
        assert_eq!((shown.len(), &*shown[0].status.text), (1, "Unknown"));
    }

    #[test]
    fn tolerates_an_empty_object() {
        let case = Case::with_types(json!({}), vec![testing::ty("", "v1", "pods", "Pod", true)]);
        let page = case.page_for_kind("Pod");
        assert!(page.header.badges.is_empty() && page.section("conditions").is_none() && page.youngest.is_none());
        assert!(page.diagnostics.is_empty(), "{:?}", page.diagnostics);
        assert!(pod_containers(&json!({})).rows.is_empty());
        assert!(page.sections.is_empty(), "nothing to show is not shown");
    }

    #[test]
    fn printer_columns_become_fields() {
        let (columns, rows) = testing::rows(
            &["Name", "Desired", "Phase", "Note", "Age", "label:pool", "Empty"],
            &[&["web", "3", "Failed", "<none>", "5m", "a", ""]],
        );
        let query = super::super::related::RelatedQuery::new(
            "self",
            "Rollout",
            TypeRef::new("example.com", "Rollout"),
            super::super::related::QueryScope::Cluster,
        );
        let set = RelatedSet {
            query: &query,
            ty: None,
            state: super::super::related::SetState::Ready,
            columns: &columns,
            rows: rows.iter().collect(),
        };
        let fields = printer_columns(&set);
        let shown: Vec<_> = fields.iter().map(|f| (&*f.label, &f.value)).collect();
        assert_eq!(shown, [("Desired", &Value::text("3")), ("Phase", &Value::badge("Failed", Tone::Bad))]);
    }
}
