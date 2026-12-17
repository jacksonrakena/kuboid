//! Pages for: Deployment, StatefulSet, DaemonSet, ReplicaSet, Job, CronJob.
//!
//! Definitions live in `workloads/*.yaml`, fixtures in `../fixtures/workloads/*.json`.
//!
//! What the definitions leave to the hooks here:
//!
//! * the header badge of each kind (where the rollout or the run stands), which needs
//!   comparisons the format does not have;
//! * the `template` and `containers` slots: one summary of the pod template for all six kinds
//!   ([`pod_template`]);
//! * the "Autoscaled min to max" stat of a workload an autoscaler targets, and the StatefulSet
//!   "Up to date" bar, which counts against the pods above the partition.
//!
//! The Services and autoscalers that target a workload are a `match:` in the definitions.

use std::sync::Arc;

use serde_json::Value as Json;

use crate::format::{cell_text, format_duration, parse_rfc3339};
use crate::model::natural_cmp;
use crate::object::KubeObject;
use crate::pages::registry::Builtin;
use crate::pages::{
    Badge, DataTable, Field, Message, Page, PageContext, Progress, RelatedData, RelatedGroup, Rollup, SectionBody,
    Stat, Tone, TypeRef, Value, builtin, limits,
};
use crate::types::Cell;

pub(super) fn pages() -> Vec<Builtin> {
    vec![
        Builtin::yaml("workloads/deployment.yaml", include_str!("workloads/deployment.yaml")).extend(deployment),
        Builtin::yaml("workloads/statefulset.yaml", include_str!("workloads/statefulset.yaml")).extend(statefulset),
        Builtin::yaml("workloads/daemonset.yaml", include_str!("workloads/daemonset.yaml")).extend(daemonset),
        Builtin::yaml("workloads/replicaset.yaml", include_str!("workloads/replicaset.yaml")).extend(replicaset),
        Builtin::yaml("workloads/job.yaml", include_str!("workloads/job.yaml")).extend(job),
        Builtin::yaml("workloads/cronjob.yaml", include_str!("workloads/cronjob.yaml")).extend(cronjob),
    ]
}

const TEMPLATE: &str = "/spec/template";

// ---------------------------------------------------------------------------------------------
// Reading the object
// ---------------------------------------------------------------------------------------------

fn int(value: &Json, pointer: &str) -> Option<i64> {
    value.pointer(pointer).and_then(Json::as_i64)
}

fn str_at<'a>(value: &'a Json, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Json::as_str).filter(|text| !text.is_empty())
}

fn items<'a>(value: &'a Json, pointer: &str) -> &'a [Json] {
    value.pointer(pointer).and_then(Json::as_array).map_or(&[], Vec::as_slice)
}

/// The condition `ty` when its status is `True`.
fn true_condition<'a>(value: &'a Json, ty: &str) -> Option<&'a Json> {
    items(value, "/status/conditions")
        .iter()
        .find(|c| c.get("type").and_then(Json::as_str) == Some(ty))
        .filter(|c| c.get("status").and_then(Json::as_str) == Some("True"))
}

/// Whether the controller has yet to act on the latest change of the spec.
fn is_stale(value: &Json) -> bool {
    int(value, "/status/observedGeneration").unwrap_or(0) < int(value, "/metadata/generation").unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Deployment
// ---------------------------------------------------------------------------------------------

fn deployment(obj: &KubeObject, related: &RelatedData, cx: &PageContext, page: &mut Page) {
    page.header.badges.insert(0, rollout_badge(obj.value()));
    mark_current_replicaset(related, page);
    pod_template(obj, cx, page, TEMPLATE);
    autoscaled(related, cx, page);
}

/// Where a rollout stands, in the order `kubectl rollout status` decides it.
fn rollout_badge(deployment: &Json) -> Badge {
    let int = |pointer: &str| deployment.pointer(pointer).and_then(Json::as_i64);
    let replicas = int("/spec/replicas").unwrap_or(1);
    let updated = int("/status/updatedReplicas").unwrap_or(0);
    let available = int("/status/availableReplicas").unwrap_or(0);
    let total = int("/status/replicas").unwrap_or(0);
    let stalled = deployment
        .pointer("/status/conditions")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
        .find(|c| c.get("type").and_then(Json::as_str) == Some("Progressing"))
        .filter(|c| c.get("reason").and_then(Json::as_str) == Some("ProgressDeadlineExceeded"));
    if deployment.pointer("/spec/paused").and_then(Json::as_bool) == Some(true) {
        Badge::new("Paused", Tone::Warn).tooltip("The rollout is paused: changes to the template are not rolled out")
    } else if let Some(condition) = stalled {
        let message = condition.get("message").and_then(Json::as_str).unwrap_or("The rollout made no progress in time");
        Badge::new("Stalled", Tone::Bad).tooltip(message)
    } else if replicas == 0 {
        Badge::new("Scaled to zero", Tone::Neutral)
    } else if int("/status/observedGeneration").unwrap_or(0) < int("/metadata/generation").unwrap_or(0) {
        Badge::new("Updating", Tone::Info).tooltip("The controller has not seen the latest change yet")
    } else if updated < replicas {
        Badge::new(format!("Rolling out {updated}/{replicas}"), Tone::Info)
            .tooltip(format!("{updated} of {replicas} replicas run the current template"))
    } else if total > updated {
        Badge::new("Terminating old replicas", Tone::Info)
            .tooltip(format!("{} replicas of an old revision are still shutting down", total - updated))
    } else if available < updated {
        Badge::new(format!("Waiting for {}", updated - available), Tone::Warn)
            .tooltip(format!("{available} of {updated} updated replicas are available"))
    } else {
        Badge::new("Complete", Tone::Good)
    }
}

/// Splits the ReplicaSets into the current revision and the previous ones (newest first).
///
/// The Table rows carry no revision, so "current" is the newest ReplicaSet that is scaled up
/// (the newest of all when none is): right once a rollout has finished and during a normal
/// rollout; during a rollback it names the revision being left until that one reaches zero.
fn mark_current_replicaset(related: &RelatedData, page: &mut Page) {
    let Some(set) = related.get("replicasets") else { return };
    let desired = |row: &crate::types::Row| match set.cell(row, "Desired") {
        Some(Cell::Int(n)) => *n,
        Some(Cell::Text(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    };
    let newest = |rows: &mut dyn Iterator<Item = &&crate::types::Row>| {
        rows.max_by_key(|row| row.created).map(|row| row.uid.clone())
    };
    let Some(current) =
        newest(&mut set.rows.iter().filter(|row| desired(row) > 0)).or_else(|| newest(&mut set.rows.iter()))
    else {
        return;
    };
    let Some(SectionBody::Related(view)) = page.section_mut("replicasets").map(|section| &mut section.body) else {
        return;
    };
    let (mut now, mut before): (Vec<_>, Vec<_>) =
        view.groups.drain(..).flat_map(|group| group.items).partition(|item| item.uid == current);
    before.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.target.name.cmp(&b.target.name)));
    let count = |total: usize| Rollup { total, ..Rollup::default() };
    if let Some(item) = now.first_mut() {
        item.status.tooltip = Some("The ReplicaSet of the current revision".into());
    }
    if !now.is_empty() {
        view.groups.push(RelatedGroup { title: Some("Current revision".into()), rollup: count(now.len()), items: now });
    }
    if !before.is_empty() {
        view.groups.push(RelatedGroup {
            title: Some("Previous revisions".into()),
            rollup: count(before.len()),
            items: before,
        });
    }
}

// ---------------------------------------------------------------------------------------------
// StatefulSet
// ---------------------------------------------------------------------------------------------

fn statefulset(obj: &KubeObject, related: &RelatedData, cx: &PageContext, page: &mut Page) {
    page.header.badges.insert(0, statefulset_badge(obj.value()));
    partition_progress(obj.value(), page);
    pod_template(obj, cx, page, TEMPLATE);
    autoscaled(related, cx, page);
}

/// With `rollingUpdate.partition: N` only the pods at ordinal N and above are meant to run
/// the update revision: the "Up to date" bar counts against those, so a canary that is done
/// reads as done. Once the revisions are the same again every pod is up to date and the bar
/// is against all of them.
fn partition_progress(set: &Json, page: &mut Page) {
    let replicas = int(set, "/spec/replicas").unwrap_or(1);
    let partition = int(set, "/spec/updateStrategy/rollingUpdate/partition").unwrap_or(0).clamp(0, replicas);
    let updating = match (str_at(set, "/status/currentRevision"), str_at(set, "/status/updateRevision")) {
        (Some(current), Some(update)) => current != update,
        _ => true,
    };
    if partition == 0 || !updating || str_at(set, "/spec/updateStrategy/type") == Some("OnDelete") {
        return;
    }
    let Some(SectionBody::Progress(bars)) = page.section_mut("rollout").map(|section| &mut section.body) else {
        return;
    };
    if let Some(at) = bars.iter().position(|bar| &*bar.label == "Up to date") {
        let have = int(set, "/status/updatedReplicas").unwrap_or(0);
        bars[at] = Progress::new(format!("Up to date (ordinals {partition} and above)"), have, replicas - partition);
    }
}

/// Where a StatefulSet stands: scaling first (pods are created in order), then the update,
/// then readiness.
fn statefulset_badge(set: &Json) -> Badge {
    let replicas = int(set, "/spec/replicas").unwrap_or(1);
    let total = int(set, "/status/replicas").unwrap_or(0);
    let updated = int(set, "/status/updatedReplicas").unwrap_or(0);
    let ready = int(set, "/status/readyReplicas").unwrap_or(0);
    let partition = int(set, "/spec/updateStrategy/rollingUpdate/partition").unwrap_or(0).clamp(0, replicas);
    let on_delete = str_at(set, "/spec/updateStrategy/type") == Some("OnDelete");
    let revisions = (str_at(set, "/status/currentRevision"), str_at(set, "/status/updateRevision"));
    let updating = match revisions {
        (Some(current), Some(update)) => current != update,
        _ => updated < replicas - partition,
    };
    if replicas == 0 && total == 0 {
        Badge::new("Scaled to zero", Tone::Neutral)
    } else if is_stale(set) {
        Badge::new("Updating", Tone::Info).tooltip("The controller has not seen the latest change yet")
    } else if total < replicas {
        Badge::new(format!("Scaling up {total}/{replicas}"), Tone::Info)
            .tooltip(format!("{total} of {replicas} pods exist; pods are created in order"))
    } else if total > replicas {
        Badge::new("Scaling down", Tone::Info).tooltip(format!("{} pods are still to be removed", total - replicas))
    } else if updating && on_delete {
        Badge::new("Waiting for pod deletion", Tone::Info).tooltip(format!(
            "{updated} of {replicas} pods run the new revision; with the OnDelete strategy a pod is updated when it is deleted"
        ))
    } else if updating && updated < replicas - partition {
        let want = replicas - partition;
        let badge = Badge::new(format!("Rolling out {updated}/{want}"), Tone::Info);
        match partition {
            0 => badge.tooltip(format!("{updated} of {replicas} pods run the new revision")),
            _ => badge.tooltip(format!(
                "{updated} of {want} pods run the new revision; pods below ordinal {partition} keep the old one (partition)"
            )),
        }
    } else if ready < replicas {
        Badge::new(format!("Waiting for {}", replicas - ready), Tone::Warn)
            .tooltip(format!("{ready} of {replicas} pods are ready"))
    } else if updating && partition > 0 {
        Badge::new(format!("Partitioned at {partition}"), Tone::Info)
            .tooltip(format!("Pods below ordinal {partition} are held on the old revision"))
    } else {
        Badge::new("Complete", Tone::Good)
    }
}

// ---------------------------------------------------------------------------------------------
// DaemonSet
// ---------------------------------------------------------------------------------------------

fn daemonset(obj: &KubeObject, _related: &RelatedData, cx: &PageContext, page: &mut Page) {
    let value = obj.value();
    page.header.badges.insert(0, daemonset_badge(value));
    if let Some(misscheduled) = int(value, "/status/numberMisscheduled").filter(|n| *n > 0) {
        page.push_badge(
            Badge::new(format!("{misscheduled} misscheduled"), Tone::Warn)
                .tooltip("Nodes that run the daemon pod although they should not"),
        );
    }
    pod_template(obj, cx, page, TEMPLATE);
}

fn daemonset_badge(set: &Json) -> Badge {
    let count = |field: &str| int(set, &format!("/status/{field}")).unwrap_or(0);
    let desired = count("desiredNumberScheduled");
    let (current, updated, available) =
        (count("currentNumberScheduled"), count("updatedNumberScheduled"), count("numberAvailable"));
    if set.get("status").is_none_or(|status| status.as_object().is_none_or(|status| status.is_empty())) {
        Badge::new("Pending", Tone::Info).tooltip("The controller has not reported a status yet")
    } else if desired == 0 {
        Badge::new("No nodes", Tone::Neutral)
            .tooltip("No node matches the pod template's node selector and tolerations")
    } else if is_stale(set) {
        Badge::new("Updating", Tone::Info).tooltip("The controller has not seen the latest change yet")
    } else if current < desired {
        Badge::new(format!("Scheduling {current}/{desired}"), Tone::Info)
            .tooltip(format!("{current} of {desired} nodes run the daemon pod"))
    } else if updated < desired && str_at(set, "/spec/updateStrategy/type") == Some("OnDelete") {
        Badge::new("Waiting for pod deletion", Tone::Info).tooltip(format!(
            "{updated} of {desired} pods run the current template; with the OnDelete strategy a pod is updated when it is deleted"
        ))
    } else if updated < desired {
        Badge::new(format!("Rolling out {updated}/{desired}"), Tone::Info)
            .tooltip(format!("{updated} of {desired} pods run the current template"))
    } else if available < desired {
        Badge::new(format!("Waiting for {}", desired - available), Tone::Warn)
            .tooltip(format!("{available} of {desired} pods are available"))
    } else {
        Badge::new("Complete", Tone::Good)
    }
}

// ---------------------------------------------------------------------------------------------
// ReplicaSet
// ---------------------------------------------------------------------------------------------

fn replicaset(obj: &KubeObject, _related: &RelatedData, cx: &PageContext, page: &mut Page) {
    page.header.badges.insert(0, replicaset_badge(obj.value()));
    pod_template(obj, cx, page, TEMPLATE);
}

fn replicaset_badge(set: &Json) -> Badge {
    let replicas = int(set, "/spec/replicas").unwrap_or(1);
    let total = int(set, "/status/replicas").unwrap_or(0);
    let available = int(set, "/status/availableReplicas").unwrap_or(0);
    if let Some(failure) = true_condition(set, "ReplicaFailure") {
        let message = str_at(failure, "/message").unwrap_or("Pods could not be created or deleted");
        Badge::new("Failing", Tone::Bad).tooltip(message)
    } else if replicas == 0 && total == 0 {
        Badge::new("Scaled to zero", Tone::Neutral).tooltip("Kept as a previous revision; it runs no pods")
    } else if total < replicas {
        Badge::new(format!("Scaling up {total}/{replicas}"), Tone::Info)
    } else if total > replicas {
        Badge::new("Scaling down", Tone::Info).tooltip(format!("{} pods are still to be removed", total - replicas))
    } else if available < replicas {
        Badge::new(format!("Waiting for {}", replicas - available), Tone::Warn)
            .tooltip(format!("{available} of {replicas} pods are available"))
    } else {
        Badge::new("Ready", Tone::Good)
    }
}

// ---------------------------------------------------------------------------------------------
// Job
// ---------------------------------------------------------------------------------------------

fn job(obj: &KubeObject, _related: &RelatedData, cx: &PageContext, page: &mut Page) {
    let value = obj.value();
    page.header.badges.insert(0, job_badge(value));
    if let Some(failed) = true_condition(value, "Failed") {
        let reason = str_at(failed, "/reason").unwrap_or("no reason given");
        page.fill_slot(
            "problem",
            SectionBody::Message(Message {
                tone: Tone::Bad,
                title: format!("The job failed: {reason}").into(),
                detail: str_at(failed, "/message").map(Arc::from),
            }),
        );
    }
    // How long a finished job took. A running one shows when it started instead (definition).
    let time = |pointer: &str| str_at(value, pointer).and_then(parse_rfc3339);
    if let (Some(start), Some(end)) = (time("/status/startTime"), time("/status/completionTime"))
        && end >= start
    {
        page.header.stats.push(Stat {
            label: "Duration".into(),
            value: format_duration(end - start).as_str().into(),
            tone: Tone::Neutral,
            section: None,
            link: None,
        });
    }
    pod_template(obj, cx, page, TEMPLATE);
}

fn job_badge(job: &Json) -> Badge {
    let active = int(job, "/status/active").unwrap_or(0);
    if let Some(failed) = true_condition(job, "Failed") {
        let reason = str_at(failed, "/reason").unwrap_or("The job failed");
        Badge::new("Failed", Tone::Bad).tooltip(str_at(failed, "/message").unwrap_or(reason))
    } else if true_condition(job, "Complete").is_some() {
        Badge::new("Complete", Tone::Good)
    } else if job.pointer("/spec/suspend").and_then(Json::as_bool) == Some(true)
        || true_condition(job, "Suspended").is_some()
    {
        Badge::new("Suspended", Tone::Warn).tooltip("The job is suspended: it creates no pods until it is resumed")
    } else if let Some(failing) = true_condition(job, "FailureTarget") {
        Badge::new("Failing", Tone::Bad).tooltip(str_at(failing, "/message").unwrap_or("The job is about to fail"))
    } else if active > 0 {
        let failed = int(job, "/status/failed").unwrap_or(0);
        let badge = Badge::new("Running", Tone::Info);
        match failed {
            0 => badge.tooltip(format!("{active} active pods")),
            _ => badge.tooltip(format!("{active} active pods; {failed} pods failed so far")),
        }
    } else if str_at(job, "/status/startTime").is_none() {
        Badge::new("Not started", Tone::Warn).tooltip("The job controller has not started the job yet")
    } else {
        Badge::new("Pending", Tone::Warn).tooltip("The job has started but has no active pod")
    }
}

// ---------------------------------------------------------------------------------------------
// CronJob
// ---------------------------------------------------------------------------------------------

const JOB_TEMPLATE: &str = "/spec/jobTemplate/spec/template";

fn cronjob(obj: &KubeObject, related: &RelatedData, cx: &PageContext, page: &mut Page) {
    page.header.badges.insert(0, cronjob_badge(obj.value()));
    last_job(related, page);
    pod_template(obj, cx, page, JOB_TEMPLATE);
}

fn cronjob_badge(cron: &Json) -> Badge {
    let running = items(cron, "/status/active").len();
    if cron.pointer("/spec/suspend").and_then(Json::as_bool) == Some(true) {
        Badge::new("Suspended", Tone::Warn).tooltip("No new jobs are started while the cron job is suspended")
    } else if running > 0 {
        Badge::new("Running", Tone::Info).tooltip(match running {
            1 => "1 job is running".to_owned(),
            n => format!("{n} jobs are running"),
        })
    } else if str_at(cron, "/status/lastScheduleTime").is_none() {
        Badge::new("Never run", Tone::Neutral).tooltip("No job has been scheduled yet")
    } else {
        Badge::new("Scheduled", Tone::Good).tooltip("Waiting for the next scheduled run")
    }
}

/// The outcome of the newest Job goes to the header (the list is newest first: `sort:` in
/// the definition).
fn last_job(related: &RelatedData, page: &mut Page) {
    let Some(set) = related.get("jobs").filter(|set| set.is_ready()) else { return };
    let newest = set.rows.iter().max_by(|a, b| a.created.cmp(&b.created).then_with(|| natural_cmp(&a.name, &b.name)));
    let Some(health) = newest.map(|row| set.health(row)).filter(|health| !health.text.is_empty()) else { return };
    page.header.stats.push(Stat {
        label: "Last job".into(),
        value: health.text,
        tone: health.tone,
        section: page.section("jobs").map(|section| section.id.clone()),
        link: None,
    });
}

// ---------------------------------------------------------------------------------------------
// Pod template
// ---------------------------------------------------------------------------------------------

/// Fills the `template` and `containers` slots from the pod template at `pointer`: what the
/// pods will be (service account, scheduling, the config they mount) and one row per
/// container. Everything a template names is a link; nothing is looked up.
fn pod_template(obj: &KubeObject, cx: &PageContext, page: &mut Page, pointer: &str) {
    let Some(template) = obj.value().pointer(pointer) else { return };
    let fields = template_fields(template, obj.namespace(), cx);
    if !fields.is_empty() {
        page.fill_slot("template", SectionBody::Fields(fields));
    }
    let containers = template_containers(template);
    if !containers.rows.is_empty() {
        page.fill_slot("containers", SectionBody::Table(containers));
    }
}

/// A list value capped at `MAX_LIST_ITEMS` (with a "+n" item), or `Missing` when empty.
fn capped(mut values: Vec<Value>) -> Value {
    let extra = values.len().saturating_sub(limits::MAX_LIST_ITEMS);
    values.truncate(limits::MAX_LIST_ITEMS);
    if extra > 0 {
        values.push(Value::text(format!("+{extra}")));
    }
    if values.is_empty() { Value::Missing } else { Value::List(values) }
}

/// Names the template refers to, in first-seen order without repeats.
#[derive(Default)]
struct Names<'a>(Vec<&'a str>);

impl<'a> Names<'a> {
    fn add(&mut self, name: Option<&'a str>) {
        if let Some(name) = name.filter(|name| !name.is_empty() && !self.0.contains(name)) {
            self.0.push(name);
        }
    }

    fn links(&self, kind: &str, namespace: Option<&str>, cx: &PageContext) -> Value {
        let target = TypeRef::new("", kind);
        capped(self.0.iter().map(|name| Value::Link(builtin::link_to(cx.types, &target, namespace, name))).collect())
    }
}

fn template_fields(template: &Json, namespace: Option<&str>, cx: &PageContext) -> Vec<Field> {
    let mut fields = Vec::new();
    let mut push = |label: &str, value: Value| {
        if value != Value::Missing {
            fields.push(Field::new(label, value));
        }
    };
    let pairs = |pointer: &str| match template.pointer(pointer).and_then(Json::as_object) {
        Some(map) if !map.is_empty() => Value::Pairs(
            map.iter().map(|(k, v)| (Arc::from(k.as_str()), Arc::from(v.as_str().unwrap_or_default()))).collect(),
        ),
        _ => Value::Missing,
    };
    let account = str_at(template, "/spec/serviceAccountName").or_else(|| str_at(template, "/spec/serviceAccount"));
    push(
        "Service account",
        account.map_or(Value::Missing, |name| {
            Value::Link(builtin::link_to(cx.types, &TypeRef::new("", "ServiceAccount"), namespace, name))
        }),
    );
    push("Pod labels", pairs("/metadata/labels"));
    push("Node selector", pairs("/spec/nodeSelector"));
    push("Priority class", Value::optional(str_at(template, "/spec/priorityClassName")));
    // `Always` is the only policy of everything but Jobs: say it only when it says something.
    push(
        "Restart policy",
        Value::optional(str_at(template, "/spec/restartPolicy").filter(|policy| *policy != "Always")),
    );
    push(
        "Termination grace",
        int(template, "/spec/terminationGracePeriodSeconds")
            .map_or(Value::Missing, |secs| Value::text(format_duration(secs).as_str())),
    );
    if template.pointer("/spec/hostNetwork").and_then(Json::as_bool) == Some(true) {
        push("Host network", Value::badge("Yes", Tone::Warn));
    }
    let scheduling: Vec<Value> = [
        ("/spec/affinity/nodeAffinity", "Node affinity"),
        ("/spec/affinity/podAffinity", "Pod affinity"),
        ("/spec/affinity/podAntiAffinity", "Pod anti-affinity"),
        ("/spec/topologySpreadConstraints", "Topology spread"),
    ]
    .iter()
    .filter(|(pointer, _)| template.pointer(pointer).is_some_and(crate::pages::path::truthy))
    .map(|(_, label)| Value::text(*label))
    .collect();
    push("Scheduling rules", capped(scheduling));
    push("Tolerations", capped(items(template, "/spec/tolerations").iter().map(toleration).collect()));

    // What the pods read: mounted volumes and the environment of every container.
    let (mut configs, mut secrets, mut claims) = (Names::default(), Names::default(), Names::default());
    let mut other_volumes = Vec::new();
    for volume in items(template, "/spec/volumes") {
        let name = str_at(volume, "/name").unwrap_or("?");
        let before = (configs.0.len(), secrets.0.len(), claims.0.len());
        configs.add(str_at(volume, "/configMap/name"));
        secrets.add(str_at(volume, "/secret/secretName"));
        claims.add(str_at(volume, "/persistentVolumeClaim/claimName"));
        for source in items(volume, "/projected/sources") {
            configs.add(str_at(source, "/configMap/name"));
            secrets.add(str_at(source, "/secret/name"));
        }
        let source = volume.as_object().and_then(|map| map.keys().find(|key| *key != "name"));
        let referenced = volume.get("configMap").is_some()
            || volume.get("secret").is_some()
            || volume.get("persistentVolumeClaim").is_some()
            || before != (configs.0.len(), secrets.0.len(), claims.0.len());
        if let (Some(source), false) = (source, referenced) {
            other_volumes.push(Value::text(format!("{name} ({source})")));
        }
    }
    for pointer in ["/spec/initContainers", "/spec/containers"] {
        for container in items(template, pointer) {
            for from in items(container, "/envFrom") {
                configs.add(str_at(from, "/configMapRef/name"));
                secrets.add(str_at(from, "/secretRef/name"));
            }
            for env in items(container, "/env") {
                configs.add(str_at(env, "/valueFrom/configMapKeyRef/name"));
                secrets.add(str_at(env, "/valueFrom/secretKeyRef/name"));
            }
        }
    }
    for pull in items(template, "/spec/imagePullSecrets") {
        secrets.add(str_at(pull, "/name"));
    }
    push("Config maps", configs.links("ConfigMap", namespace, cx));
    push("Secrets", secrets.links("Secret", namespace, cx));
    push("Volume claims", claims.links("PersistentVolumeClaim", namespace, cx));
    push("Other volumes", capped(other_volumes));
    fields
}

/// `key=value:Effect`, `key:Effect` (Exists) or `all taints` for the tolerate-everything form.
fn toleration(toleration: &Json) -> Value {
    let key = str_at(toleration, "/key");
    let mut text = match (key, str_at(toleration, "/value")) {
        (None, _) => "all taints".to_owned(),
        (Some(key), Some(value)) => format!("{key}={value}"),
        (Some(key), None) => key.to_owned(),
    };
    if let Some(effect) = str_at(toleration, "/effect") {
        text.push(':');
        text.push_str(effect);
    }
    Value::text(text)
}

/// One row per container of the template, init containers first.
///
/// Columns: Name, Image, Ports, CPU and Memory as `request / limit`, Probes.
fn template_containers(template: &Json) -> DataTable {
    let mut rows = Vec::new();
    for (init, pointer) in [(true, "/spec/initContainers"), (false, "/spec/containers")] {
        for container in items(template, pointer) {
            let name = Value::mono(str_at(container, "/name").unwrap_or("?"));
            // An init container that restarts runs beside the others for the pod's whole life.
            let role = match (init, str_at(container, "/restartPolicy")) {
                (true, Some("Always")) => Some("sidecar"),
                (true, _) => Some("init"),
                (false, _) => None,
            };
            let ports: Vec<Value> = items(container, "/ports")
                .iter()
                .filter_map(|port| {
                    let number = int(port, "/containerPort")?;
                    Some(Value::text(match str_at(port, "/protocol") {
                        None | Some("TCP") => number.to_string(),
                        Some(protocol) => format!("{number}/{protocol}"),
                    }))
                })
                .collect();
            let resource = |name: &str| {
                let amount = |kind: &str| {
                    container.pointer(&format!("/resources/{kind}/{name}")).map(crate::pages::template::print)
                };
                match (amount("requests"), amount("limits")) {
                    (None, None) => Value::Missing,
                    (request, limit) => Value::text(format!(
                        "{} / {}",
                        request.as_deref().unwrap_or("-"),
                        limit.as_deref().unwrap_or("-")
                    )),
                }
            };
            let probes: Vec<Value> =
                [("livenessProbe", "liveness"), ("readinessProbe", "readiness"), ("startupProbe", "startup")]
                    .iter()
                    .filter(|(key, _)| container.get(key).is_some_and(Json::is_object))
                    .map(|(_, label)| Value::text(*label))
                    .collect();
            rows.push(vec![
                match role {
                    Some(role) => Value::List(vec![name, Value::badge(role, Tone::Neutral)]),
                    None => name,
                },
                str_at(container, "/image").map_or(Value::Missing, Value::mono),
                capped(ports),
                resource("cpu"),
                resource("memory"),
                capped(probes),
            ]);
        }
    }
    DataTable::sized(
        &["Name", "Image", "Ports", "CPU request / limit", "Memory request / limit", "Probes"],
        Some(1),
        rows,
        "No containers",
    )
}

// ---------------------------------------------------------------------------------------------
// Autoscaling
// ---------------------------------------------------------------------------------------------

/// Puts the range of the autoscaler that targets the workload in the header. `related` holds
/// only the autoscalers the definition's `match:` kept.
fn autoscaled(related: &RelatedData, cx: &PageContext, page: &mut Page) {
    let Some(set) = related.get("autoscalers").filter(|set| set.is_ready()) else { return };
    let Some(row) = set.rows.first() else { return };
    let cell = |header: &str| set.cell(row, header).map(|cell| cell_text(cell, cx.now).trim().to_owned());
    if let (Some(min), Some(max)) = (cell("MinPods"), cell("MaxPods")) {
        page.header.stats.push(Stat {
            label: "Autoscaled".into(),
            value: format!("{min} to {max}").into(),
            tone: Tone::Neutral,
            section: page.section("autoscalers").map(|section| section.id.clone()),
            link: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use super::*;
    use crate::pages::SetState;
    use crate::pages::testing::Case;
    use crate::types::{Scope, TableQuery};

    const POD_HEADERS: &[&str] = &["Name", "Ready", "Status", "Restarts", "Node"];
    const RS_HEADERS: &[&str] = &["Name", "Desired", "Current", "Ready"];

    fn fixture(name: &str) -> Json {
        let text = match name {
            "rolling" => include_str!("../fixtures/workloads/deployment-rolling.json"),
            "complete" => include_str!("../fixtures/workloads/deployment-complete.json"),
            "statefulset" => include_str!("../fixtures/workloads/statefulset.json"),
            "daemonset" => include_str!("../fixtures/workloads/daemonset.json"),
            "replicaset" => include_str!("../fixtures/workloads/replicaset.json"),
            "job-complete" => include_str!("../fixtures/workloads/job-complete.json"),
            "job-failed" => include_str!("../fixtures/workloads/job-failed.json"),
            "cronjob" => include_str!("../fixtures/workloads/cronjob.json"),
            other => panic!("no fixture {other}"),
        };
        serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    #[test]
    fn a_deployment_mid_rollout() {
        let case = Case::of(fixture("rolling"))
            .rows(
                "replicasets",
                RS_HEADERS,
                &[&["api-5d9c7b", "2", "2", "1"], &["api-7f6b4d", "2", "2", "2"], &["api-66f9aa", "0", "0", "0"]],
            )
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["api-5d9c7b-x1", "1/1", "Running", "0", "node-a"],
                    &["api-5d9c7b-x2", "0/1", "ContainerCreating", "0", "node-b"],
                    &["api-7f6b4d-y1", "1/1", "Running", "0", "node-a"],
                    &["api-7f6b4d-y2", "1/1", "Running", "2", "node-c"],
                ],
            );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(dump.starts_with("source: builtin:workloads/deployment.yaml\nbadges: [Rolling out 2/3 info]\nstats: Pods 3/4 ready (warn) -> pods\n"), "{dump}");
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(
            ids,
            ["metadata", "rollout", "spec", "template", "containers", "replicasets", "metrics", "pods", "conditions"]
        );
        assert_eq!(
            case.section("rollout"),
            "== rollout: Rollout (progress)\n  Ready 3/3 good\n  Up to date 2/3 warn\n  Available 3/3 good\n"
        );
        assert_eq!(
            case.section("spec"),
            "== spec: Spec (fields)\n  Strategy: RollingUpdate\n  Max surge: 25%\n  Max unavailable: 25%\n  Revision: 7\n  Paused: [No neutral]\n  Selector: app.kubernetes.io/name=api\n"
        );
        assert_eq!(
            case.section("template"),
            "== template: Pod template (fields)\n  Service account: ->api\n  Pod labels: app.kubernetes.io/name=api\n"
        );
        assert_eq!(
            case.section("containers"),
            "== containers: Containers (table)\n  | Name | Image* | Ports | CPU request / limit | Memory request / limit | Probes |\n  | `api` | `registry.example.com/api:2.4.1` | 8080, 9090 | 250m / - | 256Mi / 512Mi | - |\n  | `envoy` | `envoyproxy/envoy:v1.31` | - | - | - | - |\n"
        );
        // Rows are created an hour ago in the helper, so the scaled-up ones tie: the first wins.
        let replicasets = case.section("replicasets");
        assert!(replicasets.starts_with("== replicasets: ReplicaSets (related) [2/3 ready warn]\n"), "{replicasets}");
        assert!(replicasets.contains("  -- Current revision 1\n"), "{replicasets}");
        assert!(replicasets.contains("  -- Previous revisions 2\n"), "{replicasets}");
        let pods = case.section("pods");
        assert!(pods.starts_with("== pods: Pods (related) [3/4 ready warn]\n  (ready) 3/4 ready warn\n  [ContainerCreating warn] api-5d9c7b-x2  0/1 | ContainerCreating | 0 | node-b\n"), "{pods}");
        assert!(pods.ends_with("  open: Pods of deployment/api\n"), "{pods}");
    }

    #[test]
    fn the_queries_of_a_deployment() {
        let case = Case::of(fixture("complete"));
        let ids: Vec<String> = case.queries().iter().map(|q| q.id.to_string()).collect();
        assert_eq!(ids, ["replicasets", "pods", "services", "autoscalers"], "a Deployment has no owner");
        let types = crate::pages::testing::types();
        let watches = |id: &str| {
            let query = case.query(id);
            query.watches(crate::pages::resolve_type(&types, &query.target).expect("served"))
        };
        let ns = Scope::Namespace("team-search".into());
        let selector = Some("app.kubernetes.io/name=api".to_owned());
        assert_eq!(
            watches("replicasets"),
            [(
                ns.clone(),
                TableQuery { label_selector: selector.clone(), owner_column: true, ..TableQuery::default() }
            )]
        );
        assert_eq!(watches("pods"), [(ns, TableQuery { label_selector: selector, ..TableQuery::default() })]);
        assert_eq!(case.query("pods").want, Some(3));
        // Services and autoscalers name no workload: one plain list of the namespace each,
        // narrowed by the hook. Neither rolls up into the header.
        assert_eq!(watches("services"), [(Scope::Namespace("team-search".into()), TableQuery::default())]);
        assert_eq!(watches("autoscalers"), [(Scope::Namespace("team-search".into()), TableQuery::default())]);
        assert!(!case.query("services").header && !case.query("autoscalers").header);
    }

    #[test]
    fn a_complete_deployment() {
        let case = Case::of(fixture("complete"))
            .rows("replicasets", RS_HEADERS, &[&["api-7f6b4d", "3", "3", "3"], &["api-66f9aa", "0", "0", "0"]])
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["api-7f6b4d-y1", "1/1", "Running", "0", "node-a"],
                    &["api-7f6b4d-y2", "1/1", "Running", "0", "node-b"],
                    &["api-7f6b4d-y3", "1/1", "Running", "0", "node-c"],
                ],
            );
        let dump = case.dump();
        assert!(dump.contains("badges: [Complete good]\nstats: Pods 3/3 ready (good) -> pods\n"), "{dump}");
        assert_eq!(
            case.section("replicasets"),
            "== replicasets: ReplicaSets (related) [2/2 ready good]\n  (ready) 2/2 ready good\n  -- Current revision 1\n  [3/3 good] api-7f6b4d  3 | 3 | 3\n  -- Previous revisions 1\n  [0/0 neutral] api-66f9aa  0 | 0 | 0\n  open: ReplicaSets of deployment/api\n"
        );
        assert_eq!(
            case.section("rollout"),
            "== rollout: Rollout (progress)\n  Ready 3/3 good\n  Up to date 3/3 good\n  Available 3/3 good\n"
        );
    }

    #[test]
    fn rollout_badges() {
        let badge = |patch: Json| {
            let mut deployment = fixture("complete");
            merge(&mut deployment, &patch);
            let badge = rollout_badge(&deployment);
            (badge.text.to_string(), badge.tone)
        };
        assert_eq!(badge(json!({})), ("Complete".into(), Tone::Good));
        assert_eq!(
            badge(json!({"spec": {"paused": true}, "status": {"updatedReplicas": 1}})),
            ("Paused".into(), Tone::Warn)
        );
        let stalled = json!({"status": {"updatedReplicas": 1, "conditions": [
            {"type": "Progressing", "status": "False", "reason": "ProgressDeadlineExceeded", "message": "timed out"}]}});
        assert_eq!(badge(stalled), ("Stalled".into(), Tone::Bad));
        assert_eq!(badge(json!({"spec": {"replicas": 0}})), ("Scaled to zero".into(), Tone::Neutral));
        assert_eq!(badge(json!({"metadata": {"generation": 9}})), ("Updating".into(), Tone::Info));
        assert_eq!(badge(json!({"status": {"updatedReplicas": 1}})), ("Rolling out 1/3".into(), Tone::Info));
        assert_eq!(badge(json!({"status": {"replicas": 4}})), ("Terminating old replicas".into(), Tone::Info));
        assert_eq!(badge(json!({"status": {"availableReplicas": 1}})), ("Waiting for 2".into(), Tone::Warn));
        // A paused deployment says so in the Spec section too.
        let mut paused = fixture("complete");
        merge(&mut paused, &json!({"spec": {"paused": true}}));
        let case = Case::of(paused);
        assert!(case.dump().contains("badges: [Paused warn]\n"));
        assert!(case.section("spec").contains("  Paused: [Yes warn]\n"), "{}", case.section("spec"));
        // No status at all (just created): nothing is up to date yet.
        let fresh = json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "new", "namespace": "x"}, "spec": {"replicas": 2}});
        assert_eq!(rollout_badge(&fresh).text.as_ref(), "Rolling out 0/2");
    }

    fn merge(into: &mut Json, patch: &Json) {
        match (into, patch) {
            (Json::Object(into), Json::Object(patch)) => {
                for (key, value) in patch {
                    merge(into.entry(key.clone()).or_insert(Json::Null), value);
                }
            }
            (into, patch) => *into = patch.clone(),
        }
    }

    const SERVICE_HEADERS: &[&str] = &["Name", "Type", "Cluster-IP", "Port(s)", "Selector+"];
    const HPA_HEADERS: &[&str] = &["Name", "Reference", "Targets", "MinPods", "MaxPods", "Replicas"];
    const PVC_HEADERS: &[&str] = &["Name", "Status", "Capacity", "StorageClass"];
    const JOB_HEADERS: &[&str] = &["Name", "Status", "Completions", "Duration"];

    fn patched(name: &str, patch: Json) -> Json {
        let mut value = fixture(name);
        merge(&mut value, &patch);
        value
    }

    /// An object with nothing but a name: what the API server returns right after `create`
    /// through a client that sets nothing.
    fn bare(api_version: &str, kind: &str) -> Json {
        json!({"apiVersion": api_version, "kind": kind, "metadata": {"name": "bare", "namespace": "team-search"}})
    }

    fn badges(case: &Case) -> String {
        let dump = case.dump();
        dump.lines().nth(1).unwrap_or_default().to_owned()
    }

    fn section_ids(case: &Case) -> Vec<String> {
        case.page().sections.iter().map(|section| section.id.to_string()).collect()
    }

    #[test]
    fn services_and_autoscalers_that_target_a_deployment() {
        let services: &[&[&str]] = &[
            &["api", "ClusterIP", "172.20.0.10", "80/TCP", "app.kubernetes.io/name=api"],
            &["api-canary", "ClusterIP", "172.20.0.11", "80/TCP", "app.kubernetes.io/name=api,track=canary"],
            &["web", "LoadBalancer", "172.20.0.12", "443/TCP", "app.kubernetes.io/name=web"],
            &["external", "ExternalName", "", "", "<none>"],
        ];
        let autoscalers: &[&[&str]] = &[
            &["api", "Deployment/api", "cpu: 41%/70%", "3", "12", "3"],
            &["api-set", "StatefulSet/api", "cpu: 10%/70%", "1", "2", "1"],
            &["web", "Deployment/web", "cpu: 80%/70%", "2", "8", "8"],
        ];
        let case = Case::of(fixture("complete")).rows("services", SERVICE_HEADERS, services).rows(
            "autoscalers",
            HPA_HEADERS,
            autoscalers,
        );
        assert!(case.page().diagnostics.is_empty());
        assert!(
            case.dump().contains(
                "badges: [Complete good]\nstats: Pods 0/3 ready (warn) -> pods · Autoscaled 3 to 12 (neutral) -> autoscalers\n"
            ),
            "{}",
            case.dump()
        );
        // Only the Service whose whole selector is in the pod template; no "open table" link,
        // which would show the namespace.
        assert_eq!(
            case.section("services"),
            "== services: Services (related) [1 neutral]\n  (ready) 1 neutral\n  [ neutral] api  ClusterIP | 172.20.0.10 | 80/TCP\n"
        );
        assert_eq!(
            case.section("autoscalers"),
            "== autoscalers: Autoscalers (related) [1 neutral]\n  (ready) 1 neutral\n  [ neutral] api  cpu: 41%/70% | 3 | 12 | 3\n"
        );

        // Nothing targets it, the lists have not answered, or the cluster serves no
        // autoscalers: no section. A refused list says so.
        let none = Case::of(fixture("complete")).rows("services", SERVICE_HEADERS, &services[2..]);
        assert_eq!((none.section("services"), none.section("autoscalers")), (String::new(), String::new()));
        let loading = Case::of(fixture("complete")).loading();
        assert_eq!((loading.section("services"), loading.section("autoscalers")), (String::new(), String::new()));
        let types = crate::pages::testing::types().into_iter().filter(|ty| &*ty.kind != "HorizontalPodAutoscaler");
        let unserved = Case::with_types(fixture("complete"), types.collect());
        assert_eq!(unserved.section("autoscalers"), "");
        assert!(unserved.page().diagnostics.is_empty());
        let refused =
            Case::of(fixture("complete")).state("services", SetState::Forbidden("services is forbidden".into()));
        assert!(refused.section("services").contains("(forbidden: services is forbidden)"), "{}", refused.dump());
    }

    #[test]
    fn a_healthy_statefulset() {
        let case = Case::of(fixture("statefulset"))
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["kafka-0", "2/2", "Running", "0", "node-a"],
                    &["kafka-1", "2/2", "Running", "1", "node-b"],
                    &["kafka-2", "2/2", "Running", "0", "node-c"],
                ],
            )
            .rows(
                "pvcs",
                PVC_HEADERS,
                &[
                    &["data-kafka-0", "Bound", "500Gi", "gp3"],
                    &["data-kafka-1", "Bound", "500Gi", "gp3"],
                    &["data-kafka-2", "Bound", "500Gi", "gp3"],
                ],
            )
            .rows(
                "services",
                SERVICE_HEADERS,
                &[
                    &["kafka-headless", "ClusterIP", "None", "9092/TCP", "app.kubernetes.io/name=kafka"],
                    &["api", "ClusterIP", "172.20.0.10", "80/TCP", "app.kubernetes.io/name=api"],
                ],
            );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:workloads/statefulset.yaml\nbadges: [Complete good]\nstats: Pods 3/3 ready (good) -> pods · Volume claims 3/3 ready (good) -> pvcs\n"),
            "{dump}"
        );
        assert_eq!(
            section_ids(&case),
            [
                "metadata",
                "rollout",
                "spec",
                "template",
                "containers",
                "volume-claim-templates",
                "metrics",
                "pods",
                "pvcs",
                "services"
            ]
        );
        assert_eq!(
            case.section("spec"),
            "== spec: Spec (fields)\n  Governing service: ->kafka-headless\n  Pod management: OrderedReady\n  Update strategy: RollingUpdate\n  Current revision: `kafka-6c9f7d5b8`\n  Update revision: `kafka-6c9f7d5b8`\n  Claims when deleted: Retain\n  Claims when scaled down: Retain\n  Revision history limit: 10\n  Selector: app.kubernetes.io/name=kafka\n"
        );
        // Everything the template names is a link: env sources, mounted volumes (also inside
        // a projected volume) and pull secrets, each once.
        assert_eq!(
            case.section("template"),
            "== template: Pod template (fields)\n  Service account: ->kafka\n  Pod labels: app.kubernetes.io/name=kafka, tier=data\n  Node selector: node.kubernetes.io/pool=storage\n  Priority class: data-critical\n  Termination grace: 2m\n  Scheduling rules: Pod anti-affinity, Topology spread\n  Tolerations: dedicated=storage:NoSchedule, node.kubernetes.io/not-ready:NoExecute\n  Config maps: ->kafka-config, ->kube-root-ca.crt, ->kafka-env\n  Secrets: ->kafka-tls, ->kafka-credentials, ->registry-credentials\n  Volume claims: ->kafka-shared\n  Other volumes: tmp (emptyDir)\n"
        );
        assert_eq!(
            case.section("containers"),
            "== containers: Containers (table)\n  | Name | Image* | Ports | CPU request / limit | Memory request / limit | Probes |\n  | `fix-permissions`, [init neutral] | `busybox:1.36` | - | - | - | - |\n  | `log-shipper`, [sidecar neutral] | `fluent/fluent-bit:3.1` | - | 50m / - | 64Mi / - | - |\n  | `kafka` | `registry.example.com/kafka:3.7.0` | 9092, 9404, 7946/UDP | 2 / - | 8Gi / 8Gi | liveness, readiness, startup |\n"
        );
        assert_eq!(
            case.section("volume-claim-templates"),
            "== volume-claim-templates: Volume claim templates (table)\n  | Name | Size | Storage class | Access modes |\n  | `data` | 500Gi | ->gp3 | ReadWriteOnce |\n"
        );
        assert!(case.section("pvcs").starts_with("== pvcs: Volume claims (related) [3/3 ready good]\n"));
        assert!(case.section("services").contains("] kafka-headless  ClusterIP | None | 9092/TCP\n"));
        assert!(!case.section("services").contains("api"));

        // Pods by the selector and owned by the StatefulSet; claims by the selector alone.
        let types = crate::pages::testing::types();
        let watches = |id: &str| {
            let query = case.query(id);
            query.watches(crate::pages::resolve_type(&types, &query.target).expect("served"))
        };
        let ns = Scope::Namespace("team-search".into());
        let selector = Some("app.kubernetes.io/name=kafka".to_owned());
        assert_eq!(
            watches("pods"),
            [(
                ns.clone(),
                TableQuery { label_selector: selector.clone(), owner_column: true, ..TableQuery::default() }
            )]
        );
        assert_eq!(watches("pvcs"), [(ns, TableQuery { label_selector: selector, ..TableQuery::default() })]);
    }

    #[test]
    fn a_degraded_statefulset() {
        // Mid-update with a crash-looping pod and a claim that is not bound.
        let value = patched(
            "statefulset",
            json!({"status": {"readyReplicas": 2, "availableReplicas": 2, "updatedReplicas": 1, "updateRevision": "kafka-7d4b9c6f5"}}),
        );
        let case = Case::of(value)
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["kafka-0", "2/2", "Running", "0", "node-a"],
                    &["kafka-1", "2/2", "Running", "0", "node-b"],
                    &["kafka-2", "1/2", "CrashLoopBackOff", "14", "node-c"],
                ],
            )
            .rows(
                "pvcs",
                PVC_HEADERS,
                &[&["data-kafka-0", "Bound", "500Gi", "gp3"], &["data-kafka-3", "Pending", "", "gp3"]],
            );
        let dump = case.dump();
        assert!(
            dump.contains("badges: [Rolling out 1/3 info]\nstats: Pods 2/3 ready (bad) -> pods · Volume claims 1/2 ready (warn) -> pvcs\n"),
            "{dump}"
        );
        assert_eq!(
            case.section("rollout"),
            "== rollout: Rollout (progress)\n  Ready 2/3 warn\n  Up to date 1/3 warn\n  Available 2/3 warn\n"
        );
        assert!(
            case.section("spec")
                .contains("  Current revision: `kafka-6c9f7d5b8`\n  Update revision: `kafka-7d4b9c6f5`\n")
        );
        let pods = case.section("pods");
        assert!(
            pods.starts_with("== pods: Pods (related) [2/3 ready bad]\n  (ready) 2/3 ready bad\n  [CrashLoopBackOff bad] kafka-2  1/2 | CrashLoopBackOff | 14 | node-c\n"),
            "{pods}"
        );
        assert!(
            case.section("pvcs").contains("  [Pending warn] data-kafka-3  Pending |  | gp3\n"),
            "{}",
            case.section("pvcs")
        );
    }

    #[test]
    fn a_partition_counts_the_update_against_the_pods_above_it() {
        // Five pods, the lowest three held back: two updated pods is the finished state of the
        // canary, and the bar says so instead of "2/5" for ever.
        let canary = |updated: i64| {
            patched(
                "statefulset",
                json!({"spec": {"replicas": 5, "updateStrategy": {"rollingUpdate": {"partition": 3}}},
                       "status": {"replicas": 5, "readyReplicas": 5, "availableReplicas": 5,
                                  "updatedReplicas": updated, "updateRevision": "kafka-new"}}),
            )
        };
        let done = Case::of(canary(2));
        assert!(done.dump().contains("badges: [Partitioned at 3 info]"), "{}", done.dump());
        assert_eq!(
            done.section("rollout"),
            "== rollout: Rollout (progress)\n  Ready 5/5 good\n  Up to date (ordinals 3 and above) 2/2 good\n  Available 5/5 good\n"
        );
        let under_way = Case::of(canary(1));
        assert!(under_way.section("rollout").contains("  Up to date (ordinals 3 and above) 1/2 warn\n"));
        // Once the revisions are the same again every pod is up to date: against all of them.
        let settled = patched(
            "statefulset",
            json!({"spec": {"replicas": 5, "updateStrategy": {"rollingUpdate": {"partition": 3}}},
                   "status": {"replicas": 5, "readyReplicas": 5, "availableReplicas": 5, "updatedReplicas": 5}}),
        );
        assert!(Case::of(settled).section("rollout").contains("  Up to date 5/5 good\n"));
    }

    #[test]
    fn volume_claims_are_found_by_the_labels_of_the_selector() {
        // Claims made from a template carry the `matchLabels` of the selector and nothing of
        // its `matchExpressions`: asking for both would find none of them.
        let expressions = json!({"spec": {"selector": {
            "matchLabels": {"app.kubernetes.io/name": "kafka"},
            "matchExpressions": [{"key": "tier", "operator": "In", "values": ["data"]}]}}});
        let case = Case::of(patched("statefulset", expressions));
        let watch = |id: &str| {
            let query = case.query(id);
            assert_eq!(query.problem, None, "{id}");
            let ty = crate::pages::resolve_type(&case.types, &query.target).expect("a test type");
            query.watches(ty).into_iter().map(|(_, query)| query.label_selector).collect::<Vec<_>>()
        };
        assert_eq!(watch("pvcs"), [Some("app.kubernetes.io/name=kafka".to_owned())]);
        assert_eq!(watch("pods"), [Some("app.kubernetes.io/name=kafka,tier in (data)".to_owned())]);

        // Without claim templates there are no claims to look for (the labels would find the
        // claims of whatever else shares them).
        let mut plain = fixture("statefulset");
        plain["spec"].as_object_mut().expect("the fixture has a spec").remove("volumeClaimTemplates");
        let case = Case::of(plain);
        assert!(case.queries().iter().all(|query| &*query.id != "pvcs"));
        assert_eq!(case.section("pvcs"), "");
        assert!(case.page().diagnostics.is_empty(), "{}", case.dump());
    }

    #[test]
    fn statefulset_badges() {
        let badge = |patch: Json| {
            let badge = statefulset_badge(&patched("statefulset", patch));
            (badge.text.to_string(), badge.tone)
        };
        let new_revision = || json!({"updateRevision": "kafka-new"});
        let status = |mut fields: Json, updating: bool| {
            if updating {
                merge(&mut fields, &new_revision());
            }
            json!({"status": fields})
        };
        assert_eq!(badge(json!({})), ("Complete".into(), Tone::Good));
        assert_eq!(
            badge(json!({"spec": {"replicas": 0}, "status": {"replicas": 0}})),
            ("Scaled to zero".into(), Tone::Neutral)
        );
        assert_eq!(badge(json!({"metadata": {"generation": 5}})), ("Updating".into(), Tone::Info));
        assert_eq!(badge(status(json!({"replicas": 1}), false)), ("Scaling up 1/3".into(), Tone::Info));
        assert_eq!(badge(json!({"spec": {"replicas": 2}})), ("Scaling down".into(), Tone::Info));
        assert_eq!(badge(status(json!({"updatedReplicas": 1}), true)), ("Rolling out 1/3".into(), Tone::Info));
        assert_eq!(badge(status(json!({"readyReplicas": 1}), false)), ("Waiting for 2".into(), Tone::Warn));
        // OnDelete: nothing moves until someone deletes a pod.
        let on_delete = json!({"spec": {"updateStrategy": {"type": "OnDelete"}}, "status": {"updatedReplicas": 0, "updateRevision": "kafka-new"}});
        assert_eq!(badge(on_delete), ("Waiting for pod deletion".into(), Tone::Info));
        // A partition of 2 holds pods 0 and 1 back: one pod is all there is to update.
        let partition = |updated: i64| {
            json!({"spec": {"updateStrategy": {"rollingUpdate": {"partition": 2}}},
                   "status": {"updatedReplicas": updated, "updateRevision": "kafka-new"}})
        };
        assert_eq!(badge(partition(0)), ("Rolling out 0/1".into(), Tone::Info));
        assert_eq!(badge(partition(1)), ("Partitioned at 2".into(), Tone::Info));
        // Without revisions in the status (older servers), the counts decide.
        let old = json!({"status": {"currentRevision": null, "updateRevision": null, "updatedReplicas": 2}});
        assert_eq!(badge(old), ("Rolling out 2/3".into(), Tone::Info));
    }

    #[test]
    fn a_bare_statefulset() {
        let case = Case::of(bare("apps/v1", "StatefulSet"));
        let page = case.page();
        assert!(page.diagnostics.is_empty(), "{}", case.dump());
        // Nothing to select with and no claim templates: nothing is watched for pods or
        // claims, and the page says why there are no pods.
        let ids: Vec<String> = case.queries().iter().map(|q| q.id.to_string()).collect();
        assert_eq!(ids, ["pods", "services", "autoscalers"]);
        assert_eq!(case.query("pods").problem.as_deref(), Some("The object has no selector"));
        assert_eq!(badges(&case), "badges: [Scaling up 0/1 info]");
        assert_eq!(section_ids(&case), ["metadata", "rollout", "metrics", "pods"]);
        assert_eq!(
            case.section("rollout"),
            "== rollout: Rollout (progress)\n  Ready 0/1 warn\n  Up to date 0/1 warn\n  Available 0/1 warn\n"
        );
        assert!(case.section("pods").contains("(unavailable: The object has no selector)"), "{}", case.section("pods"));
    }

    #[test]
    fn a_healthy_daemonset() {
        let case = Case::of(fixture("daemonset")).rows(
            "pods",
            POD_HEADERS,
            &[
                &["node-exporter-a", "1/1", "Running", "0", "node-a"],
                &["node-exporter-b", "1/1", "Running", "0", "node-b"],
                &["node-exporter-c", "1/1", "Running", "0", "node-c"],
                &["node-exporter-d", "1/1", "Running", "0", "node-d"],
            ],
        );
        let dump = case.dump();
        assert!(case.page().diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:workloads/daemonset.yaml\nbadges: [Complete good]\nstats: Pods 4/4 ready (good) -> pods\n"),
            "{dump}"
        );
        assert_eq!(section_ids(&case), ["metadata", "rollout", "spec", "template", "containers", "metrics", "pods"]);
        assert_eq!(
            case.section("rollout"),
            "== rollout: Rollout (progress)\n  Scheduled 4/4 good\n  Ready 4/4 good\n  Up to date 4/4 good\n  Available 4/4 good\n"
        );
        assert_eq!(
            case.section("spec"),
            "== spec: Spec (fields)\n  Update strategy: RollingUpdate\n  Max surge: 0\n  Max unavailable: 10%\n  Revision history limit: 10\n  Selector: app.kubernetes.io/name=node-exporter\n"
        );
        assert_eq!(
            case.section("template"),
            "== template: Pod template (fields)\n  Service account: ->node-exporter\n  Pod labels: app.kubernetes.io/name=node-exporter\n  Node selector: kubernetes.io/os=linux\n  Priority class: system-node-critical\n  Termination grace: 30s\n  Host network: [Yes warn]\n  Tolerations: all taints\n  Other volumes: proc (hostPath), sys (hostPath)\n"
        );
        assert_eq!(
            case.section("containers"),
            "== containers: Containers (table)\n  | Name | Image* | Ports | CPU request / limit | Memory request / limit | Probes |\n  | `node-exporter` | `quay.io/prometheus/node-exporter:v1.8.1` | 9100 | 100m / 250m | 64Mi / 128Mi | liveness |\n"
        );
        assert_eq!(case.query("pods").want, Some(4), "one pod per node the daemon should run on");
        assert_eq!(case.query("pods").select.owner_uid.as_deref(), Some("uid-node-exporter"));
    }

    #[test]
    fn a_degraded_daemonset() {
        // One node's pod is not ready, one node runs a pod it should not, and a node is new.
        let value = patched(
            "daemonset",
            json!({"status": {"desiredNumberScheduled": 5, "numberReady": 3, "numberAvailable": 3, "numberUnavailable": 2,
                              "numberMisscheduled": 1, "updatedNumberScheduled": 4}}),
        );
        let case = Case::of(value).rows(
            "pods",
            POD_HEADERS,
            &[
                &["node-exporter-a", "1/1", "Running", "0", "node-a"],
                &["node-exporter-b", "0/1", "ImagePullBackOff", "0", "node-b"],
                &["node-exporter-c", "1/1", "Running", "0", "node-c"],
                &["node-exporter-d", "1/1", "Running", "0", "node-d"],
            ],
        );
        let dump = case.dump();
        assert!(
            dump.contains("badges: [Scheduling 4/5 info] [1 misscheduled warn]\nstats: Pods 3/5 ready (bad) -> pods\n"),
            "{dump}"
        );
        assert_eq!(
            case.section("rollout"),
            "== rollout: Rollout (progress)\n  Scheduled 4/5 warn\n  Ready 3/5 warn\n  Up to date 4/5 warn\n  Available 3/5 warn\n"
        );
        assert!(
            case.section("spec").contains("  Misscheduled: [1 warn]\n  Unavailable: [2 warn]\n"),
            "{}",
            case.section("spec")
        );
        assert!(
            case.section("pods")
                .contains("  [ImagePullBackOff bad] node-exporter-b  0/1 | ImagePullBackOff | 0 | node-b\n")
        );

        let badge = |patch: Json| {
            let badge = daemonset_badge(&patched("daemonset", patch));
            (badge.text.to_string(), badge.tone)
        };
        assert_eq!(badge(json!({})), ("Complete".into(), Tone::Good));
        assert_eq!(badge(json!({"status": {"desiredNumberScheduled": 0}})), ("No nodes".into(), Tone::Neutral));
        assert_eq!(badge(json!({"metadata": {"generation": 3}})), ("Updating".into(), Tone::Info));
        assert_eq!(badge(json!({"status": {"updatedNumberScheduled": 1}})), ("Rolling out 1/4".into(), Tone::Info));
        let on_delete =
            json!({"spec": {"updateStrategy": {"type": "OnDelete"}}, "status": {"updatedNumberScheduled": 1}});
        assert_eq!(badge(on_delete), ("Waiting for pod deletion".into(), Tone::Info));
        assert_eq!(badge(json!({"status": {"numberAvailable": 1}})), ("Waiting for 3".into(), Tone::Warn));
    }

    #[test]
    fn a_bare_daemonset() {
        let case = Case::of(bare("apps/v1", "DaemonSet"));
        assert!(case.page().diagnostics.is_empty(), "{}", case.dump());
        assert_eq!(badges(&case), "badges: [Pending info]");
        // Nothing is desired yet: the bars are there, neutral, and no pods are expected.
        assert_eq!(section_ids(&case), ["metadata", "rollout", "metrics", "pods"]);
        assert!(case.section("rollout").contains("  Ready 0/0 neutral\n"), "{}", case.section("rollout"));
        assert_eq!(case.query("pods").want, None);
    }

    #[test]
    fn a_replicaset_and_its_deployment() {
        let case = Case::of(fixture("replicaset"))
            .rows("owners/0", &["Name", "Ready", "Up-to-date", "Available"], &[&["api", "3/3", "3", "3"]])
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["api-7f6b4d-y1", "1/1", "Running", "0", "node-a"],
                    &["api-7f6b4d-y2", "1/1", "Running", "0", "node-b"],
                    &["api-7f6b4d-y3", "1/1", "Running", "0", "node-c"],
                ],
            );
        let dump = case.dump();
        assert!(case.page().diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:workloads/replicaset.yaml\nbadges: [Ready good]\nstats: Pods 3/3 ready (good) -> pods\n"),
            "{dump}"
        );
        assert_eq!(section_ids(&case), ["metadata", "replicas", "spec", "template", "containers", "metrics", "pods"]);
        // The parent, live: its uid is the one the ownerReference names.
        assert!(
            case.section("metadata").contains("  Owners: ->Deployment/api (good)\n"),
            "{}",
            case.section("metadata")
        );
        assert_eq!(
            case.section("replicas"),
            "== replicas: Replicas (progress)\n  Current 3/3 good\n  Ready 3/3 good\n  Available 3/3 good\n"
        );
        assert_eq!(
            case.section("spec"),
            "== spec: Spec (fields)\n  Revision: 7\n  Deployment wants: 3\n  Surge limit: 4\n  Pod template hash: `7f6b4d`\n  Selector: app.kubernetes.io/name=api, pod-template-hash=7f6b4d\n"
        );
        assert!(
            case.section("containers")
                .contains("| `api` | `registry.example.com/api:2.4.1` | 8080 | 250m / - | 256Mi / 512Mi | readiness |")
        );
        let query = case.query("pods");
        assert_eq!(query.select.labels.as_deref(), Some("app.kubernetes.io/name=api,pod-template-hash=7f6b4d"));
        assert_eq!((query.select.owner_uid.as_deref(), query.want), (Some("uid-api-7f6b4d"), Some(3)));
    }

    #[test]
    fn replicasets_that_are_not_fine() {
        let badge = |patch: Json| {
            let badge = replicaset_badge(&patched("replicaset", patch));
            (badge.text.to_string(), badge.tone, badge.tooltip.map(|tooltip| tooltip.to_string()))
        };
        assert_eq!(badge(json!({})), ("Ready".into(), Tone::Good, None));
        let quota = json!({"status": {"replicas": 1, "readyReplicas": 1, "availableReplicas": 1, "conditions": [
            {"type": "ReplicaFailure", "status": "True", "reason": "FailedCreate", "message": "pods \"api-7f6b4d-\" is forbidden: exceeded quota"}]}});
        assert_eq!(
            badge(quota.clone()),
            ("Failing".into(), Tone::Bad, Some("pods \"api-7f6b4d-\" is forbidden: exceeded quota".into()))
        );
        assert_eq!(badge(json!({"status": {"replicas": 2}})).0, "Scaling up 2/3");
        assert_eq!(badge(json!({"spec": {"replicas": 1}})).0, "Scaling down");
        assert_eq!(badge(json!({"status": {"availableReplicas": 1}})).0, "Waiting for 2");

        // The page of the failing one: the condition is listed, the bars and the pods agree.
        let case = Case::of(patched("replicaset", quota)).rows(
            "pods",
            POD_HEADERS,
            &[&["api-7f6b4d-y1", "1/1", "Running", "0", "node-a"]],
        );
        let dump = case.dump();
        assert!(dump.contains("badges: [Failing bad]\nstats: Pods 1/3 ready (warn) -> pods\n"), "{dump}");
        assert!(dump.contains("  Current 1/3 warn\n"), "{dump}");
        assert!(
            dump.contains("== conditions: Conditions (conditions)\n  ReplicaFailure [True bad] FailedCreate pods"),
            "{dump}"
        );

        // A previous revision kept for rollbacks: nothing runs, nothing is wrong, and the
        // header does not ask for pods.
        let old = patched(
            "replicaset",
            json!({"spec": {"replicas": 0}, "status": {"replicas": 0, "readyReplicas": 0, "availableReplicas": 0}}),
        );
        let case = Case::of(old);
        let dump = case.dump();
        assert!(dump.contains("badges: [Scaled to zero neutral]\nstats: \n"), "{dump}");
        assert!(dump.contains("  Current 0/0 neutral\n"), "{dump}");

        // Bare: one replica is the default, none exists.
        let case = Case::of(bare("apps/v1", "ReplicaSet"));
        assert!(case.page().diagnostics.is_empty(), "{}", case.dump());
        assert_eq!(badges(&case), "badges: [Scaling up 0/1 info]");
        assert_eq!(section_ids(&case), ["metadata", "replicas", "metrics", "pods"]);
    }

    #[test]
    fn a_complete_job() {
        let case = Case::of(fixture("job-complete"))
            .rows("owners/0", &["Name", "Schedule", "Suspend"], &[&["report", "0 * * * *", "False"]])
            .rows("pods", POD_HEADERS, &[&["report-29163300-x7k2p", "0/1", "Completed", "0", "node-a"]]);
        let dump = case.dump();
        assert!(case.page().diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:workloads/job.yaml\nbadges: [Complete good]\nstats: Succeeded 1/1 (neutral) · Duration 2m 35s (neutral)\n"),
            "{dump}"
        );
        assert_eq!(
            section_ids(&case),
            ["metadata", "progress", "status", "spec", "template", "containers", "metrics", "pods", "conditions"]
        );
        assert!(
            case.section("metadata").contains("  Owners: ->CronJob/report (good)\n"),
            "{}",
            case.section("metadata")
        );
        assert_eq!(case.section("progress"), "== progress: Progress (progress)\n  Succeeded 1/1 good\n");
        assert_eq!(
            case.section("status"),
            "== status: Status (fields)\n  Started: @1749999601\n  Completed: @1749999756\n  Succeeded pods: 1\n"
        );
        assert_eq!(
            case.section("spec"),
            "== spec: Spec (fields)\n  Completions: 1\n  Parallelism: 1\n  Completion mode: NonIndexed\n  Backoff limit: 6\n  Active deadline: 30m\n  Cleaned up after: 1d\n  Suspended: [No neutral]\n  Pod replacement: TerminatingOrFailed\n  Selector: batch.kubernetes.io/controller-uid=uid-report-29163300\n"
        );
        assert_eq!(
            case.section("template"),
            "== template: Pod template (fields)\n  Service account: ->report\n  Pod labels: batch.kubernetes.io/controller-uid=uid-report-29163300, batch.kubernetes.io/job-name=report-29163300\n  Restart policy: Never\n  Secrets: ->report-db\n"
        );
        // A pod that ran to completion is fine; the header counts completions, not ready pods.
        assert_eq!(
            case.section("pods"),
            "== pods: Pods (related) [1/1 ready good]\n  (ready) 1/1 ready good\n  [Completed good] report-29163300-x7k2p  0/1 | Completed | 0 | node-a\n  open: Pods of job/report-29163300\n"
        );
        let query = case.query("pods");
        assert_eq!(query.select.labels.as_deref(), Some("batch.kubernetes.io/controller-uid=uid-report-29163300"));
        assert_eq!((query.select.owner_uid.as_deref(), query.header), (Some("uid-report-29163300"), false));
    }

    #[test]
    fn a_failed_job() {
        let case = Case::of(fixture("job-failed")).rows(
            "pods",
            POD_HEADERS,
            &[
                &["db-migrate-0-abcde", "0/1", "Completed", "0", "node-a"],
                &["db-migrate-1-fghij", "0/1", "Error", "2", "node-b"],
            ],
        );
        let dump = case.dump();
        assert!(case.page().diagnostics.is_empty(), "{dump}");
        assert!(
            dump.contains(
                "badges: [Failed bad]\nstats: Succeeded 1/3 (neutral) · Started 1h 6m (neutral) · Failed 3 (bad)\n"
            ),
            "{dump}"
        );
        assert_eq!(section_ids(&case)[..3], ["metadata", "problem", "progress"]);
        assert_eq!(
            case.section("problem"),
            "== problem: Problem (message)\n  bad: The job failed: BackoffLimitExceeded\n  Job has reached the specified backoff limit\n"
        );
        assert_eq!(case.section("progress"), "== progress: Progress (progress)\n  Succeeded 1/3 warn\n");
        assert_eq!(
            case.section("status"),
            "== status: Status (fields)\n  Started: @1749996002\n  Succeeded pods: 1\n  Failed pods: [3 bad]\n  Completed indexes: `0`\n  Failed indexes: `1`\n"
        );
        assert!(
            case.section("pods").starts_with(
                "== pods: Pods (related) [1/2 ready bad]\n  (ready) 1/2 ready bad\n  [Error bad] db-migrate-1-fghij "
            ),
            "{}",
            case.section("pods")
        );
        assert!(
            dump.contains("  Failed [True bad] BackoffLimitExceeded Job has reached the specified backoff limit\n"),
            "{dump}"
        );
    }

    #[test]
    fn job_badges() {
        let badge = |value: Json| {
            let badge = job_badge(&value);
            (badge.text.to_string(), badge.tone)
        };
        let running = || {
            let mut job = fixture("job-complete");
            job["status"] = json!({"startTime": "2025-06-15T15:00:01Z", "active": 1, "ready": 1});
            job
        };
        let with = |patch: Json| {
            let mut job = running();
            merge(&mut job, &patch);
            job
        };
        assert_eq!(badge(fixture("job-complete")), ("Complete".into(), Tone::Good));
        assert_eq!(badge(fixture("job-failed")), ("Failed".into(), Tone::Bad));
        assert_eq!(badge(running()), ("Running".into(), Tone::Info));
        assert_eq!(
            badge(with(json!({"spec": {"suspend": true}, "status": {"active": 0}}))),
            ("Suspended".into(), Tone::Warn)
        );
        let failing = json!({"status": {"conditions": [{"type": "FailureTarget", "status": "True", "reason": "DeadlineExceeded"}]}});
        assert_eq!(badge(with(failing)), ("Failing".into(), Tone::Bad));
        // A condition that is there but False decides nothing.
        let not_failed = json!({"status": {"conditions": [{"type": "Failed", "status": "False"}]}});
        assert_eq!(badge(with(not_failed)), ("Running".into(), Tone::Info));
        assert_eq!(badge(with(json!({"status": {"active": 0}}))), ("Pending".into(), Tone::Warn));
        assert_eq!(badge(bare("batch/v1", "Job")), ("Not started".into(), Tone::Warn));

        // The page of a running job: when it started instead of how long it took, and no
        // problem. Its pod is not ready yet, which the pods list shows and the header does not.
        let case =
            Case::of(running()).rows("pods", POD_HEADERS, &[&["report-x", "0/1", "ContainerCreating", "0", "node-a"]]);
        let dump = case.dump();
        assert!(
            dump.contains("badges: [Running info]\nstats: Succeeded 0/1 (neutral) · Started 6m 39s (neutral)\n"),
            "{dump}"
        );
        assert!(dump.contains("  Active pods: [1 info]\n  Ready pods: 1\n"), "{dump}");
        assert_eq!(case.section("problem"), "");

        let case = Case::of(bare("batch/v1", "Job"));
        assert!(case.page().diagnostics.is_empty(), "{}", case.dump());
        assert_eq!(section_ids(&case), ["metadata", "metrics", "pods"]);
        assert!(case.dump().contains("stats: Succeeded 0 (neutral)\n"), "{}", case.dump());
    }

    #[test]
    fn a_work_queue_job_has_no_number_of_completions_to_reach() {
        // `parallelism` without `completions`: done when one pod succeeds and the rest have
        // exited, and more than one pod may succeed. There is no denominator to show.
        let mut job = fixture("job-complete");
        job["spec"].as_object_mut().expect("the fixture has a spec").remove("completions");
        job["spec"]["parallelism"] = json!(5);
        job["status"] = json!({"startTime": "2025-06-15T15:00:01Z", "active": 2, "succeeded": 3});
        let case = Case::of(job);
        let dump = case.dump();
        assert!(case.page().diagnostics.is_empty(), "{dump}");
        assert!(dump.contains("badges: [Running info]\nstats: Succeeded 3 (neutral) · Started"), "{dump}");
        assert_eq!(case.section("progress"), "", "{dump}");
        assert!(dump.contains("  Completions: Until one pod succeeds (work queue)\n  Parallelism: 5\n"), "{dump}");

        // With completions the bar and the denominator are back.
        let mut fixed = fixture("job-complete");
        fixed["spec"]["completions"] = json!(4);
        fixed["status"] = json!({"startTime": "2025-06-15T15:00:01Z", "active": 2, "succeeded": 3});
        let case = Case::of(fixed);
        assert!(case.dump().contains("stats: Succeeded 3/4 (neutral)"), "{}", case.dump());
        assert_eq!(case.section("progress"), "== progress: Progress (progress)\n  Succeeded 3/4 warn\n");
    }

    #[test]
    fn a_cronjob_and_its_jobs() {
        let case = Case::of(fixture("cronjob")).rows(
            "jobs",
            JOB_HEADERS,
            &[
                &["report-29163180", "Complete", "1/1", "2m38s"],
                &["report-29163240", "Failed", "0/1", "30m"],
                &["report-29163300", "Running", "0/1", "6m"],
            ],
        );
        let dump = case.dump();
        assert!(case.page().diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:workloads/cronjob.yaml\nbadges: [Running info]\nstats: Schedule 0 * * * * (neutral) · Last run 6m 40s (neutral) · Last job Running (info) -> jobs\n"),
            "{dump}"
        );
        assert_eq!(section_ids(&case), ["metadata", "schedule", "job-template", "template", "containers", "jobs"]);
        assert_eq!(
            case.section("schedule"),
            "== schedule: Schedule (fields)\n  Schedule: `0 * * * *`\n  Time zone: Pacific/Auckland\n  Suspended: [No neutral]\n  Concurrency: Forbid\n  Starting deadline: 5m\n  Last scheduled: @1749999600\n  Last successful: @1749996160\n  Running jobs: ->report-29163300\n  Successful jobs kept: 3\n  Failed jobs kept: 1\n"
        );
        assert_eq!(
            case.section("job-template"),
            "== job-template: Job template (fields)\n  Completions: 1\n  Parallelism: 1\n  Backoff limit: 6\n  Active deadline: 30m\n  Cleaned up after: 1d\n"
        );
        // The pod template is the job template's.
        assert_eq!(
            case.section("template"),
            "== template: Pod template (fields)\n  Service account: ->report\n  Pod labels: app.kubernetes.io/name=report\n  Restart policy: Never\n  Secrets: ->report-db\n"
        );
        assert!(
            case.section("containers")
                .contains("| `report` | `registry.example.com/report:1.9.0` | - | 500m / 1 | 1Gi / 1Gi | - |")
        );
        // A history: newest first, whatever its state.
        assert_eq!(
            case.section("jobs"),
            "== jobs: Jobs (related) [1/3 ready bad]\n  (ready) 1/3 ready bad\n  [Running info] report-29163300  Running | 0/1 | 6m\n  [Failed bad] report-29163240  Failed | 0/1 | 30m\n  [Complete good] report-29163180  Complete | 1/1 | 2m38s\n  open: Jobs of cronjob/report\n"
        );
        let query = case.query("jobs");
        assert_eq!(
            (query.select.owner_uid.as_deref(), query.select.labels.as_deref(), query.header),
            (Some("uid-report"), None, false)
        );
    }

    #[test]
    fn cronjobs_that_do_not_run() {
        let suspended = patched("cronjob", json!({"spec": {"suspend": true}, "status": {"active": null}}));
        let case = Case::of(suspended).rows("jobs", JOB_HEADERS, &[&["report-29163240", "Failed", "0/1", "30m"]]);
        let dump = case.dump();
        assert!(dump.contains("badges: [Suspended warn]\n"), "{dump}");
        assert!(dump.contains(" · Last job Failed (bad) -> jobs\n"), "{dump}");
        assert!(case.section("schedule").contains("  Suspended: [Yes warn]\n"));
        assert!(!case.section("schedule").contains("Running jobs"), "{}", case.section("schedule"));

        let idle = patched("cronjob", json!({"status": {"active": []}}));
        assert_eq!(badges(&Case::of(idle)), "badges: [Scheduled good]");

        // Bare: never ran, no jobs; the jobs list has not been refused or failed, it is empty.
        let case = Case::of(bare("batch/v1", "CronJob"));
        assert!(case.page().diagnostics.is_empty(), "{}", case.dump());
        assert_eq!(badges(&case), "badges: [Never run neutral]");
        assert_eq!(section_ids(&case), ["metadata", "jobs"]);
        assert!(case.dump().contains("stats: \n"), "{}", case.dump());
        // No uid yet: the children cannot be asked for, and the page says so.
        assert_eq!(case.query("jobs").problem.as_deref(), Some("The object has no uid yet"));

        // While the jobs are still loading the header claims nothing about the last one.
        let loading = Case::of(fixture("cronjob")).loading();
        assert!(!loading.dump().contains("Last job"), "{}", loading.dump());
    }

    #[test]
    fn odd_pod_templates_do_not_break_the_page() {
        // Wrong types everywhere a template can have them.
        let odd = json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "odd", "namespace": "team-search", "uid": "uid-odd"},
            "spec": {
                "replicas": "three",
                "selector": {"matchLabels": {"app": "odd"}},
                "template": {
                    "metadata": {"labels": {"app": "odd", "n": 1}},
                    "spec": {
                        "containers": [{"image": 7}, "not an object", {"name": "c", "ports": [{"containerPort": "http"}, {}], "resources": {"limits": {"cpu": 2}}, "livenessProbe": null}],
                        "initContainers": {"name": "not a list"},
                        "volumes": [{"name": "v"}, {"configMap": {}}, 3],
                        "tolerations": [{}],
                        "terminationGracePeriodSeconds": "soon",
                        "affinity": {"nodeAffinity": {}}
                    }
                }
            },
            "status": {"replicas": "many", "conditions": "none"}
        });
        let case =
            Case::of(odd).rows("services", SERVICE_HEADERS, &[&["odd", "ClusterIP", "10.0.0.1", "80/TCP", "app=odd"]]);
        let dump = case.dump();
        assert_eq!(
            case.section("template"),
            "== template: Pod template (fields)\n  Pod labels: app=odd, n=\n  Tolerations: all taints\n"
        );
        assert_eq!(
            case.section("containers"),
            "== containers: Containers (table)\n  | Name | Image* | Ports | CPU request / limit | Memory request / limit | Probes |\n  | `?` | - | - | - | - | - |\n  | `?` | - | - | - | - | - |\n  | `c` | - | - | - / 2 | - | - |\n"
        );
        assert!(dump.contains("== services: Services (related) [1 neutral]\n"), "{dump}");
        // A template that is not there at all: no template sections, for every kind.
        for (api_version, kind) in [
            ("apps/v1", "Deployment"),
            ("apps/v1", "StatefulSet"),
            ("apps/v1", "DaemonSet"),
            ("apps/v1", "ReplicaSet"),
            ("batch/v1", "Job"),
            ("batch/v1", "CronJob"),
        ] {
            let case = Case::of(bare(api_version, kind));
            assert_eq!(
                (case.section("template"), case.section("containers")),
                (String::new(), String::new()),
                "{kind}"
            );
            assert!(case.page().source.starts_with("builtin:workloads/"), "{kind}");
        }
    }
}
