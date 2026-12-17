//! Pages for: Pod, Node.
//!
//! Definitions live in `pods_nodes/*.yaml`, fixtures in `../fixtures/pods_nodes/*.json`. The
//! YAML holds the plain facts and the lookups; the hooks here add what needs logic: the pod
//! status as `kubectl get` prints it, the one problem worth a banner, containers joined with
//! their statuses, volumes with links by type, and a node's capacity table. (The Services whose
//! selector matches a pod are a `match:` in the YAML.)

use serde_json::Value as Json;

use crate::format::{cell_text, parse_rfc3339};
use crate::object::KubeObject;
use crate::pages::health::status_tone;
use crate::pages::registry::Builtin;
use crate::pages::template::{clip, format_bytes};
use crate::pages::{
    Badge, DataTable, Field, Link, Message, NOTHING_REFERENCED, NameRef, Page, PageContext, Progress, QueryScope,
    RelatedData, RelatedQuery, RelatedSet, Section, SectionBody, Stat, Tone, TypeRef, Value, builtin, limits,
};
use crate::types::Row;

pub(super) fn pages() -> Vec<Builtin> {
    vec![
        Builtin::yaml("pods_nodes/pod.yaml", include_str!("pods_nodes/pod.yaml")).queries(pod_queries).extend(pod),
        Builtin::yaml("pods_nodes/node.yaml", include_str!("pods_nodes/node.yaml")).extend(node),
    ]
}

// ---------------------------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------------------------

fn list<'a>(value: &'a Json, pointer: &str) -> &'a [Json] {
    value.pointer(pointer).and_then(Json::as_array).map_or(&[], Vec::as_slice)
}

/// The string at `pointer`, or `""`.
fn text<'a>(value: &'a Json, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Json::as_str).unwrap_or_default()
}

/// The object at `pointer` (a container state such as `/state/waiting`).
fn object<'a>(value: &'a Json, pointer: &str) -> Option<&'a Json> {
    value.pointer(pointer).filter(|found| found.is_object())
}

/// A number or a string (ports and quantities are either) as text.
fn scalar(value: Option<&Json>) -> Option<String> {
    match value? {
        Json::String(text) if !text.is_empty() => Some(text.clone()),
        Json::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn condition<'a>(value: &'a Json, ty: &str) -> Option<&'a Json> {
    list(value, "/status/conditions").iter().find(|c| text(c, "/type") == ty)
}

fn condition_is_true(value: &Json, ty: &str) -> bool {
    condition(value, ty).is_some_and(|c| text(c, "/status") == "True")
}

// ---------------------------------------------------------------------------------------------
// Pod: queries
// ---------------------------------------------------------------------------------------------

/// By-name lookups of ConfigMaps and of Secrets per pod; the rest are counted as dropped.
/// Keeps the page within its budget of watches whatever the pod mounts.
const MAX_REFS: usize = 5;

/// Present in every namespace and projected into every pod: not worth a lookup.
const ROOT_CA: &str = "kube-root-ca.crt";

#[derive(Clone, Copy, PartialEq)]
enum Source {
    ConfigMap,
    Secret,
}

/// Names of the ConfigMaps (or Secrets) the pod refers to outside plain volumes: projected
/// volume sources, `envFrom`, `env[].valueFrom` and, for Secrets, `imagePullSecrets`.
fn referenced(pod: &Json, source: Source) -> Vec<&str> {
    let (projected, env_from, env) = match source {
        Source::ConfigMap => ("/configMap/name", "/configMapRef/name", "/valueFrom/configMapKeyRef/name"),
        Source::Secret => ("/secret/name", "/secretRef/name", "/valueFrom/secretKeyRef/name"),
    };
    let mut names: Vec<&str> = Vec::new();
    for volume in list(pod, "/spec/volumes") {
        names.extend(list(volume, "/projected/sources").iter().map(|s| text(s, projected)));
    }
    for containers in ["/spec/initContainers", "/spec/containers", "/spec/ephemeralContainers"] {
        for container in list(pod, containers) {
            names.extend(list(container, "/envFrom").iter().map(|e| text(e, env_from)));
            names.extend(list(container, "/env").iter().map(|e| text(e, env)));
        }
    }
    if source == Source::Secret {
        names.extend(list(pod, "/spec/imagePullSecrets").iter().map(|s| text(s, "/name")));
    }
    names.retain(|name| !name.is_empty() && *name != ROOT_CA);
    names
}

/// Adds `extra` names to the by-name query `id` of the definition and caps it at [`MAX_REFS`].
fn add_names(queries: &mut [RelatedQuery], id: &str, extra: Vec<&str>) {
    let Some(query) = queries.iter_mut().find(|query| &*query.id == id) else { return };
    let names = &mut query.select.names;
    names.retain(|known| &*known.name != ROOT_CA);
    for name in extra {
        if !names.iter().any(|known| &*known.name == name) {
            names.push(NameRef { name: name.into(), uid: None });
        }
    }
    query.dropped_names += names.len().saturating_sub(MAX_REFS);
    names.truncate(MAX_REFS);
    if names.is_empty() {
        if query.problem.is_none() {
            query.problem = Some(NOTHING_REFERENCED.into());
        }
    } else if query.problem.as_deref() == Some(NOTHING_REFERENCED) {
        query.problem = None;
    }
}

/// The controller one level above the pod's owner, read from names (Table rows carry no
/// ownerReferences, so the owner's own owner cannot be followed): a ReplicaSet named
/// `<deployment>-<pod-template-hash>` belongs to that Deployment, a Job named
/// `<cronjob>-<scheduled minute>` to that CronJob. The page shows it only when it exists.
fn inferred_controller(obj: &KubeObject) -> Option<(TypeRef, String)> {
    let owners = obj.owner_references();
    let owner = owners.iter().find(|owner| owner.controller)?;
    let (kind, name) = match (owner.kind, owner.api_version.split('/').next().unwrap_or_default()) {
        ("ReplicaSet", "apps") => {
            let hash = obj.labels().find(|(key, _)| *key == "pod-template-hash").map(|(_, hash)| hash)?;
            (TypeRef::new("apps", "Deployment"), owner.name.strip_suffix(hash)?.strip_suffix('-')?)
        }
        ("Job", "batch") => {
            let (name, stamp) = owner.name.rsplit_once('-')?;
            let scheduled = stamp.len() >= 6 && stamp.bytes().all(|b| b.is_ascii_digit());
            (TypeRef::new("batch", "CronJob"), scheduled.then_some(name)?)
        }
        _ => return None,
    };
    (!name.is_empty()).then(|| (kind, name.to_owned()))
}

fn pod_queries(obj: &KubeObject, _cx: &PageContext, queries: &mut Vec<RelatedQuery>) {
    let pod = obj.value();
    add_names(queries, "configmaps", referenced(pod, Source::ConfigMap));
    add_names(queries, "secrets", referenced(pod, Source::Secret));
    if let (Some(namespace), Some((target, name))) = (obj.namespace(), inferred_controller(obj)) {
        let title = target.kind.clone();
        let mut query = RelatedQuery::new("controller", title, target, QueryScope::Namespace(namespace.into()));
        query.select.names = vec![NameRef { name: name.into(), uid: None }];
        queries.push(query);
    }
}

// ---------------------------------------------------------------------------------------------
// Pod: status
// ---------------------------------------------------------------------------------------------

/// Why a container ended, as `kubectl get pods` prints it: the reason, else the signal or the
/// exit code.
fn exit_reason(terminated: &Json) -> String {
    let int = |key: &str| terminated.get(key).and_then(Json::as_i64).unwrap_or(0);
    match (text(terminated, "/reason"), int("signal")) {
        ("", 0) => format!("ExitCode:{}", int("exitCode")),
        ("", signal) => format!("Signal:{signal}"),
        (reason, _) => reason.to_owned(),
    }
}

/// The STATUS column of `kubectl get pods`: the phase refined by what the containers are doing
/// (`Init:1/2`, `CrashLoopBackOff`, `Completed`, `Terminating`).
fn pod_status(pod: &Json) -> String {
    let status_reason = text(pod, "/status/reason");
    let phase = text(pod, "/status/phase");
    let mut reason = match (status_reason, phase) {
        ("", "") => "Unknown".to_owned(),
        ("", phase) => phase.to_owned(),
        (reason, _) => reason.to_owned(),
    };
    if condition(pod, "PodScheduled").is_some_and(|c| text(c, "/reason") == "SchedulingGated") {
        reason = "SchedulingGated".to_owned();
    }

    let init_specs = list(pod, "/spec/initContainers");
    let mut initializing = false;
    for (at, status) in list(pod, "/status/initContainerStatuses").iter().enumerate() {
        let terminated = object(status, "/state/terminated");
        if terminated.is_some_and(|t| t.get("exitCode").and_then(Json::as_i64) == Some(0)) {
            continue;
        }
        let sidecar = init_specs
            .iter()
            .any(|spec| text(spec, "/name") == text(status, "/name") && text(spec, "/restartPolicy") == "Always");
        if sidecar && status.get("started").and_then(Json::as_bool) == Some(true) {
            continue;
        }
        let waiting = text(status, "/state/waiting/reason");
        reason = match terminated {
            Some(terminated) => format!("Init:{}", exit_reason(terminated)),
            None if !waiting.is_empty() && waiting != "PodInitializing" => format!("Init:{waiting}"),
            None => format!("Init:{at}/{}", init_specs.len()),
        };
        initializing = true;
        break;
    }

    if !initializing || condition_is_true(pod, "Initialized") {
        let mut has_running = false;
        for status in list(pod, "/status/containerStatuses").iter().rev() {
            let waiting = text(status, "/state/waiting/reason");
            if !waiting.is_empty() {
                reason = waiting.to_owned();
            } else if let Some(terminated) = object(status, "/state/terminated") {
                reason = exit_reason(terminated);
            } else if status.get("ready").and_then(Json::as_bool) == Some(true)
                && object(status, "/state/running").is_some()
            {
                has_running = true;
            }
        }
        // A container finished, others still run: the pod is running.
        if reason == "Completed" && has_running {
            reason = if condition_is_true(pod, "Ready") { "Running" } else { "NotReady" }.to_owned();
        }
    }

    if pod.pointer("/metadata/deletionTimestamp").is_some_and(|t| !t.is_null()) {
        if status_reason == "NodeLost" {
            reason = "Unknown".to_owned();
        } else if !matches!(phase, "Succeeded" | "Failed") {
            reason = "Terminating".to_owned();
        }
    }
    reason
}

/// Running and done are good; anything else is a pod that is not serving: bad when it says it
/// failed, warn while it may still get there.
fn pod_status_tone(status: &str) -> Tone {
    match status {
        "Running" | "Completed" | "Succeeded" => Tone::Good,
        other if other.contains("ExitCode:") || other.contains("Signal:") => Tone::Bad,
        other => match status_tone(other) {
            Tone::Bad => Tone::Bad,
            _ => Tone::Warn,
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Pod: containers
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Role {
    Init,
    /// An init container with `restartPolicy: Always`: it keeps running beside the others.
    Sidecar,
    Main,
    Ephemeral,
}

struct Container<'a> {
    role: Role,
    spec: &'a Json,
    status: Option<&'a Json>,
}

impl<'a> Container<'a> {
    fn name(&self) -> &'a str {
        text(self.spec, "/name")
    }

    fn restarts(&self) -> i64 {
        self.status.and_then(|s| s.get("restartCount")).and_then(Json::as_i64).unwrap_or(0)
    }

    fn ready(&self) -> Option<bool> {
        self.status.and_then(|s| s.get("ready")).and_then(Json::as_bool)
    }

    /// Counts in the pod's `n/m ready`.
    fn serves(&self) -> bool {
        matches!(self.role, Role::Main | Role::Sidecar)
    }
}

/// Every container of the pod with its status, in start order.
fn containers(pod: &Json) -> Vec<Container<'_>> {
    let mut out = Vec::new();
    for (specs, statuses, role) in [
        ("/spec/initContainers", "/status/initContainerStatuses", Role::Init),
        ("/spec/containers", "/status/containerStatuses", Role::Main),
        ("/spec/ephemeralContainers", "/status/ephemeralContainerStatuses", Role::Ephemeral),
    ] {
        let statuses = list(pod, statuses);
        for spec in list(pod, specs).iter().filter(|spec| spec.is_object()) {
            let role = match role {
                Role::Init if text(spec, "/restartPolicy") == "Always" => Role::Sidecar,
                role => role,
            };
            let status = statuses.iter().find(|status| text(status, "/name") == text(spec, "/name"));
            out.push(Container { role, spec, status });
        }
    }
    out
}

/// The state badge of a container; the kubelet's message, when it gives one, is the tooltip.
fn state_badge(container: &Container) -> Badge {
    let Some(status) = container.status else { return Badge::new("Not started", Tone::Neutral) };
    let badge = builtin::container_state(Some(status));
    let message = ["/state/waiting/message", "/state/terminated/message"]
        .iter()
        .map(|pointer| text(status, pointer))
        .find(|message| !message.is_empty());
    match message {
        Some(message) => badge.tooltip(clip(message, limits::MAX_TEXT)),
        None => badge,
    }
}

fn name_cell(container: &Container) -> Value {
    let marker = match container.role {
        Role::Init => "init",
        Role::Sidecar => "sidecar",
        Role::Ephemeral => "ephemeral",
        Role::Main => return Value::mono(container.name()),
    };
    Value::List(vec![Value::mono(container.name()), Value::badge(marker, Tone::Neutral)])
}

/// Name, image, state, readiness, restarts, when it started and why the previous instance
/// ended.
fn containers_table(containers: &[Container]) -> DataTable {
    let rows = containers
        .iter()
        .map(|container| {
            let restarts = container.restarts();
            let last = builtin::last_termination(container.status);
            let started = container
                .status
                .map(|status| text(status, "/state/running/startedAt"))
                .and_then(parse_rfc3339)
                .map_or(Value::Missing, Value::Time);
            vec![
                name_cell(container),
                Value::mono(text(container.spec, "/image")),
                Value::Badge(state_badge(container)),
                match container.ready() {
                    Some(true) => Value::text("Yes"),
                    Some(false) => Value::text("No"),
                    None => Value::Missing,
                },
                if restarts > 0 { Value::badge(restarts.to_string(), Tone::Warn) } else { Value::text("0") },
                started,
                last.as_ref().map_or(Value::Missing, |(why, _)| Value::text(why.as_str())),
                last.and_then(|(_, at)| at).map_or(Value::Missing, Value::Time),
            ]
        })
        .collect();
    DataTable::sized(
        &["Name", "Image", "State", "Ready", "Restarts", "Started", "Last termination", "Ended"],
        Some(1),
        rows,
        "No containers",
    )
}

/// `8080 (http)`, `53/UDP (dns)`.
fn port(port: &Json) -> Option<Value> {
    let mut out = scalar(port.get("containerPort"))?;
    match text(port, "/protocol") {
        "" | "TCP" => {}
        protocol => out = format!("{out}/{protocol}"),
    }
    match text(port, "/name") {
        "" => {}
        name => out = format!("{out} ({name})"),
    }
    Some(Value::text(out))
}

/// `Readiness: HTTP :8080/ready every 10s`.
fn probe(label: &str, container: &Json, key: &str) -> Option<Value> {
    let probe = container.get(key).filter(|probe| probe.is_object())?;
    let port = |pointer: &str| scalar(probe.pointer(pointer)).unwrap_or_default();
    let how = if let Some(http) = object(probe, "/httpGet") {
        let scheme = if text(http, "/scheme") == "HTTPS" { "HTTPS" } else { "HTTP" };
        format!("{scheme} :{}{}", port("/httpGet/port"), text(http, "/path"))
    } else if object(probe, "/tcpSocket").is_some() {
        format!("TCP :{}", port("/tcpSocket/port"))
    } else if object(probe, "/grpc").is_some() {
        format!("gRPC :{}", port("/grpc/port"))
    } else if object(probe, "/exec").is_some() {
        let command: Vec<&str> = list(probe, "/exec/command").iter().filter_map(Json::as_str).collect();
        format!("exec {}", clip(&command.join(" "), 40))
    } else {
        "unknown".to_owned()
    };
    let every = probe.get("periodSeconds").and_then(Json::as_i64).map(|s| format!(" every {s}s")).unwrap_or_default();
    Some(Value::text(format!("{label}: {how}{every}")))
}

fn items(values: Vec<Value>) -> Value {
    if values.is_empty() { Value::Missing } else { Value::List(values) }
}

/// What each container asks for: ports, requests, limits and probes.
fn resources_table(containers: &[Container]) -> DataTable {
    let rows = containers
        .iter()
        .map(|container| {
            let spec = container.spec;
            let quantity = |pointer: &str| scalar(spec.pointer(pointer)).map_or(Value::Missing, Value::text);
            let probes = [("Liveness", "livenessProbe"), ("Readiness", "readinessProbe"), ("Startup", "startupProbe")]
                .iter()
                .filter_map(|(label, key)| probe(label, spec, key))
                .collect();
            vec![
                name_cell(container),
                items(list(spec, "/ports").iter().filter_map(port).take(limits::MAX_LIST_ITEMS).collect()),
                quantity("/resources/requests/cpu"),
                quantity("/resources/limits/cpu"),
                quantity("/resources/requests/memory"),
                quantity("/resources/limits/memory"),
                items(probes),
            ]
        })
        .collect();
    DataTable::sized(
        &["Name", "Ports", "CPU request", "CPU limit", "Memory request", "Memory limit", "Probes"],
        Some(6),
        rows,
        "No containers",
    )
}

// ---------------------------------------------------------------------------------------------
// Pod: header and problem
// ---------------------------------------------------------------------------------------------

fn pod_header(pod: &Json, containers: &[Container], page: &mut Page) {
    let status = pod_status(pod);
    let ready = condition_is_true(pod, "Ready");
    let mut badges = vec![Badge::new(status.as_str(), pod_status_tone(&status))];
    if status == "Running" && !ready {
        let badge = Badge::new("Not ready", Tone::Warn);
        badges.push(match condition(pod, "Ready").map(|c| text(c, "/message")) {
            Some(message) if !message.is_empty() => badge.tooltip(clip(message, limits::MAX_TEXT)),
            _ => badge,
        });
    }
    // An empty object keeps an empty header.
    if pod.get("status").is_some() || pod.get("spec").is_some() {
        page.header.badges = badges;
    }

    let mut stats = Vec::new();
    let serving: Vec<&Container> = containers.iter().filter(|c| c.serves()).collect();
    if !serving.is_empty() {
        let have = serving.iter().filter(|c| c.ready() == Some(true)).count();
        let tone = match (have == serving.len(), text(pod, "/status/phase")) {
            (true, _) => Tone::Good,
            (false, "Succeeded") => Tone::Neutral,
            (false, "Failed") => Tone::Bad,
            (false, _) => Tone::Warn,
        };
        stats.push(Stat {
            label: "Containers".into(),
            value: format!("{have}/{} ready", serving.len()).into(),
            tone,
            section: Some("containers".into()),
            link: None,
        });
    }
    let restarts: i64 = containers.iter().map(Container::restarts).sum();
    if restarts > 0 {
        stats.push(Stat {
            label: "Restarts".into(),
            value: restarts.to_string().into(),
            tone: Tone::Warn,
            section: Some("containers".into()),
            link: None,
        });
    }
    page.header.stats.splice(0..0, stats);
}

fn message(tone: Tone, title: String, detail: &str) -> Message {
    Message {
        tone,
        title: title.into(),
        detail: Some(detail).filter(|detail| !detail.is_empty()).map(|detail| clip(detail, limits::MAX_TEXT)),
    }
}

/// The one thing that keeps the pod from running, most fundamental first: the pod as a whole
/// (evicted, node lost), then scheduling, then the first container that cannot start or died.
fn pod_problem(pod: &Json, containers: &[Container]) -> Option<Message> {
    let (reason, detail) = (text(pod, "/status/reason"), text(pod, "/status/message"));
    if !reason.is_empty() || !detail.is_empty() {
        let title = if reason.is_empty() { "The pod reports a problem" } else { reason };
        return Some(message(Tone::Bad, title.to_owned(), detail));
    }
    if let Some(scheduled) = condition(pod, "PodScheduled").filter(|c| text(c, "/status") == "False") {
        let title = match text(scheduled, "/reason") {
            "" => "Not scheduled".to_owned(),
            reason => format!("Not scheduled: {reason}"),
        };
        return Some(message(Tone::Warn, title, text(scheduled, "/message")));
    }
    let finished = text(pod, "/status/phase") == "Succeeded";
    containers.iter().filter(|_| !finished).find_map(|container| {
        let status = container.status?;
        let name = container.name();
        if let Some(waiting) = object(status, "/state/waiting") {
            let badge = builtin::container_state(Some(status));
            if badge.tone != Tone::Bad {
                return None;
            }
            let mut detail = text(waiting, "/message").to_owned();
            if let Some((why, _)) = builtin::last_termination(Some(status)) {
                if !detail.is_empty() {
                    detail.push_str(". ");
                }
                detail.push_str(&format!("Last exit: {why}"));
            }
            let reason = text(waiting, "/reason");
            return Some(message(Tone::Bad, format!("Container {name} cannot start: {reason}"), &detail));
        }
        let terminated = object(status, "/state/terminated")?;
        let code = terminated.get("exitCode").and_then(Json::as_i64).unwrap_or(0);
        (code != 0).then(|| {
            let title = match text(terminated, "/reason") {
                "" => format!("Container {name} exited with code {code}"),
                reason => format!("Container {name} failed: {reason} · exit {code}"),
            };
            message(Tone::Bad, title, text(terminated, "/message"))
        })
    })
}

// ---------------------------------------------------------------------------------------------
// Pod: owners, volumes, services
// ---------------------------------------------------------------------------------------------

/// "Controlled by": the inferred Deployment / CronJob (when the lookup found it), then the
/// owners, each with its live status.
fn controlled_by(obj: &KubeObject, related: &RelatedData, cx: &PageContext, page: &mut Page) {
    let mut links: Vec<Value> = Vec::new();
    if let Some(set) = related.get("controller")
        && let Some(row) = set.rows.first()
    {
        links.push(Value::Link(Link {
            text: row.name.clone(),
            target: set.target(row),
            prefix: Some(set.query.target.kind.clone()),
            tone: Some(set.health(row).tone),
        }));
    }
    links.extend(builtin::owner_links(obj, related, cx).into_iter().map(Value::Link));
    if links.is_empty() {
        return;
    }
    let field = Field::new("Controlled by", Value::List(links));
    match page.section_mut("pod").map(|section| &mut section.body) {
        Some(SectionBody::Fields(fields)) => fields.insert(0, field),
        _ => page.insert_after("metadata", Section::new("pod", "Pod", SectionBody::Fields(vec![field]))),
    }
}

/// A link to the ConfigMap, Secret or claim `name` in the pod's namespace, with its live
/// status when the page looked it up.
fn source_link(kind: &str, name: &str, obj: &KubeObject, related: &RelatedData, cx: &PageContext) -> Value {
    if name.is_empty() {
        return Value::Missing;
    }
    let mut link = builtin::link_to(cx.types, &TypeRef::new("", kind), obj.namespace(), name);
    link.tone = link.target.as_ref().and_then(|target| builtin::live_tone(related, target));
    Value::Link(link)
}

/// The type of a volume in words and where its content comes from.
fn volume_source(volume: &Json, obj: &KubeObject, related: &RelatedData, cx: &PageContext) -> (String, Value) {
    let link = |kind: &str, name: &str| source_link(kind, name, obj, related, cx);
    let Some((key, source)) = volume.as_object().and_then(|v| v.iter().find(|(key, _)| *key != "name")) else {
        return ("Unknown".to_owned(), Value::Missing);
    };
    let (ty, value) = match key.as_str() {
        "configMap" => ("Config map", link("ConfigMap", text(source, "/name"))),
        "secret" => ("Secret", link("Secret", text(source, "/secretName"))),
        "persistentVolumeClaim" => ("Volume claim", link("PersistentVolumeClaim", text(source, "/claimName"))),
        // The claim of a generic ephemeral volume is named after the pod and the volume.
        "ephemeral" => {
            let claim = format!("{}-{}", obj.name().unwrap_or_default(), text(volume, "/name"));
            ("Ephemeral claim", link("PersistentVolumeClaim", &claim))
        }
        "emptyDir" => {
            let detail = match (text(source, "/medium"), scalar(source.get("sizeLimit"))) {
                ("", None) => Value::Missing,
                ("", Some(limit)) => Value::text(format!("up to {limit}")),
                (medium, None) => Value::text(medium),
                (medium, Some(limit)) => Value::text(format!("{medium}, up to {limit}")),
            };
            ("Empty dir", detail)
        }
        "hostPath" => ("Host path", Value::mono(text(source, "/path"))),
        "projected" => {
            let sources = list(source, "/sources").iter().take(limits::MAX_LIST_ITEMS).filter_map(|source| {
                let (key, detail) = source.as_object()?.iter().next()?;
                Some(match key.as_str() {
                    "configMap" => link("ConfigMap", text(detail, "/name")),
                    "secret" => link("Secret", text(detail, "/name")),
                    "serviceAccountToken" => Value::text("Service account token"),
                    "downwardAPI" => Value::text("Downward API"),
                    "clusterTrustBundle" => Value::text("Cluster trust bundle"),
                    other => Value::text(other),
                })
            });
            ("Projected", items(sources.collect()))
        }
        "downwardAPI" => ("Downward API", Value::Missing),
        "csi" => ("CSI", Value::mono(text(source, "/driver"))),
        "nfs" => ("NFS", Value::mono(format!("{}:{}", text(source, "/server"), text(source, "/path")))),
        other => (other, Value::Missing),
    };
    (ty.to_owned(), value)
}

/// One row per volume: its type, its source and where containers mount it.
fn volumes_table(
    obj: &KubeObject,
    containers: &[Container],
    related: &RelatedData,
    cx: &PageContext,
) -> Option<DataTable> {
    let volumes = list(obj.value(), "/spec/volumes");
    if volumes.is_empty() {
        return None;
    }
    let rows = volumes
        .iter()
        .map(|volume| {
            let name = text(volume, "/name");
            let (ty, source) = volume_source(volume, obj, related, cx);
            let mut mounts = Vec::new();
            for container in containers {
                for mount in list(container.spec, "/volumeMounts").iter().filter(|m| text(m, "/name") == name) {
                    let mut at = text(mount, "/mountPath").to_owned();
                    if containers.len() > 1 {
                        at = format!("{}:{at}", container.name());
                    }
                    if mount.get("readOnly").and_then(Json::as_bool) == Some(true) {
                        at.push_str(" (read-only)");
                    }
                    mounts.push(Value::mono(at));
                }
            }
            mounts.truncate(limits::MAX_LIST_ITEMS);
            vec![Value::mono(name), Value::text(ty), source, items(mounts)]
        })
        .collect();
    Some(DataTable::sized(&["Name", "Type", "Source", "Mounted at"], Some(3), rows, "No volumes"))
}

fn pod(obj: &KubeObject, related: &RelatedData, cx: &PageContext, page: &mut Page) {
    let pod = obj.value();
    let containers = containers(pod);
    pod_header(pod, &containers, page);
    if let Some(problem) = pod_problem(pod, &containers) {
        page.fill_slot("problem", SectionBody::Message(problem));
    }
    controlled_by(obj, related, cx, page);
    if !containers.is_empty() {
        page.fill_slot("containers", SectionBody::Table(containers_table(&containers)));
        page.fill_slot("resources", SectionBody::Table(resources_table(&containers)));
    }
    if let Some(volumes) = volumes_table(obj, &containers, related, cx) {
        page.fill_slot("volumes", SectionBody::Table(volumes));
    }
}

// ---------------------------------------------------------------------------------------------
// Node
// ---------------------------------------------------------------------------------------------

/// `MemoryPressure` → `Memory pressure`, `PIDPressure` → `PID pressure`.
fn sentence_case(camel: &str) -> String {
    let chars: Vec<char> = camel.chars().collect();
    let mut words: Vec<String> = Vec::new();
    for (at, c) in chars.iter().enumerate() {
        let after_lower = at > 0 && chars[at - 1].is_lowercase();
        let before_lower = chars.get(at + 1).is_some_and(|next| next.is_lowercase());
        let starts_word = c.is_uppercase() && (after_lower || (at > 0 && chars[at - 1].is_uppercase() && before_lower));
        match words.last_mut() {
            Some(word) if !starts_word => word.push(*c),
            _ => words.push(c.to_string()),
        }
    }
    let acronym = |word: &str| word.len() > 1 && word.chars().all(|c| c.is_uppercase() || c.is_ascii_digit());
    words
        .iter()
        .enumerate()
        .map(|(at, word)| if at == 0 || acronym(word) { word.clone() } else { word.to_lowercase() })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `reason: message`, whichever exist.
fn why(condition: &Json) -> String {
    match (text(condition, "/reason"), text(condition, "/message")) {
        ("", message) => message.to_owned(),
        (reason, "") => reason.to_owned(),
        (reason, message) => format!("{reason}: {message}"),
    }
}

/// The conditions of a node that say something is wrong: pressure, no network.
fn node_troubles(node: &Json) -> impl Iterator<Item = &Json> {
    list(node, "/status/conditions").iter().filter(|c| {
        text(c, "/type") != "Ready" && builtin::condition_tone(text(c, "/type"), text(c, "/status")) == Tone::Bad
    })
}

fn node_badges(node: &Json) -> Vec<Badge> {
    let mut badges = Vec::new();
    let with_reason = |badge: Badge, condition: &Json| match why(condition) {
        reason if reason.is_empty() => badge,
        reason => badge.tooltip(clip(&reason, limits::MAX_TEXT)),
    };
    if let Some(ready) = condition(node, "Ready") {
        badges.push(match text(ready, "/status") {
            "True" => Badge::new("Ready", Tone::Good),
            // `Unknown`: the kubelet stopped reporting.
            _ => with_reason(Badge::new("Not ready", Tone::Bad), ready),
        });
    }
    if node.pointer("/metadata/deletionTimestamp").is_some_and(|t| !t.is_null()) {
        badges.push(Badge::new("Terminating", Tone::Warn));
    }
    if node.pointer("/spec/unschedulable").and_then(Json::as_bool) == Some(true) {
        badges.push(
            Badge::new("Cordoned", Tone::Warn).tooltip("Scheduling is disabled: no new pods are placed on this node"),
        );
    }
    for trouble in node_troubles(node) {
        badges.push(with_reason(Badge::new(sentence_case(text(trouble, "/type")), Tone::Bad), trouble));
    }
    badges
}

fn node_problem(node: &Json) -> Option<Message> {
    if let Some(ready) = condition(node, "Ready").filter(|c| text(c, "/status") != "True") {
        let title = match text(ready, "/reason") {
            "" => "The node is not ready".to_owned(),
            reason => format!("The node is not ready: {reason}"),
        };
        return Some(message(Tone::Bad, title, text(ready, "/message")));
    }
    let trouble = node_troubles(node).next()?;
    Some(message(Tone::Bad, sentence_case(text(trouble, "/type")), &why(trouble)))
}

/// `control-plane`, `worker`: from the `node-role.kubernetes.io/<role>` labels and the older
/// `kubernetes.io/role=<role>`.
fn node_roles(obj: &KubeObject) -> Vec<&str> {
    let mut roles: Vec<&str> = obj
        .labels()
        .filter_map(|(key, value)| match key.strip_prefix("node-role.kubernetes.io/") {
            Some(role) => Some(role),
            None if key == "kubernetes.io/role" => Some(value),
            None => None,
        })
        .filter(|role| !role.is_empty())
        .collect();
    roles.sort_unstable();
    roles.dedup();
    roles
}

/// A Kubernetes quantity as a plain number (`64291740Ki` → bytes, `1500m` → 1.5).
fn quantity(text: &str) -> Option<f64> {
    crate::metrics::quantity::parse_f64(text)
}

/// Capacity and allocatable side by side; sizes in binary units, the rest as the node says.
fn capacity_table(node: &Json) -> Option<DataTable> {
    let map = |pointer: &str| node.pointer(pointer).and_then(Json::as_object);
    let (capacity, allocatable) = (map("/status/capacity"), map("/status/allocatable"));
    let mut resources: Vec<&str> =
        capacity.into_iter().chain(allocatable).flat_map(|map| map.keys().map(String::as_str)).collect();
    const ORDER: [&str; 4] = ["cpu", "memory", "pods", "ephemeral-storage"];
    let rank = |resource: &str| ORDER.iter().position(|known| *known == resource).unwrap_or(ORDER.len());
    resources.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    resources.dedup();
    if resources.is_empty() {
        return None;
    }
    let rows = resources
        .into_iter()
        .take(limits::MAX_TABLE_ROWS)
        .map(|resource| {
            let sized = matches!(resource, "memory" | "ephemeral-storage") || resource.starts_with("hugepages-");
            let amount = |map: Option<&serde_json::Map<String, Json>>| {
                let Some(raw) = scalar(map.and_then(|map| map.get(resource))) else { return Value::Missing };
                match quantity(&raw).filter(|_| sized) {
                    Some(bytes) => Value::text(format_bytes(bytes)),
                    None => Value::text(raw),
                }
            };
            let label = match resource {
                "cpu" => Value::text("CPU"),
                "memory" => Value::text("Memory"),
                "pods" => Value::text("Pods"),
                "ephemeral-storage" => Value::text("Ephemeral storage"),
                other => Value::mono(other),
            };
            vec![label, amount(capacity), amount(allocatable)]
        })
        .collect();
    Some(DataTable::sized(&["Resource", "Capacity", "Allocatable"], None, rows, "No capacity reported"))
}

/// Statuses `kubectl get pods` prints for a pod that has finished whatever else it says: the
/// phase itself, or a pod-level reason of a Failed pod.
const FINISHED_STATUSES: [&str; 7] =
    ["Completed", "Succeeded", "Failed", "Evicted", "NodeShutdown", "Terminated", "UnexpectedAdmissionError"];
/// Statuses that are the termination reason of a container. With no container ready and a pod
/// that is not being restarted these mean a Failed pod (a Job's pod with `restartPolicy:
/// Never`); a pod that is restarting shows `CrashLoopBackOff` between attempts instead.
const TERMINATED_STATUSES: [&str; 5] =
    ["Error", "OOMKilled", "ContainerStatusUnknown", "DeadlineExceeded", "ContainerCannotRun"];

/// Whether a pod row no longer takes a pod slot on its node: the kubelet counts only pods
/// that have not reached a final phase. Read from the `Status` and `Ready` cells, which is
/// all a Table row has.
fn pod_finished(pods: &RelatedSet, row: &Row) -> bool {
    let cell = |header: &str| pods.cell(row, header).map(|cell| cell_text(cell, 0).trim().to_owned());
    let Some(status) = cell("Status") else { return false };
    if FINISHED_STATUSES.contains(&status.as_str()) {
        return true;
    }
    let none_ready = cell("Ready").is_some_and(|ready| ready.starts_with("0/"));
    none_ready && (TERMINATED_STATUSES.contains(&status.as_str()) || status.starts_with("ExitCode:"))
}

/// How many of the node's pod slots are taken: pods that have not finished, of
/// `status.allocatable.pods`. Only once the pod list answered.
fn pod_slots(node: &Json, pods: &RelatedSet) -> Option<Progress> {
    let want = scalar(node.pointer("/status/allocatable/pods")).and_then(|pods| quantity(&pods))? as i64;
    if !pods.is_ready() || want <= 0 {
        return None;
    }
    let have = pods.rows.iter().filter(|row| !pod_finished(pods, row)).count() as i64;
    // A full node is not broken, but nothing more fits.
    let tone = if have >= want { Tone::Warn } else { Tone::Neutral };
    Some(Progress { label: "Pods".into(), have, want, tone })
}

fn node(obj: &KubeObject, related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let node = obj.value();
    let badges = node_badges(node);
    if !badges.is_empty() {
        page.header.badges = badges;
    }
    if let Some(problem) = node_problem(node) {
        page.fill_slot("problem", SectionBody::Message(problem));
    }
    let roles = node_roles(obj);
    if !roles.is_empty() {
        page.header.stats.insert(
            0,
            Stat {
                label: "Roles".into(),
                value: roles.join(", ").into(),
                tone: Tone::Neutral,
                section: None,
                link: None,
            },
        );
        let field = Field::new("Roles", Value::List(roles.iter().map(|role| Value::text(*role)).collect()));
        match page.section_mut("node").map(|section| &mut section.body) {
            Some(SectionBody::Fields(fields)) => fields.insert(0, field),
            _ => page.insert_after("problem", Section::new("node", "Node", SectionBody::Fields(vec![field]))),
        }
    }
    if let Some(capacity) = capacity_table(node) {
        page.fill_slot("capacity", SectionBody::Table(capacity));
    }
    if let Some(slots) = related.get("pods").and_then(|pods| pod_slots(node, pods)) {
        page.fill_slot("pod-slots", SectionBody::Progress(vec![slots]));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use super::*;
    use crate::pages::resolve_type;
    use crate::pages::testing::{Case, types};
    use crate::types::{Scope, TableQuery};

    const HEALTHY: &str = include_str!("../fixtures/pods_nodes/pod-healthy.json");
    const CRASHLOOP: &str = include_str!("../fixtures/pods_nodes/pod-crashloop.json");
    const PENDING: &str = include_str!("../fixtures/pods_nodes/pod-pending.json");
    const NODE_READY: &str = include_str!("../fixtures/pods_nodes/node-ready.json");
    const NODE_NOT_READY: &str = include_str!("../fixtures/pods_nodes/node-notready.json");

    const SERVICE_HEADERS: &[&str] = &["Name", "Type", "Cluster-IP", "Port(s)", "Selector+"];

    fn pod(patch: Json) -> Json {
        let mut pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p", "namespace": "team-search"}});
        merge(&mut pod, &patch);
        pod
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

    /// The healthy pod with everything it refers to answered.
    fn healthy() -> Case {
        Case::new(HEALTHY)
            .rows("node", &["Name", "Status", "Roles", "Version"], &[&["node-a", "Ready", "worker", "v1.33.1"]])
            .rows("owners/0", &["Name", "Desired", "Current", "Ready"], &[&["api-7f6b4d", "3", "3", "3"]])
            .rows("controller", &["Name", "Ready", "Up-to-date", "Available"], &[&["api", "2/3", "3", "2"]])
            .rows("pvcs", &["Name", "Status", "Capacity", "StorageClass"], &[&["api-data", "Bound", "10Gi", "gp3"]])
            .rows("configmaps", &["Name", "Data"], &[&["api-config", "3"], &["api-env", "2"]])
            .rows(
                "secrets",
                &["Name", "Type", "Data"],
                &[&["api-tls", "kubernetes.io/tls", "2"], &["api-credentials", "Opaque", "2"]],
            )
            .rows(
                "services",
                SERVICE_HEADERS,
                &[
                    &["api", "ClusterIP", "172.20.1.1", "80/TCP", "app.kubernetes.io/name=api"],
                    &["api-backend", "ClusterIP", "None", "8080/TCP", "app.kubernetes.io/name=api,tier=backend"],
                    &["api-canary", "ClusterIP", "172.20.1.2", "80/TCP", "app.kubernetes.io/name=api,track=canary"],
                    &["web", "LoadBalancer", "172.20.1.3", "443/TCP", "app.kubernetes.io/name=web"],
                    &["external", "ExternalName", "", "", "<none>"],
                ],
            )
    }

    fn watches(case: &Case, id: &str) -> Vec<(Scope, TableQuery)> {
        let types = types();
        let query = case.query(id);
        query.watches(resolve_type(&types, &query.target).expect("served"))
    }

    // -- Pod ---------------------------------------------------------------------------------

    #[test]
    fn a_healthy_pod() {
        let case = healthy();
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:pods_nodes/pod.yaml\nbadges: [Running good]\nstats: Containers 2/2 ready (good) -> containers · Restarts 2 (warn) -> containers · Node node-a (neutral) · IP 10.32.4.17 (neutral) · Volume claims 1/1 ready (good) -> pvcs\n"
            ),
            "{dump}"
        );
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(
            ids,
            [
                "metadata",
                "pod",
                "containers",
                "metrics",
                "resources",
                "volumes",
                "pvcs",
                "configmaps",
                "secrets",
                "services",
                "scheduling",
                "tolerations",
                "conditions"
            ]
        );
        // The Deployment behind the ReplicaSet leads the chain, each with its live status.
        assert_eq!(
            case.section("pod"),
            "== pod: Pod (fields)\n  Controlled by: ->Deployment/api (warn), ->ReplicaSet/api-7f6b4d (good)\n  Phase: [Running good]\n  Node: ->node-a (good)\n  Pod IPs: 10.32.4.17, fd00::17\n  Host IP: `10.16.0.4`\n  Started: @1749542403\n  QoS class: Burstable\n  Service account: ->api\n  Restart policy: Always\n  Termination grace period: 30s\n  Image pull secrets: ->regcred (warn)\n  DNS policy: ClusterFirst\n"
        );
        assert_eq!(
            case.section("containers"),
            "== containers: Containers (table)\n  | Name | Image* | State | Ready | Restarts | Started | Last termination | Ended |\n  | `migrate`, [init neutral] | `registry.example.com/api-migrate:2.4.1` | [Terminated: Completed neutral] | Yes | 0 | - | - | - |\n  | `envoy`, [sidecar neutral] | `envoyproxy/envoy:v1.31` | [Running good] | Yes | 0 | @1749542419 | - | - |\n  | `api` | `registry.example.com/api:2.4.1` | [Running good] | Yes | [2 warn] | @1749697830 | OOMKilled · exit 137 | @1749697828 |\n"
        );
        assert_eq!(
            case.section("resources"),
            "== resources: Resources and probes (table)\n  | Name | Ports | CPU request | CPU limit | Memory request | Memory limit | Probes* |\n  | `migrate`, [init neutral] | - | - | - | - | - | - |\n  | `envoy`, [sidecar neutral] | 15001 | 50m | - | 64Mi | - | - |\n  | `api` | 8080 (http), 5353/UDP (dns) | 250m | 1 | 256Mi | 512Mi | Liveness: HTTP :8080/healthz every 10s, Readiness: HTTPS :http/ready every 5s, Startup: exec cat /tmp/started |\n"
        );
        // Sources link to what they are, with the status of what was looked up.
        assert_eq!(
            case.section("volumes"),
            "== volumes: Volumes (table)\n  | Name | Type | Source | Mounted at* |\n  | `config` | Config map | ->api-config (neutral) | `api:/etc/api (read-only)` |\n  | `tls` | Secret | ->api-tls (neutral) | - |\n  | `data` | Volume claim | ->api-data (good) | `api:/var/lib/api` |\n  | `cache` | Empty dir | Memory, up to 1Gi | `api:/cache` |\n  | `kube-api-access-7xk2p` | Projected | Service account token, ->kube-root-ca.crt, Downward API | `api:/var/run/secrets/kubernetes.io/serviceaccount (read-only)` |\n"
        );
        assert_eq!(
            case.section("pvcs"),
            "== pvcs: Volume claims (related) [1/1 ready good]\n  (ready) 1/1 ready good\n  [Bound good] api-data  Bound | 10Gi | gp3\n"
        );
        // The pull secret does not exist: it is the first thing listed.
        let secrets = case.section("secrets");
        assert!(secrets.starts_with("== secrets: Secrets (related)"), "{secrets}");
        assert!(secrets.contains("\n  [Not found warn] regcred  "), "{secrets}");
        assert!(secrets.contains("api-credentials  Opaque | 2\n"), "{secrets}");
        // Of the five Services of the namespace, two select this pod's labels.
        assert_eq!(
            case.section("services"),
            "== services: Services selecting this pod (related) [2 neutral]\n  (ready) 2 neutral\n  [ neutral] api  ClusterIP | 172.20.1.1 | 80/TCP\n  [ neutral] api-backend  ClusterIP | None | 8080/TCP\n"
        );
        assert_eq!(
            case.section("scheduling"),
            "== scheduling: Scheduling (fields)\n  Scheduler: default-scheduler\n  Priority class: ->high (unresolved)\n  Priority: 1000\n  Node selector: kubernetes.io/arch=amd64\n"
        );
        assert_eq!(
            case.section("tolerations"),
            "== tolerations: Tolerations (table) collapsed\n  | Key | Operator | Value | Effect | For |\n  | `node.kubernetes.io/not-ready` | Exists | - | NoExecute | 5m |\n  | `dedicated` | Equal | search | NoSchedule | - |\n  | `(any)` | Exists | - | (any) | - |\n"
        );
    }

    #[test]
    fn the_queries_of_a_pod() {
        let case = Case::new(HEALTHY);
        let mut ids: Vec<String> = case.queries().iter().map(|q| q.id.to_string()).collect();
        ids.sort();
        assert_eq!(ids, ["configmaps", "controller", "node", "owners/0", "pvcs", "secrets", "services"]);
        let names = |id: &str| -> Vec<String> {
            case.query(id).select.names.iter().map(|name| name.name.to_string()).collect()
        };
        // Volumes, projected sources, `envFrom`, `env` and pull secrets; never the root CA.
        assert_eq!(names("configmaps"), ["api-config", "api-env"]);
        assert_eq!(names("secrets"), ["api-tls", "api-credentials", "regcred"]);
        assert_eq!(names("pvcs"), ["api-data"]);
        assert_eq!(names("controller"), ["api"]);
        assert_eq!(case.query("controller").target, TypeRef::new("apps", "Deployment"));
        // The node is cluster-scoped; the Services are one plain list of the pod's namespace.
        let by_name =
            |name: &str| TableQuery { field_selector: Some(format!("metadata.name={name}")), ..TableQuery::default() };
        assert_eq!(watches(&case, "node"), [(Scope::All, by_name("node-a"))]);
        assert_eq!(watches(&case, "services"), [(Scope::Namespace("team-search".into()), TableQuery::default())]);
        // Thirteen watches at most, whatever the pod mounts: 5 + 5 by name, 8 claims, 6 others.
        let total: usize = case.queries().iter().map(|q| q.select.names.len().max(1)).sum();
        assert_eq!(total, 10);
    }

    #[test]
    fn references_are_capped_and_env_only_references_are_found() {
        let env = |n: usize| json!({"name": format!("V{n}"), "valueFrom": {"secretKeyRef": {"name": format!("s{n}"), "key": "k"}}});
        let case = Case::of(pod(json!({"spec": {"containers": [{
            "name": "app", "image": "app:1",
            "env": (0..9).map(env).collect::<Vec<_>>(),
            "envFrom": [{"configMapRef": {"name": "settings"}}, {"configMapRef": {"name": "settings"}}],
        }]}})));
        let secrets = case.query("secrets");
        assert_eq!((secrets.select.names.len(), secrets.dropped_names, secrets.problem.clone()), (MAX_REFS, 4, None));
        let configmaps = case.query("configmaps");
        assert_eq!((configmaps.select.names.len(), configmaps.problem.clone()), (1, None));
        // Nothing referenced: nothing is looked up, and the sections are not shown.
        let bare = Case::of(pod(json!({"spec": {"containers": [{"name": "app", "image": "app:1"}]}})));
        assert_eq!(bare.query("secrets").problem.as_deref(), Some(NOTHING_REFERENCED));
        assert_eq!(bare.query("node").problem.as_deref(), Some(NOTHING_REFERENCED));
        assert!(bare.queries().iter().all(|q| &*q.id != "controller"));
        assert_eq!((bare.section("secrets"), bare.section("configmaps"), bare.section("pvcs")), Default::default());
    }

    #[test]
    fn the_controller_behind_the_owner() {
        let owned = |api_version: &str, kind: &str, name: &str, labels: Json| {
            let pod = pod(json!({"metadata": {"labels": labels, "ownerReferences": [
                {"apiVersion": api_version, "kind": kind, "name": name, "uid": "u", "controller": true}]}}));
            inferred_controller(&KubeObject::new(pod)).map(|(target, name)| (target.kind.to_string(), name))
        };
        let hash = json!({"pod-template-hash": "7f6b4d"});
        assert_eq!(
            owned("apps/v1", "ReplicaSet", "api-7f6b4d", hash.clone()),
            Some(("Deployment".into(), "api".into()))
        );
        // A bare ReplicaSet, or one whose name does not end in the hash, has nothing above it.
        assert_eq!(owned("apps/v1", "ReplicaSet", "api-7f6b4d", json!({})), None);
        assert_eq!(owned("apps/v1", "ReplicaSet", "standalone", hash.clone()), None);
        assert_eq!(owned("apps/v1", "ReplicaSet", "-7f6b4d", hash.clone()), None);
        assert_eq!(owned("example.com/v1", "ReplicaSet", "api-7f6b4d", hash), None);
        assert_eq!(owned("batch/v1", "Job", "backup-29166660", json!({})), Some(("CronJob".into(), "backup".into())));
        assert_eq!(owned("batch/v1", "Job", "db-migrate", json!({})), None);
        assert_eq!(owned("apps/v1", "StatefulSet", "db", json!({})), None);

        // The guess is shown only when an object of that name exists.
        let job_pod = pod(json!({"metadata": {"ownerReferences": [
            {"apiVersion": "batch/v1", "kind": "Job", "name": "backup-29166660", "uid": "uid-backup-29166660", "controller": true}]},
            "status": {"phase": "Succeeded"}}));
        let job = &["Name", "Status", "Completions"];
        let found = Case::of(job_pod.clone()).rows("owners/0", job, &[&["backup-29166660", "Complete", "1/1"]]).rows(
            "controller",
            &["Name", "Schedule", "Suspend"],
            &[&["backup", "0 * * * *", "False"]],
        );
        assert!(
            found.section("pod").contains("  Controlled by: ->CronJob/backup (good), ->Job/backup-29166660 (good)\n"),
            "{}",
            found.section("pod")
        );
        let missing = Case::of(job_pod).rows("owners/0", job, &[&["backup-29166660", "Complete", "1/1"]]);
        assert!(
            missing.section("pod").contains("  Controlled by: ->Job/backup-29166660 (good)\n"),
            "{}",
            missing.section("pod")
        );
    }

    #[test]
    fn a_crash_looping_pod() {
        let case = Case::new(CRASHLOOP)
            .rows("node", &["Name", "Status"], &[&["node-b", "Ready,SchedulingDisabled"]])
            .rows("owners/0", &["Name", "Ready"], &[&["indexer", "0/1"]])
            .rows("pvcs", &["Name", "Status", "Capacity", "StorageClass"], &[&["data-indexer-0", "Pending", "", "gp3"]])
            .rows("services", SERVICE_HEADERS, &[&["web", "ClusterIP", "172.20.1.3", "80/TCP", "app=web"]]);
        let dump = case.dump();
        assert!(
            dump.contains(
                "badges: [CrashLoopBackOff bad]\nstats: Containers 1/2 ready (warn) -> containers · Restarts 41 (warn) -> containers · Node node-b (neutral) · IP 10.32.9.2 (neutral) · Volume claims 0/1 ready (warn) -> pvcs\n"
            ),
            "{dump}"
        );
        assert_eq!(
            case.section("problem"),
            "== problem: Problem (message)\n  bad: Container indexer cannot start: CrashLoopBackOff\n  back-off 5m0s restarting failed container=indexer pod=indexer-0_team-search(uid-indexer-0). Last exit: Error · exit 1\n"
        );
        assert_eq!(
            case.section("containers"),
            "== containers: Containers (table)\n  | Name | Image* | State | Ready | Restarts | Started | Last termination | Ended |\n  | `indexer` | `registry.example.com/indexer:9.0.0` | [Waiting: CrashLoopBackOff bad] | No | [41 warn] | - | Error · exit 1 | @1749999669 |\n  | `metrics` | `prom/statsd-exporter:v0.26.0` | [Running good] | Yes | 0 | @1749895209 | - | - |\n"
        );
        // The kubelet's message is the tooltip of the state.
        let page = case.page();
        let SectionBody::Table(table) = &page.section("containers").expect("containers").body else {
            panic!("a table")
        };
        let Value::Badge(state) = &table.rows[0][2] else { panic!("a badge") };
        assert!(state.tooltip.as_deref().is_some_and(|tip| tip.starts_with("back-off 5m0s")), "{state:?}");
        let pod = case.section("pod");
        assert!(pod.contains("  Controlled by: ->StatefulSet/indexer (warn)\n"), "{pod}");
        assert!(pod.contains("  Node: ->node-b (warn)\n  Pod IP: `10.32.9.2`\n"), "{pod}");
        assert!(case.section("volumes").contains("| Volume claim | ->data-indexer-0 (warn) | `indexer:/data` |"));
        // No Service selects it: the section is not there.
        assert_eq!(case.section("services"), "");
        // A problem ticks: the newest time on the page is the last exit.
        assert_eq!(page.youngest, Some(1_749_999_669));
    }

    #[test]
    fn a_pending_pod_and_an_empty_one() {
        let case = Case::new(PENDING);
        let dump = case.dump();
        assert!(dump.contains("badges: [Pending warn]\nstats: Containers 0/1 ready (warn) -> containers\n"), "{dump}");
        assert_eq!(
            case.section("problem"),
            "== problem: Problem (message)\n  warn: Not scheduled: Unschedulable\n  0/12 nodes are available: 12 Insufficient cpu. preemption: 0/12 nodes are available: 12 No preemption victims found for incoming pod.\n"
        );
        assert_eq!(case.section("pod"), "== pod: Pod (fields)\n  Phase: [Pending warn]\n  QoS class: Burstable\n");
        assert_eq!(
            case.section("containers"),
            "== containers: Containers (table)\n  | Name | Image* | State | Ready | Restarts | Started | Last termination | Ended |\n  | `import` | `registry.example.com/import:1.0.0` | [Not started neutral] | - | 0 | - | - | - |\n"
        );
        assert_eq!(case.query("node").problem.as_deref(), Some(NOTHING_REFERENCED));
        let ids: Vec<String> = case.page().sections.iter().map(|s| s.id.to_string()).collect();
        assert_eq!(ids, ["metadata", "problem", "pod", "containers", "metrics", "resources", "conditions"]);

        // Nothing at all, and things of the wrong type: no panic, nothing shown.
        let empty = Case::of(json!({"apiVersion": "v1", "kind": "Pod"}));
        assert_eq!(empty.dump(), "source: builtin:pods_nodes/pod.yaml\nbadges: \nstats: \n");
        let odd = Case::of(pod(json!({
            "spec": {"containers": "none", "initContainers": [7, {"name": "x"}], "volumes": [{"name": "v"}, 3, {}], "tolerations": {}},
            "status": {"conditions": {}, "containerStatuses": [null, {"name": "x", "state": []}], "phase": 3}
        })));
        let page = odd.page();
        assert_eq!(page.header.badges.iter().map(|b| &*b.text).collect::<Vec<_>>(), ["Unknown"]);
        assert!(odd.section("volumes").contains("| `v` | Unknown | - | - |"), "{}", odd.dump());
    }

    #[test]
    fn pod_statuses_follow_kubectl() {
        let status = |patch: Json| {
            let pod = pod(patch);
            let status = pod_status(&pod);
            let tone = pod_status_tone(&status);
            (status, tone)
        };
        let is = |patch: Json, text: &str, tone: Tone| assert_eq!(status(patch), (text.to_owned(), tone), "{text}");
        let running = json!({"running": {"startedAt": "2025-06-15T00:00:00Z"}});
        is(json!({}), "Unknown", Tone::Warn);
        is(json!({"status": {"phase": "Running"}}), "Running", Tone::Good);
        is(json!({"status": {"phase": "Failed", "reason": "Evicted"}}), "Evicted", Tone::Bad);
        is(
            json!({"status": {"phase": "Pending", "conditions": [{"type": "PodScheduled", "status": "False", "reason": "SchedulingGated"}]}}),
            "SchedulingGated",
            Tone::Warn,
        );
        // Init containers: progress, a failure, a sidecar that started.
        let init = |statuses: Json| {
            json!({
                "spec": {"initContainers": [{"name": "a"}, {"name": "b", "restartPolicy": "Always"}, {"name": "c"}]},
                "status": {"phase": "Pending", "initContainerStatuses": statuses,
                           "containerStatuses": [{"name": "app", "state": {"waiting": {"reason": "PodInitializing"}}}]}
            })
        };
        let done = json!({"name": "a", "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}});
        let sidecar = json!({"name": "b", "started": true, "state": running});
        is(init(json!([done, sidecar, {"name": "c", "state": {"running": {}}}])), "Init:2/3", Tone::Warn);
        is(
            init(json!([{"name": "a", "state": {"waiting": {"reason": "CrashLoopBackOff"}}}])),
            "Init:CrashLoopBackOff",
            Tone::Bad,
        );
        is(init(json!([{"name": "a", "state": {"terminated": {"exitCode": 2}}}])), "Init:ExitCode:2", Tone::Bad);
        is(
            init(json!([{"name": "a", "state": {"terminated": {"exitCode": 0, "signal": 9}}}])),
            "PodInitializing",
            Tone::Warn,
        );
        // Containers: the first waiting or terminated one names the status.
        let main = |phase: &str, statuses: Json| json!({"status": {"phase": phase, "containerStatuses": statuses}});
        is(
            main(
                "Running",
                json!([{"name": "a", "state": {"waiting": {"reason": "ImagePullBackOff"}}}, {"name": "b", "ready": true, "state": running}]),
            ),
            "ImagePullBackOff",
            Tone::Bad,
        );
        is(
            main("Succeeded", json!([{"name": "a", "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}}])),
            "Completed",
            Tone::Good,
        );
        is(
            main("Failed", json!([{"name": "a", "state": {"terminated": {"exitCode": 137, "reason": "OOMKilled"}}}])),
            "OOMKilled",
            Tone::Bad,
        );
        is(main("Failed", json!([{"name": "a", "state": {"terminated": {"exitCode": 3}}}])), "ExitCode:3", Tone::Bad);
        is(main("Failed", json!([{"name": "a", "state": {"terminated": {"signal": 15}}}])), "Signal:15", Tone::Bad);
        // One container is done, another still serves.
        let mixed = json!([{"name": "a", "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}}, {"name": "b", "ready": true, "state": running}]);
        is(main("Running", mixed.clone()), "NotReady", Tone::Bad);
        let mut ready = main("Running", mixed);
        merge(&mut ready, &json!({"status": {"conditions": [{"type": "Ready", "status": "True"}]}}));
        is(ready, "Running", Tone::Good);
        // Being deleted wins, except for a pod that already finished.
        let deleting = |phase: &str, reason: Json| json!({"metadata": {"deletionTimestamp": "2025-06-15T15:00:00Z"}, "status": {"phase": phase, "reason": reason}});
        is(deleting("Running", Json::Null), "Terminating", Tone::Warn);
        is(deleting("Succeeded", Json::Null), "Succeeded", Tone::Good);
        is(deleting("Running", json!("NodeLost")), "Unknown", Tone::Warn);

        // In the header: running but not ready says so, with the reason as tooltip.
        let page = Case::new(CRASHLOOP).page();
        assert_eq!(page.header.badges, [Badge::new("CrashLoopBackOff", Tone::Bad)]);
        let unready = pod(json!({"spec": {"containers": [{"name": "a"}]}, "status": {"phase": "Running",
            "conditions": [{"type": "Ready", "status": "False", "message": "containers with unready status: [a]"}],
            "containerStatuses": [{"name": "a", "ready": false, "state": {"running": {}}}]}}));
        assert_eq!(
            Case::of(unready).page().header.badges,
            [
                Badge::new("Running", Tone::Good),
                Badge::new("Not ready", Tone::Warn).tooltip("containers with unready status: [a]")
            ]
        );
    }

    #[test]
    fn pod_problems_most_fundamental_first() {
        let problem = |patch: Json| {
            let pod = pod(patch);
            pod_problem(&pod, &containers(&pod)).map(|m| (m.tone, m.title.to_string(), m.detail.map(|d| d.to_string())))
        };
        assert_eq!(problem(json!({"status": {"phase": "Running"}})), None);
        assert_eq!(
            problem(
                json!({"status": {"phase": "Failed", "reason": "Evicted", "message": "The node was low on resource: memory."}})
            ),
            Some((Tone::Bad, "Evicted".into(), Some("The node was low on resource: memory.".into())))
        );
        let spec = json!({"initContainers": [{"name": "init"}], "containers": [{"name": "app"}]});
        // An init container that failed comes before the main container that waits for it.
        assert_eq!(
            problem(json!({"spec": spec, "status": {"phase": "Pending",
                "initContainerStatuses": [{"name": "init", "state": {"terminated": {"exitCode": 2, "reason": "Error", "message": "boom"}}}],
                "containerStatuses": [{"name": "app", "state": {"waiting": {"reason": "PodInitializing"}}}]}})),
            Some((Tone::Bad, "Container init failed: Error · exit 2".into(), Some("boom".into())))
        );
        assert_eq!(
            problem(json!({"spec": spec, "status": {"phase": "Pending",
                "containerStatuses": [{"name": "app", "state": {"waiting": {"reason": "ErrImagePull", "message": "manifest unknown"}}}]}})),
            Some((Tone::Bad, "Container app cannot start: ErrImagePull".into(), Some("manifest unknown".into())))
        );
        // Starting up is not a problem, and neither is a job that ran to completion.
        assert_eq!(
            problem(json!({"spec": spec, "status": {"phase": "Pending",
                "containerStatuses": [{"name": "app", "state": {"waiting": {"reason": "ContainerCreating"}}}]}})),
            None
        );
        assert_eq!(
            problem(json!({"spec": spec, "status": {"phase": "Succeeded",
                "containerStatuses": [{"name": "app", "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}}]}})),
            None
        );
    }

    #[test]
    fn service_selectors_match_all_of_their_labels() {
        // The fixture's pod is labelled app.kubernetes.io/name=api, tier=backend (and a
        // template hash): a Service selects it when every requirement of its selector is among
        // those labels.
        let headers = &["Name", "Type", "Selector"];
        let kept = |selector: &str| {
            let case = Case::new(HEALTHY).rows("services", headers, &[&["svc", "ClusterIP", selector]]);
            case.section("services").contains("svc")
        };
        assert!(kept("tier=backend"));
        assert!(kept(" app.kubernetes.io/name=api, tier=backend "));
        assert!(!kept("tier=backend,track=canary"));
        assert!(!kept("tier=web"));
        assert!(!kept("<none>") && !kept("") && !kept("tier"));

        // Lists that did not answer keep the framework's line; a table without the Selector
        // column (it is a wide column) claims nothing.
        let forbidden = Case::new(HEALTHY).state("services", crate::pages::SetState::Forbidden("no".into()));
        assert!(forbidden.section("services").contains("(forbidden: no)"), "{}", forbidden.section("services"));
        let narrow = Case::new(HEALTHY).rows("services", &["Name", "Type"], &[&["api", "ClusterIP"]]);
        assert_eq!(narrow.section("services"), "");
        // While the list loads nobody knows whether any Service selects the pod: a section
        // that may well turn out empty is not announced.
        let loading = Case::new(HEALTHY).loading();
        assert_eq!(loading.section("services"), "");
    }

    // -- Node --------------------------------------------------------------------------------

    const NODE_POD_HEADERS: &[&str] = &["Name", "Ready", "Status", "Restarts"];

    #[test]
    fn finished_pods_hold_no_pod_slot() {
        // Failed pods print their reason, not "Failed": a Job's pod that exited non-zero is
        // `Error` with nothing ready, an OOM-killed one `OOMKilled`, a pod of a node that shut
        // down `NodeShutdown`. None of them counts against the node's pod capacity. A pod whose
        // container was OOM-killed and is being restarted still has a slot.
        let case = Case::new(NODE_READY).rows(
            "pods",
            NODE_POD_HEADERS,
            &[
                &["api-1", "2/2", "Running", "0"],
                &["job-a", "0/1", "Error", "0"],
                &["job-b", "0/1", "OOMKilled", "0"],
                &["job-c", "0/2", "ContainerStatusUnknown", "0"],
                &["job-d", "0/1", "DeadlineExceeded", "0"],
                &["job-e", "0/1", "ExitCode:3", "0"],
                &["drained", "0/1", "NodeShutdown", "0"],
                &["old", "0/1", "Terminated", "0"],
                &["evicted", "0/1", "Evicted", "0"],
                &["done", "0/1", "Completed", "0"],
                &["sidecar-oom", "1/2", "OOMKilled", "4"],
                &["starting", "0/1", "ContainerCreating", "0"],
                &["looping", "0/1", "CrashLoopBackOff", "12"],
            ],
        );
        assert_eq!(case.section("pod-slots"), "== pod-slots: Pod slots (progress)\n  Pods 4/58 neutral\n");
    }

    #[test]
    fn a_ready_node_with_its_pods() {
        let case = Case::new(NODE_READY).rows(
            "pods",
            NODE_POD_HEADERS,
            &[
                &["api-1", "2/2", "Running", "0"],
                &["indexer-0", "1/2", "CrashLoopBackOff", "41"],
                &["backup-29166660-x", "0/1", "Completed", "0"],
                &["kube-proxy-abc", "1/1", "Running", "3"],
            ],
        );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:pods_nodes/node.yaml\nbadges: [Ready good]\nstats: Roles search, worker (neutral) · Version v1.33.1 (neutral) · Instance type r6g.2xlarge (neutral) · Zone us-west-2a (neutral) · Pods 3/4 ready (bad) -> pods\n"
            ),
            "{dump}"
        );
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(
            ids,
            [
                "metadata",
                "node",
                "capacity",
                "metrics",
                "pod-slots",
                "taints",
                "conditions",
                "pods",
                "addresses",
                "system"
            ]
        );
        assert_eq!(
            case.section("node"),
            "== node: Node (fields)\n  Roles: search, worker\n  Internal IP: `10.16.0.4`\n  Instance type: r6g.2xlarge\n  Zone: us-west-2a\n  Region: us-west-2\n  Provider ID: `aws:///us-west-2a/i-0123456789abcdef0`\n  Pod CIDRs: 10.32.4.0/24\n  Attached volumes: 1\n  Images cached: 2\n"
        );
        assert_eq!(
            case.section("capacity"),
            "== capacity: Capacity (table)\n  | Resource | Capacity | Allocatable |\n  | CPU | 8 | 7910m |\n  | Memory | 61.3 GiB | 60.3 GiB |\n  | Pods | 58 | 58 |\n  | Ephemeral storage | 100.0 GiB | 89.0 GiB |\n  | `hugepages-2Mi` | 0 B | 0 B |\n  | `nvidia.com/gpu` | 1 | 1 |\n"
        );
        // The finished job pod holds no slot.
        assert_eq!(case.section("pod-slots"), "== pod-slots: Pod slots (progress)\n  Pods 3/58 neutral\n");
        assert_eq!(
            case.section("taints"),
            "== taints: Taints (table)\n  | Key | Value | Effect | Added |\n  | `dedicated` | search | [NoSchedule neutral] | - |\n"
        );
        // Problems first, each pod with its namespace.
        assert_eq!(
            case.section("pods"),
            "== pods: Pods (related) [3/4 ready bad]\n  (ready) 3/4 ready bad\n  [CrashLoopBackOff bad] indexer-0  team-search | 1/2 | CrashLoopBackOff | 41\n  [Running good] api-1  team-search | 2/2 | Running | 0\n  [Completed good] backup-29166660-x  team-search | 0/1 | Completed | 0\n  [Running good] kube-proxy-abc  team-search | 1/1 | Running | 3\n  open: Pods of node/ip-10-16-0-4.us-west-2.compute.internal\n"
        );
        let Some(pods) = page.related("pods") else { panic!("a related section") };
        assert_eq!(
            pods.columns.iter().map(|c| &*c.title).collect::<Vec<_>>(),
            ["Namespace", "Ready", "Status", "Restarts"]
        );
        assert_eq!(
            case.section("system"),
            "== system: System (fields)\n  Kubelet: `v1.33.1`\n  Container runtime: `containerd://2.1.4+bottlerocket`\n  OS image: Bottlerocket OS 1.42.0 (aws-k8s-1.33)\n  Kernel: `6.12.37`\n  Operating system: linux\n  Architecture: arm64\n  Kube-proxy: `v1.33.1`\n  Kubelet port: 10250\n"
        );
    }

    #[test]
    fn the_pods_of_a_node_are_one_narrow_watch() {
        let case = Case::new(NODE_READY);
        let ids: Vec<String> = case.queries().iter().map(|q| q.id.to_string()).collect();
        assert_eq!(ids, ["pods"]);
        // Cluster-wide, but the server only answers with the pods bound to this node.
        assert_eq!(
            watches(&case, "pods"),
            [(
                Scope::All,
                TableQuery {
                    field_selector: Some("spec.nodeName=ip-10-16-0-4.us-west-2.compute.internal".into()),
                    ..TableQuery::default()
                }
            )]
        );
        assert_eq!(case.query("pods").limit, 100);
        // While the list loads there is no roll-up and no slot count to mislead.
        let loading = Case::new(NODE_READY).loading();
        assert_eq!(loading.section("pod-slots"), "");
        assert!(!loading.dump().contains("Pods 0"), "{}", loading.dump());
        // A node without a name asks for nothing rather than for every pod of the cluster.
        let nameless = Case::of(json!({"apiVersion": "v1", "kind": "Node"}));
        assert!(nameless.query("pods").problem.is_some());
        assert!(watches(&nameless, "pods").is_empty());
    }

    #[test]
    fn a_node_that_is_not_ready() {
        let case = Case::new(NODE_NOT_READY).rows(
            "pods",
            NODE_POD_HEADERS,
            &[&["a", "1/1", "Running", "0"], &["b", "1/1", "Running", "0"], &["c (deleting)", "1/1", "Running", "0"]],
        );
        let dump = case.dump();
        assert!(
            dump.contains(
                "badges: [Not ready bad] [Cordoned warn] [Disk pressure bad]\nstats: Roles control-plane, master (neutral) · Version v1.33.1 (neutral) · Pods 2/3 ready (warn) -> pods\n"
            ),
            "{dump}"
        );
        let page = case.page();
        assert_eq!(
            page.header.badges[0].tooltip.as_deref(),
            Some("NodeStatusUnknown: Kubelet stopped posting node status.")
        );
        assert_eq!(
            case.section("problem"),
            "== problem: Problem (message)\n  bad: The node is not ready: NodeStatusUnknown\n  Kubelet stopped posting node status.\n"
        );
        assert_eq!(
            case.section("node"),
            "== node: Node (fields)\n  Roles: control-plane, master\n  Scheduling disabled: [Yes warn]\n  Internal IP: `10.16.0.5`\n  External IP: `54.1.2.3`\n  Pod CIDR: `10.32.5.0/24`\n"
        );
        // Every slot is taken.
        assert_eq!(case.section("pod-slots"), "== pod-slots: Pod slots (progress)\n  Pods 3/3 warn\n");
        assert_eq!(
            case.section("taints"),
            "== taints: Taints (table)\n  | Key | Value | Effect | Added |\n  | `node.kubernetes.io/unreachable` | - | [NoSchedule neutral] | @1749999000 |\n  | `node.kubernetes.io/unreachable` | - | [NoExecute warn] | @1749999005 |\n  | `node.kubernetes.io/unschedulable` | - | [NoSchedule neutral] | @1749998400 |\n"
        );
        let conditions = case.section("conditions");
        assert!(
            conditions.contains("  DiskPressure [True bad] KubeletHasDiskPressure kubelet has disk pressure\n"),
            "{conditions}"
        );

        // Ready, but under pressure: the pressure is the problem.
        let mut pressured: Json = serde_json::from_str(NODE_READY).expect("json");
        merge(
            &mut pressured,
            &json!({"status": {"conditions": [
            {"type": "PIDPressure", "status": "True", "reason": "KubeletHasInsufficientPID", "message": "too many"},
            {"type": "Ready", "status": "True"}]}}),
        );
        let case = Case::of(pressured);
        assert!(case.dump().contains("badges: [Ready good] [PID pressure bad]\n"), "{}", case.dump());
        assert_eq!(
            case.section("problem"),
            "== problem: Problem (message)\n  bad: PID pressure\n  KubeletHasInsufficientPID: too many\n"
        );
    }

    #[test]
    fn a_minimal_node() {
        let empty = Case::of(json!({"apiVersion": "v1", "kind": "Node"}));
        let dump = empty.dump();
        assert!(
            dump.starts_with(
                "source: builtin:pods_nodes/node.yaml\nbadges: \nstats: \n== pods: Pods (related)\n  (unavailable: "
            ),
            "{dump}"
        );
        // Just registered: a name, nothing reported yet, fields of the wrong type.
        let fresh = Case::of(json!({
            "apiVersion": "v1", "kind": "Node", "metadata": {"name": "new", "labels": {"kubernetes.io/role": ""}},
            "spec": {"taints": "none", "unschedulable": "yes"},
            "status": {"capacity": [], "allocatable": {"pods": "many", "memory": 1024}, "conditions": [3, {"type": "Ready"}], "addresses": {}}
        }));
        let page = fresh.page();
        assert_eq!(page.header.badges, [Badge::new("Not ready", Tone::Bad)]);
        assert_eq!(
            fresh.section("capacity"),
            "== capacity: Capacity (table)\n  | Resource | Capacity | Allocatable |\n  | Memory | - | 1.0 KiB |\n  | Pods | - | many |\n"
        );
        assert_eq!(fresh.section("pod-slots"), "");
        assert_eq!(fresh.section("node"), "== node: Node (fields)\n  Scheduling disabled: [yes neutral]\n");
    }

    #[test]
    fn quantities_and_condition_names() {
        assert_eq!(quantity("64291740Ki"), Some(64_291_740.0 * 1024.0));
        assert_eq!(quantity("32Gi"), Some(32.0 * 1024.0 * 1024.0 * 1024.0));
        assert_eq!(quantity("7910m"), Some(7.91));
        assert_eq!(quantity("95551679124"), Some(95_551_679_124.0));
        assert_eq!(quantity("1.5G"), Some(1.5e9));
        assert_eq!(quantity(" 110 "), Some(110.0));
        assert_eq!((quantity("many"), quantity(""), quantity("5Xi")), (None, None, None));
        for (camel, words) in [
            ("MemoryPressure", "Memory pressure"),
            ("PIDPressure", "PID pressure"),
            ("NetworkUnavailable", "Network unavailable"),
            ("KernelDeadlock", "Kernel deadlock"),
            ("Ready", "Ready"),
            ("", ""),
        ] {
            assert_eq!(sentence_case(camel), words);
        }
    }
}
