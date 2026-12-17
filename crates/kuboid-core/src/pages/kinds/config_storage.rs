//! Pages for: ConfigMap, Secret, PersistentVolumeClaim, PersistentVolume, StorageClass,
//! HorizontalPodAutoscaler, PodDisruptionBudget, Namespace, ServiceAccount.
//!
//! Definitions live in `config_storage/*.yaml`, fixtures in `../fixtures/config_storage/*.json`.
//! PodDisruptionBudget, Namespace, ServiceAccount and PersistentVolume are plain YAML; the
//! others add a hook for what the format cannot say:
//!
//! | Kind | Hook |
//! |---|---|
//! | ConfigMap, Secret | the Keys table (the format iterates arrays, not map entries) |
//! | PersistentVolumeClaim | the pod a StatefulSet would give the claim; why it is not bound |
//! | StorageClass | the Default badge (an annotation holding `"true"` or `"false"`) |
//! | HorizontalPodAutoscaler | status badges, the target link, metrics against their targets |

use serde_json::Value as Json;

use crate::object::KubeObject;
use crate::pages::registry::Builtin;
use crate::pages::template::{clip, format_bytes};
use crate::pages::{
    Badge, DataTable, Message, NameRef, Page, PageContext, RelatedData, RelatedQuery, SectionBody, SetState, Stat,
    Tone, Value, builtin,
};
use crate::types::Cell;

pub(super) fn pages() -> Vec<Builtin> {
    vec![
        Builtin::yaml("config_storage/configmap.yaml", include_str!("config_storage/configmap.yaml")).extend(configmap),
        Builtin::yaml("config_storage/secret.yaml", include_str!("config_storage/secret.yaml")).extend(secret),
        Builtin::yaml(
            "config_storage/persistentvolumeclaim.yaml",
            include_str!("config_storage/persistentvolumeclaim.yaml"),
        )
        .queries(claim_queries)
        .extend(claim),
        Builtin::yaml("config_storage/persistentvolume.yaml", include_str!("config_storage/persistentvolume.yaml")),
        Builtin::yaml("config_storage/storageclass.yaml", include_str!("config_storage/storageclass.yaml")),
        Builtin::yaml(
            "config_storage/horizontalpodautoscaler.yaml",
            include_str!("config_storage/horizontalpodautoscaler.yaml"),
        )
        .extend(autoscaler),
        Builtin::yaml(
            "config_storage/poddisruptionbudget.yaml",
            include_str!("config_storage/poddisruptionbudget.yaml"),
        ),
        Builtin::yaml("config_storage/namespace.yaml", include_str!("config_storage/namespace.yaml")),
        Builtin::yaml("config_storage/serviceaccount.yaml", include_str!("config_storage/serviceaccount.yaml")),
    ]
}

/// The entries of the map at `pointer`, sorted by key (as `kubectl describe` lists them).
fn entries<'a>(value: &'a Json, pointer: &str) -> Vec<(&'a str, &'a Json)> {
    let mut entries: Vec<(&str, &Json)> = value
        .pointer(pointer)
        .and_then(Json::as_object)
        .map(|map| map.iter().map(|(key, value)| (key.as_str(), value)).collect())
        .unwrap_or_default();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries
}

fn size(bytes: usize) -> Value {
    Value::text(format_bytes(bytes as f64))
}

fn keys_stats(page: &mut Page, keys: usize, bytes: usize, size_tone: Tone) {
    let stat = |label: &str, value: String, tone| Stat {
        label: label.into(),
        value: value.into(),
        tone,
        section: Some("keys".into()),
        link: None,
    };
    page.header.stats.push(stat("Keys", keys.to_string(), Tone::Neutral));
    if keys > 0 {
        page.header.stats.push(stat("Size", format_bytes(bytes as f64), size_tone));
    }
}

// ---------------------------------------------------------------------------------------------
// ConfigMap
// ---------------------------------------------------------------------------------------------

/// Characters of a value shown in the Keys table.
const PREVIEW_CHARS: usize = 80;
/// The API server refuses a ConfigMap (or Secret) above 1 MiB; close to it is worth a warning.
const NEARLY_FULL: usize = 900 * 1024;

/// Fills the `keys` slot: every key of `data` and `binaryData` with its size, its line count
/// and the start of its first line.
fn configmap(obj: &KubeObject, _related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut total = 0;
    for (key, value) in entries(obj.value(), "/data") {
        let text = value.as_str().unwrap_or_default();
        total += text.len();
        let first = text.lines().find(|line| !line.trim().is_empty()).unwrap_or_default().trim_end();
        let preview = if first.is_empty() { Value::Missing } else { Value::Mono(clip(first, PREVIEW_CHARS)) };
        rows.push(vec![Value::mono(key), size(text.len()), Value::text(text.lines().count().to_string()), preview]);
    }
    for (key, value) in entries(obj.value(), "/binaryData") {
        let bytes = builtin::decoded_len(value.as_str().unwrap_or_default());
        total += bytes;
        rows.push(vec![Value::mono(key), size(bytes), Value::Missing, Value::text("(binary)")]);
    }
    let tone = if total >= NEARLY_FULL { Tone::Warn } else { Tone::Neutral };
    keys_stats(page, rows.len(), total, tone);
    let table = DataTable::sized(&["Key", "Size", "Lines", "First line"], Some(3), rows, "No data");
    page.fill_slot("keys", SectionBody::Table(table));
}

// ---------------------------------------------------------------------------------------------
// Secret
// ---------------------------------------------------------------------------------------------

/// Fills the `keys` slot with key names and decoded sizes. The object a Secret page is given
/// is [`builtin::redacted`]: its `data` holds the size of each value, never the value, and
/// the last-applied annotation is already hidden, for this page and for a user's alike.
fn secret(obj: &KubeObject, _related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let mut total = 0;
    let rows: Vec<Vec<Value>> = entries(obj.value(), "/data")
        .into_iter()
        .map(|(key, value)| {
            let bytes = value.as_u64().unwrap_or(0) as usize;
            total += bytes;
            let empty = if bytes == 0 { Value::badge("Empty", Tone::Warn) } else { Value::Missing };
            vec![Value::mono(key), size(bytes), empty]
        })
        .collect();
    keys_stats(page, rows.len(), total, Tone::Neutral);
    let table = DataTable::sized(&["Key", "Size", "Note"], None, rows, "No data");
    page.fill_slot("keys", SectionBody::Table(table));
}

// ---------------------------------------------------------------------------------------------
// PersistentVolumeClaim
// ---------------------------------------------------------------------------------------------

/// Pod names tried per claim (one `metadata.name=` watch each).
const MAX_POD_CANDIDATES: usize = 3;

/// The pods a StatefulSet could have made this claim for. A claim of a volume claim template
/// is named `<template>-<statefulset>-<ordinal>` and its pod `<statefulset>-<ordinal>`; the
/// template name may itself contain dashes, so each leading segment is dropped in turn.
/// Empty when the name does not end in an ordinal.
fn pod_candidates(claim: &str) -> Vec<&str> {
    let ordinal = claim.rsplit('-').next().unwrap_or_default();
    if ordinal.is_empty() || !ordinal.bytes().all(|b| b.is_ascii_digit()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut rest = claim;
    while let Some((_, tail)) = rest.split_once('-') {
        // What is left must still be `<name>-<ordinal>`.
        if !tail.contains('-') || out.len() == MAX_POD_CANDIDATES {
            break;
        }
        out.push(tail);
        rest = tail;
    }
    out
}

/// Points the `pods` query of the definition at the candidate pod names.
// The signature is `QueriesFn`'s, which lets a hook add queries too.
#[allow(clippy::ptr_arg)]
fn claim_queries(obj: &KubeObject, _cx: &PageContext, queries: &mut Vec<RelatedQuery>) {
    let Some(query) = queries.iter_mut().find(|query| &*query.id == "pods") else { return };
    let names = pod_candidates(obj.name().unwrap_or_default());
    query.select.names = names.iter().map(|name| NameRef { name: (*name).into(), uid: None }).collect();
    query.dropped_names = 0;
    if names.is_empty() {
        query.problem = Some("The claim is not named like the claim of a StatefulSet pod".into());
    }
}

fn claim(obj: &KubeObject, related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let message = binding_message(obj.value(), related);
    match message {
        Some(message) => {
            page.fill_slot("binding", SectionBody::Message(message));
        }
        None => page.sections.retain(|section| &*section.id != "binding"),
    }
}

/// Why a claim is not bound, using the storage class that was looked up.
fn binding_message(claim: &Json, related: &RelatedData) -> Option<Message> {
    let text = |pointer: &str| claim.pointer(pointer).and_then(Json::as_str).filter(|text| !text.is_empty());
    let message =
        |tone, title: &str, detail: String| Message { tone, title: title.into(), detail: Some(detail.into()) };
    match text("/status/phase")? {
        "Lost" => Some(message(
            Tone::Bad,
            "The volume is gone",
            match text("/spec/volumeName") {
                Some(volume) => format!("The claim was bound to {volume}, which no longer exists"),
                None => "The volume this claim was bound to no longer exists".to_owned(),
            },
        )),
        "Pending" => {
            let class = related.get("storageclass");
            let answered = class.is_some_and(|set| set.state == SetState::Ready && set.query.problem.is_none());
            let row = class.and_then(|set| set.rows.first().map(|row| (set, *row)));
            let binding_mode = row.and_then(|(set, row)| match set.cell(row, "VolumeBindingMode") {
                Some(Cell::Text(mode)) => Some(mode.to_string()),
                _ => None,
            });
            Some(match (text("/spec/storageClassName"), row.is_some()) {
                (Some(name), false) if answered => {
                    message(Tone::Bad, "The storage class does not exist", format!("No StorageClass is named {name}"))
                }
                (Some(name), _) if binding_mode.as_deref() == Some("WaitForFirstConsumer") => message(
                    Tone::Info,
                    "Waiting for a pod to use it",
                    format!(
                        "The storage class {name} binds on first use: a volume is provisioned once a pod that mounts this claim is scheduled"
                    ),
                ),
                (Some(name), _) => message(
                    Tone::Warn,
                    "Waiting for a volume",
                    format!(
                        "The provisioner of the storage class {name} has not created a volume yet; the events say why"
                    ),
                ),
                (None, _) if text("/spec/volumeName").is_some() => message(
                    Tone::Warn,
                    "Waiting to bind",
                    "The claim names its volume, but the two are not bound yet".to_owned(),
                ),
                (None, _) => message(
                    Tone::Warn,
                    "Waiting for a volume",
                    "The claim names no storage class: it needs a default class or an existing volume that matches"
                        .to_owned(),
                ),
            })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// HorizontalPodAutoscaler
// ---------------------------------------------------------------------------------------------

fn autoscaler(obj: &KubeObject, _related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let hpa = obj.value();
    let mut badges = autoscaler_badges(hpa);
    badges.append(&mut page.header.badges);
    page.header.badges = badges;

    let rows = metric_rows(hpa);
    if !rows.is_empty() {
        let table = DataTable::sized(&["Metric", "Type", "Current", "Target"], Some(0), rows, "No metrics");
        page.fill_slot("metrics", SectionBody::Table(table));
    }
}

fn condition<'a>(hpa: &'a Json, ty: &str) -> Option<&'a Json> {
    hpa.pointer("/status/conditions")?.as_array()?.iter().find(|c| c.get("type").and_then(Json::as_str) == Some(ty))
}

/// What the autoscaler is doing, worst first: cannot scale, cannot read its metrics, pinned
/// at a bound, moving, or steady.
fn autoscaler_badges(hpa: &Json) -> Vec<Badge> {
    let status = |ty: &str| condition(hpa, ty).and_then(|c| c.get("status")).and_then(Json::as_str);
    let detail = |ty: &str, key: &str| {
        condition(hpa, ty).and_then(|c| c.get(key)).and_then(Json::as_str).unwrap_or_default().to_owned()
    };
    let int = |pointer: &str| hpa.pointer(pointer).and_then(Json::as_i64);
    let with_message = |badge: Badge, ty: &str| match detail(ty, "message") {
        message if message.is_empty() => badge,
        message => badge.tooltip(message),
    };
    let mut badges = Vec::new();
    let mut trouble = false;
    if status("AbleToScale") == Some("False") {
        trouble = true;
        badges.push(with_message(Badge::new("Unable to scale", Tone::Bad), "AbleToScale"));
    }
    if status("ScalingActive") == Some("False") {
        if detail("ScalingActive", "reason") == "ScalingDisabled" {
            badges.push(with_message(Badge::new("Scaling disabled", Tone::Neutral), "ScalingActive"));
        } else {
            trouble = true;
            badges.push(with_message(Badge::new("Metrics unavailable", Tone::Bad), "ScalingActive"));
        }
    }
    if status("ScalingLimited") == Some("True") {
        let badge = match detail("ScalingLimited", "reason").as_str() {
            // Wanting more than the maximum is the case to look at; idling at the minimum is not.
            "TooManyReplicas" => Badge::new("At maximum", Tone::Warn),
            "TooFewReplicas" => Badge::new("At minimum", Tone::Neutral),
            _ => Badge::new("Scaling limited", Tone::Warn),
        };
        badges.push(with_message(badge, "ScalingLimited"));
    }
    match (int("/status/currentReplicas"), int("/status/desiredReplicas")) {
        (Some(current), Some(desired)) if current != desired => {
            badges.push(Badge::new(format!("Scaling {current} → {desired}"), Tone::Info));
        }
        (Some(_), Some(_)) if !trouble && badges.is_empty() => badges.push(Badge::new("Stable", Tone::Good)),
        _ => {}
    }
    badges
}

/// A quantity or number as it reads: `"500m"`, `70`.
fn quantity(value: Option<&Json>) -> Option<String> {
    match value? {
        Json::String(s) if !s.is_empty() => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `spec.metrics[].type` -> the key its details are under.
fn metric_key(ty: &str) -> &'static str {
    match ty {
        "Resource" => "resource",
        "ContainerResource" => "containerResource",
        "Pods" => "pods",
        "Object" => "object",
        "External" => "external",
        _ => "",
    }
}

/// What identifies a metric within its type: its name and, where there is one, the container.
fn metric_identity(source: &Json) -> (&str, &str) {
    let name = source.get("name").or_else(|| source.pointer("/metric/name")).and_then(Json::as_str).unwrap_or_default();
    (name, source.get("container").and_then(Json::as_str).unwrap_or_default())
}

fn field<'a>(of: Option<&'a Json>, key: &str) -> Option<&'a Json> {
    of.and_then(|value| value.get(key))
}

/// One row per metric: what is measured, the current value and the target, in the units of
/// the target (`55%` of `70%`, `612Mi` of `800Mi`).
fn metric_rows(hpa: &Json) -> Vec<Vec<Value>> {
    let int = |pointer: &str| hpa.pointer(pointer).and_then(Json::as_i64);
    let at_maximum = match (int("/status/currentReplicas"), int("/spec/maxReplicas")) {
        (Some(current), Some(max)) => current >= max,
        _ => false,
    };
    // Above target is what the autoscaler acts on: normal while it can still add replicas.
    let current_cell = |current: Option<String>, over: bool| match current {
        None => Value::badge("Unknown", Tone::Warn),
        Some(text) if over => Value::badge(text, if at_maximum { Tone::Warn } else { Tone::Info }),
        Some(text) => Value::text(text),
    };
    let metrics = hpa.pointer("/spec/metrics").and_then(Json::as_array).map_or(&[][..], Vec::as_slice);
    let currents = hpa.pointer("/status/currentMetrics").and_then(Json::as_array).map_or(&[][..], Vec::as_slice);
    let mut rows = Vec::new();
    for metric in metrics {
        let ty = metric.get("type").and_then(Json::as_str).unwrap_or_default();
        let Some(source) = metric.get(metric_key(ty)) else { continue };
        let (name, container) = metric_identity(source);
        let mut label = name.to_owned();
        if !container.is_empty() {
            label.push_str(&format!(" of container {container}"));
        }
        if let Some(object) = source.get("describedObject") {
            let part = |key: &str| object.get(key).and_then(Json::as_str).unwrap_or_default();
            label.push_str(&format!(" on {}/{}", part("kind"), part("name")));
        }
        let current = currents
            .iter()
            .filter(|c| c.get("type").and_then(Json::as_str) == Some(ty))
            .filter_map(|c| c.get(metric_key(ty)))
            .find(|c| metric_identity(c) == (name, container))
            .and_then(|c| c.get("current"));
        let target = source.get("target");
        let utilization = field(target, "averageUtilization").and_then(Json::as_i64);
        let (current_text, target_text, over) = match utilization {
            Some(wanted) => {
                let now = field(current, "averageUtilization").and_then(Json::as_i64);
                (now.map(|now| format!("{now}%")), Some(format!("{wanted}%")), now.is_some_and(|now| now > wanted))
            }
            None => {
                let key = if field(target, "averageValue").is_some() { "averageValue" } else { "value" };
                let now = quantity(field(current, key)).or_else(|| quantity(field(current, "averageValue")));
                (now, quantity(field(target, key)), false)
            }
        };
        rows.push(vec![
            Value::mono(label),
            Value::text(ty),
            current_cell(current_text, over),
            target_text.map_or(Value::Missing, Value::text),
        ]);
    }
    // autoscaling/v1 has the one CPU target instead of a metrics list.
    if metrics.is_empty()
        && let Some(wanted) = int("/spec/targetCPUUtilizationPercentage")
    {
        let now = int("/status/currentCPUUtilizationPercentage");
        rows.push(vec![
            Value::mono("cpu"),
            Value::text("Resource"),
            current_cell(now.map(|now| format!("{now}%")), now.is_some_and(|now| now > wanted)),
            Value::text(format!("{wanted}%")),
        ]);
    }
    rows
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use super::*;
    use crate::pages::testing::{Case, ty, types};
    use crate::types::{Scope, TableQuery};

    const POD_HEADERS: &[&str] = &["Name", "Ready", "Status", "Restarts", "Node"];

    fn fixture(name: &str) -> Json {
        let text = match name {
            "configmap" => include_str!("../fixtures/config_storage/configmap.json"),
            "secret-tls" => include_str!("../fixtures/config_storage/secret-tls.json"),
            "pvc-bound" => include_str!("../fixtures/config_storage/pvc-bound.json"),
            "pv-csi" => include_str!("../fixtures/config_storage/pv-csi.json"),
            "storageclass-gp3" => include_str!("../fixtures/config_storage/storageclass-gp3.json"),
            "hpa" => include_str!("../fixtures/config_storage/hpa.json"),
            "pdb" => include_str!("../fixtures/config_storage/pdb.json"),
            "namespace" => include_str!("../fixtures/config_storage/namespace.json"),
            "serviceaccount" => include_str!("../fixtures/config_storage/serviceaccount.json"),
            other => panic!("no fixture {other}"),
        };
        serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    /// `fixture(name)` with `patch` merged in (`null` removes a key).
    fn patched(name: &str, patch: Json) -> Json {
        let mut value = fixture(name);
        merge(&mut value, &patch);
        value
    }

    fn merge(into: &mut Json, patch: &Json) {
        match (into, patch) {
            (Json::Object(into), Json::Object(patch)) => {
                for (key, value) in patch {
                    if value.is_null() {
                        into.remove(key);
                    } else {
                        merge(into.entry(key.clone()).or_insert(Json::Null), value);
                    }
                }
            }
            (into, patch) => *into = patch.clone(),
        }
    }

    fn watches(case: &Case, id: &str) -> Vec<(Scope, TableQuery)> {
        let query = case.query(id);
        let types = &case.types;
        query.watches(crate::pages::resolve_type(types, &query.target).expect("served"))
    }

    fn by_name(name: &str) -> TableQuery {
        TableQuery { field_selector: Some(format!("metadata.name={name}")), ..TableQuery::default() }
    }

    fn ns() -> Scope {
        Scope::Namespace("team-search".into())
    }

    #[test]
    fn a_configmap_lists_its_keys() {
        let case = Case::of(fixture("configmap"));
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:config_storage/configmap.yaml\nbadges: \nstats: Keys 4 (neutral) -> keys · Size 56 B (neutral) -> keys\n"
            ),
            "{dump}"
        );
        assert_eq!(
            case.section("keys"),
            "== keys: Keys (table)\n  | Key | Size | Lines | First line* |\n  | `LOG_LEVEL` | 4 B | 1 | `info` |\n  | `application.yaml` | 44 B | 4 | `server:` |\n  | `empty` | 0 B | 0 | - |\n  | `truststore.jks` | 8 B | - | (binary) |\n"
        );
        assert!(case.queries().is_empty(), "a ConfigMap without an owner looks nothing up");
    }

    #[test]
    fn a_configmap_without_data_and_a_large_one() {
        let bare =
            Case::of(json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "empty", "namespace": "x"}}));
        assert!(bare.dump().contains("stats: Keys 0 (neutral) -> keys\n"), "{}", bare.dump());
        assert_eq!(
            bare.section("keys"),
            "== keys: Keys (table)\n  | Key | Size | Lines | First line* |\n  (No data)\n"
        );

        // Odd values (not strings) count as empty instead of panicking; a long first line is clipped.
        let odd = Case::of(patched(
            "configmap",
            json!({"immutable": true, "data": {"LOG_LEVEL": 7, "long": "x".repeat(200), "big": "y".repeat(950 * 1024)}}),
        ));
        let dump = odd.dump();
        assert!(dump.contains("badges: [Immutable info]\n"), "{dump}");
        assert!(dump.contains("Size 950.2 KiB (warn) -> keys"), "{dump}");
        assert!(dump.contains("  | `LOG_LEVEL` | 0 B | 0 | - |\n"), "{dump}");
        assert!(dump.contains(&format!("  | `long` | 200 B | 1 | `{}…` |\n", "x".repeat(PREVIEW_CHARS))), "{dump}");
    }

    #[test]
    fn a_secret_shows_names_and_sizes_but_no_values() {
        let case = Case::of(fixture("secret-tls"));
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:config_storage/secret.yaml\nbadges: [kubernetes.io/tls neutral] [Immutable info]\nstats: Keys 3 (neutral) -> keys · Size 33 B (neutral) -> keys\n"
            ),
            "{dump}"
        );
        assert_eq!(
            case.section("secret"),
            "== secret: Secret (fields)\n  Type: `kubernetes.io/tls`\n  Immutable: Yes\n"
        );
        assert_eq!(
            case.section("keys"),
            "== keys: Keys (table)\n  | Key | Size | Note |\n  | `ca.crt` | 0 B | [Empty warn] |\n  | `tls.crt` | 17 B | - |\n  | `tls.key` | 16 B | - |\n"
        );
        // Neither the encoded nor the decoded data is anywhere in the page model, including
        // the copy `kubectl apply` leaves in an annotation.
        let model = format!("{page:?}");
        for secret in ["c3VwZXItc2VjcmV0LWtleQ", "Y2VydGlmaWNhdGUtYnl0ZXM", "super-secret-key", "certificate-bytes"] {
            assert!(!model.contains(secret), "{secret} leaked into the page");
        }
        assert!(
            dump.contains("kubectl.kubernetes.io/last-applied-configuration=(hidden: it repeats the secret data)"),
            "{dump}"
        );
        assert!(dump.contains("cert-manager.io/issuer-name=internal-ca"), "other annotations stay: {dump}");
    }

    #[test]
    fn a_service_account_token_links_its_account() {
        let token = json!({
            "apiVersion": "v1", "kind": "Secret", "type": "kubernetes.io/service-account-token",
            "metadata": {"name": "api-token", "namespace": "team-search",
                "annotations": {"kubernetes.io/service-account.name": "api"}},
            "data": {"token": "ZXlKaGJHY2lPaUpTVXpJMU5pSXNJbXRwWkNJNklpSjk=", "namespace": "dGVhbS1zZWFyY2g="}
        });
        let case = Case::of(token).rows("account", &["Name", "Secrets"], &[&["api", "1"]]);
        assert_eq!(watches(&case, "account"), [(ns(), by_name("api"))]);
        assert_eq!(
            case.section("secret"),
            "== secret: Secret (fields)\n  Type: `kubernetes.io/service-account-token`\n  Service account: ->api (neutral)\n"
        );
        assert!(!format!("{:?}", case.page()).contains("ZXlKaGJHY2lPaUpTVXpJMU5pSXNJbXRwWkNJNklpSjk"));

        // No type, no data, data that is not a string: Opaque, an empty table, a zero size.
        let bare = Case::of(json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "s", "namespace": "x"}}));
        assert!(bare.dump().contains("badges: [Opaque neutral]\nstats: Keys 0 (neutral) -> keys\n"), "{}", bare.dump());
        assert!(bare.section("keys").ends_with("  (No data)\n"));
        assert_eq!(bare.query("account").problem.as_deref(), Some("Nothing is referenced"));
        let odd = Case::of(
            json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "s", "namespace": "x"}, "data": {"k": 12, "list": ["a"]}}),
        );
        assert!(odd.section("keys").contains("  | `k` | 0 B | [Empty warn] |\n"), "{}", odd.section("keys"));
    }

    #[test]
    fn decoded_sizes_come_from_the_length_alone() {
        assert_eq!(builtin::decoded_len(""), 0);
        assert_eq!(builtin::decoded_len("YQ=="), 1);
        assert_eq!(builtin::decoded_len("YWI="), 2);
        assert_eq!(builtin::decoded_len("YWJj"), 3);
        assert_eq!(builtin::decoded_len("YWJjZA=="), 4);
        assert_eq!(builtin::decoded_len("YWJjZA"), 4, "unpadded");
        assert_eq!(builtin::decoded_len("YWJj\n"), 3, "a trailing newline is not data");
        assert_eq!(builtin::decoded_len("="), 0);
        assert_eq!(builtin::decoded_len("===="), 1, "garbage does not panic");
    }

    #[test]
    fn a_bound_claim_links_its_volume_class_and_pod() {
        let case = Case::of(fixture("pvc-bound"))
            .rows(
                "volume",
                &["Name", "Capacity", "Access Modes", "Reclaim Policy", "Status", "Claim", "StorageClass"],
                &[&[
                    "pvc-0b1f8c1e",
                    "200Gi",
                    "RWO",
                    "Delete",
                    "Bound",
                    "team-search/data-search-main-nodes-green-1",
                    "gp3",
                ]],
            )
            .rows(
                "storageclass",
                &["Name", "Provisioner", "VolumeBindingMode"],
                &[&["gp3", "ebs.csi.aws.com", "WaitForFirstConsumer"]],
            )
            .rows("pods", POD_HEADERS, &[&["search-main-nodes-green-1", "0/1", "CrashLoopBackOff", "12", "node-b"]]);
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:config_storage/persistentvolumeclaim.yaml\nbadges: [Bound good]\nstats: Capacity 200Gi (neutral) · Storage class gp3 (neutral)\n"),
            "{dump}"
        );
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "claim", "pods", "volume"]);
        assert_eq!(
            case.section("claim"),
            "== claim: Claim (fields)\n  Status: [Bound good]\n  Volume: ->pvc-0b1f8c1e (good)\n  Storage class: ->gp3 (neutral)\n  Capacity: 200Gi\n  Requested: 200Gi\n  Access modes: ReadWriteOnce\n  Volume mode: Filesystem\n  Selected node: ->node-b\n  Provisioner: `ebs.csi.aws.com`\n"
        );
        // The pod is found by the StatefulSet naming; the two other guesses are not "missing".
        assert_eq!(
            case.section("pods"),
            "== pods: Pods (matched by name) (related) [0/1 ready bad]\n  (ready) 0/1 ready bad\n  [CrashLoopBackOff bad] search-main-nodes-green-1  0/1 | CrashLoopBackOff | 12 | node-b\n"
        );
        assert_eq!(
            case.section("volume"),
            "== volume: Volume (related) [1/1 ready good]\n  (ready) 1/1 ready good\n  [Bound good] pvc-0b1f8c1e  Bound | 200Gi | Delete | gp3\n"
        );
        // Three by-name pod lookups, and the cluster-scoped kinds are looked up cluster-wide.
        let pods: Vec<TableQuery> =
            ["search-main-nodes-green-1", "main-nodes-green-1", "nodes-green-1"].into_iter().map(by_name).collect();
        assert_eq!(watches(&case, "pods"), pods.into_iter().map(|query| (ns(), query)).collect::<Vec<_>>());
        assert_eq!(watches(&case, "volume"), [(Scope::All, by_name("pvc-0b1f8c1e"))]);
        assert_eq!(watches(&case, "storageclass"), [(Scope::All, by_name("gp3"))]);
    }

    #[test]
    fn a_claim_without_a_pod_has_no_pods_section() {
        // The lookups answered and found nobody.
        let none = Case::of(fixture("pvc-bound"));
        assert_eq!(none.section("pods"), "");
        // Still loading: nothing either (the names are guesses).
        assert_eq!(Case::of(fixture("pvc-bound")).loading().section("pods"), "");
        // Not named like a StatefulSet claim: nothing is looked up at all.
        let plain = Case::of(patched("pvc-bound", json!({"metadata": {"name": "uploads"}})));
        assert!(plain.query("pods").problem.is_some());
        assert!(watches(&plain, "pods").is_empty());
        assert_eq!(plain.section("pods"), "");
        // A bound claim whose volume is gone shows that in the Volume section.
        assert!(none.section("volume").contains("[Not found warn] pvc-0b1f8c1e"), "{}", none.section("volume"));
    }

    #[test]
    fn pod_names_of_statefulset_claims() {
        assert_eq!(pod_candidates("data-web-0"), ["web-0"]);
        assert_eq!(
            pod_candidates("data-search-main-nodes-green-12"),
            ["search-main-nodes-green-12", "main-nodes-green-12", "nodes-green-12"]
        );
        assert!(pod_candidates("uploads").is_empty());
        assert!(pod_candidates("web-0").is_empty(), "nothing left to be the pod");
        assert!(pod_candidates("data-web-x1").is_empty(), "no ordinal");
        assert!(pod_candidates("").is_empty());
        assert!(pod_candidates("-").is_empty());
        assert!(pod_candidates("a--0").len() <= MAX_POD_CANDIDATES);
    }

    #[test]
    fn a_pending_claim_says_what_it_waits_for() {
        let pending = |patch: Json| {
            let mut claim = patched(
                "pvc-bound",
                json!({"spec": {"volumeName": null}, "status": {"phase": "Pending", "capacity": null, "accessModes": null}}),
            );
            merge(&mut claim, &patch);
            claim
        };
        let class = &["Name", "Provisioner", "VolumeBindingMode"];

        let first_use = Case::of(pending(json!({}))).rows(
            "storageclass",
            class,
            &[&["gp3", "ebs.csi.aws.com", "WaitForFirstConsumer"]],
        );
        let dump = first_use.dump();
        assert!(dump.contains("badges: [Pending warn]\nstats: Storage class gp3 (neutral)\n"), "{dump}");
        assert_eq!(
            first_use.section("binding"),
            "== binding: Binding (message)\n  info: Waiting for a pod to use it\n  The storage class gp3 binds on first use: a volume is provisioned once a pod that mounts this claim is scheduled\n"
        );
        assert!(first_use.section("claim").contains("  Status: [Pending warn]\n"));
        assert_eq!(first_use.section("volume"), "", "no volume yet: nothing to look up");
        assert_eq!(first_use.page().sections[1].id.as_ref(), "binding", "the reason comes first");

        let immediate =
            Case::of(pending(json!({}))).rows("storageclass", class, &[&["gp3", "ebs.csi.aws.com", "Immediate"]]);
        assert!(
            immediate.section("binding").contains("  warn: Waiting for a volume\n"),
            "{}",
            immediate.section("binding")
        );

        let no_such_class = Case::of(pending(json!({})));
        assert_eq!(
            no_such_class.section("binding"),
            "== binding: Binding (message)\n  bad: The storage class does not exist\n  No StorageClass is named gp3\n"
        );
        // ... but not while the lookup is still on its way.
        assert!(Case::of(pending(json!({}))).loading().section("binding").contains("warn: Waiting for a volume"));

        let no_class = Case::of(pending(json!({"spec": {"storageClassName": null}})));
        assert!(no_class.section("binding").contains("names no storage class"), "{}", no_class.section("binding"));

        let lost = Case::of(patched("pvc-bound", json!({"status": {"phase": "Lost"}})));
        assert!(lost.dump().contains("badges: [Lost bad]\n"));
        assert_eq!(
            lost.section("binding"),
            "== binding: Binding (message)\n  bad: The volume is gone\n  The claim was bound to pvc-0b1f8c1e, which no longer exists\n"
        );

        // Being deleted while in use, and resized.
        let busy = Case::of(patched(
            "pvc-bound",
            json!({"metadata": {"deletionTimestamp": "2025-06-15T15:00:00Z"},
                "status": {"conditions": [{"type": "FileSystemResizePending", "status": "True"}]}}),
        ));
        assert!(
            busy.dump().contains("badges: [Bound good] [Terminating warn] [Filesystem resize pending info]\n"),
            "{}",
            busy.dump()
        );

        // Nothing but a name.
        let bare = Case::of(
            json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": "c", "namespace": "x"}}),
        );
        let page = bare.page();
        assert!(page.diagnostics.is_empty(), "{}", bare.dump());
        assert_eq!(page.sections.iter().map(|s| &*s.id).collect::<Vec<_>>(), ["metadata", "claim"]);
        assert_eq!(bare.section("claim"), "== claim: Claim (fields)\n  Status: -\n");
    }

    #[test]
    fn a_volume_shows_its_claim_and_source() {
        let case = Case::of(fixture("pv-csi"))
            .rows(
                "claim",
                &["Name", "Status", "Volume", "Capacity", "Access Modes", "StorageClass"],
                &[&["data-search-main-nodes-green-1", "Bound", "pvc-0b1f8c1e", "200Gi", "RWO", "gp3"]],
            )
            .rows("storageclass", &["Name", "Provisioner"], &[&["gp3", "ebs.csi.aws.com"]]);
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:config_storage/persistentvolume.yaml\nbadges: [Bound good]\nstats: Capacity 200Gi (neutral) · Reclaim Delete (neutral)\n"),
            "{dump}"
        );
        assert_eq!(
            case.section("volume"),
            "== volume: Volume (fields)\n  Status: [Bound good]\n  Claim: ->data-search-main-nodes-green-1 (good)\n  Claim namespace: ->team-search\n  Storage class: ->gp3 (neutral)\n  Capacity: 200Gi\n  Access modes: ReadWriteOnce\n  Reclaim policy: [Delete neutral]\n  Volume mode: Filesystem\n  Provisioned by: `ebs.csi.aws.com`\n"
        );
        assert_eq!(
            case.section("source"),
            "== source: Source (fields)\n  Type: CSI\n  Driver: `ebs.csi.aws.com`\n  Volume handle: `vol-0a1b2c3d4e5f67890`\n  Filesystem: ext4\n  Attributes: storage.kubernetes.io/csiProvisionerIdentity=1700000000000-8081-ebs.csi.aws.com\n"
        );
        assert_eq!(
            case.section("node-affinity"),
            "== node-affinity: Node affinity (table)\n  | Label | Operator | Values* |\n  | `topology.kubernetes.io/zone` | In | us-east-1b |\n"
        );
        assert_eq!(
            case.section("claim"),
            "== claim: Claim (related) [1/1 ready good]\n  (ready) 1/1 ready good\n  [Bound good] data-search-main-nodes-green-1  Bound | 200Gi | RWO | gp3\n"
        );
        // The claim is looked up in its own namespace although the volume has none.
        assert_eq!(watches(&case, "claim"), [(ns(), by_name("data-search-main-nodes-green-1"))]);
        let link = match &page.section("volume").expect("section").body {
            SectionBody::Fields(fields) => fields.iter().find(|f| &*f.label == "Claim").map(|f| f.value.clone()),
            _ => None,
        };
        let Some(Value::Link(link)) = link else { panic!("the claim is a link") };
        assert_eq!(link.target.expect("resolved").namespace.as_deref(), Some("team-search"));
    }

    #[test]
    fn released_failed_and_bare_volumes() {
        let released = Case::of(patched(
            "pv-csi",
            json!({"spec": {"csi": null, "nodeAffinity": null, "persistentVolumeReclaimPolicy": "Retain",
                    "nfs": {"server": "nfs.internal", "path": "/exports/search"}, "mountOptions": ["nfsvers=4.1", "hard"]},
                "status": {"phase": "Released"}}),
        ));
        let dump = released.dump();
        assert!(dump.contains("badges: [Released warn]\n"), "{dump}");
        assert!(dump.contains("  Reclaim policy: [Retain info]\n"), "{dump}");
        assert!(dump.contains("  Mount options: nfsvers=4.1, hard\n"), "{dump}");
        assert_eq!(
            released.section("source"),
            "== source: Source (fields)\n  Type: NFS\n  Server: `nfs.internal`\n  Path: `/exports/search`\n"
        );
        assert_eq!(released.section("node-affinity"), "");
        // The claim it still names is gone.
        assert!(released.section("claim").contains("[Not found warn] data-search-main-nodes-green-1"));
        assert!(released.section("volume").contains("  Claim: ->data-search-main-nodes-green-1 (warn)\n"));

        let failed = Case::of(patched(
            "pv-csi",
            json!({"status": {"phase": "Failed", "reason": "VolumeFailedDelete", "message": "volume is still attached"}}),
        ));
        assert!(failed.dump().contains("badges: [Failed bad]\n"));
        assert_eq!(
            failed.section("problem"),
            "== problem: Problem (message)\n  warn: VolumeFailedDelete\n  volume is still attached\n"
        );

        // Available, statically provisioned, nothing claimed: no lookups, no claim section.
        let bare = Case::of(json!({"apiVersion": "v1", "kind": "PersistentVolume", "metadata": {"name": "disk-1"},
            "spec": {"capacity": {"storage": "10Gi"}, "hostPath": {"path": "/mnt/disk-1"}}, "status": {"phase": "Available"}}));
        let page = bare.page();
        assert!(page.diagnostics.is_empty(), "{}", bare.dump());
        assert!(bare.dump().contains("badges: [Available info]\nstats: Capacity 10Gi (neutral)\n"), "{}", bare.dump());
        assert_eq!(page.sections.iter().map(|s| &*s.id).collect::<Vec<_>>(), ["volume", "source"]);
        assert_eq!(bare.section("source"), "== source: Source (fields)\n  Type: Host path\n  Path: `/mnt/disk-1`\n");
        assert!(bare.queries().iter().all(|query| query.problem.is_some()), "nothing is referenced");
        let empty = Case::of(json!({"apiVersion": "v1", "kind": "PersistentVolume", "metadata": {"name": "nothing"}}));
        assert_eq!(empty.section("volume"), "== volume: Volume (fields)\n  Status: -\n");
    }

    #[test]
    fn a_storage_class() {
        let case = Case::of(fixture("storageclass-gp3"));
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:config_storage/storageclass.yaml\nbadges: [Default info] [Expandable neutral]\nstats: Provisioner ebs.csi.aws.com (neutral)\n"),
            "{dump}"
        );
        assert_eq!(
            case.section("storage-class"),
            "== storage-class: Storage class (fields)\n  Provisioner: `ebs.csi.aws.com`\n  Reclaim policy: [Delete neutral]\n  Volume binding mode: WaitForFirstConsumer\n  Volume expansion: Yes\n"
        );
        assert_eq!(
            case.section("parameters"),
            "== parameters: Parameters (fields)\n  Parameters: type=gp3, encrypted=true, csi.storage.k8s.io/fstype=ext4\n"
        );
        assert_eq!(
            case.section("allowed-topologies"),
            "== allowed-topologies: Allowed topologies (table)\n  | Label | Values* |\n  | `topology.ebs.csi.aws.com/zone` | us-east-1a, us-east-1b |\n"
        );
        assert!(case.queries().is_empty());

        // `is-default-class: "false"` is not the default; the legacy annotation counts.
        let not_default = Case::of(patched(
            "storageclass-gp3",
            json!({"metadata": {"annotations": {"storageclass.kubernetes.io/is-default-class": "false"}}, "allowVolumeExpansion": false}),
        ));
        assert!(not_default.dump().contains("\nbadges: \n"), "{}", not_default.dump());
        let legacy = Case::of(
            json!({"apiVersion": "storage.k8s.io/v1", "kind": "StorageClass", "provisioner": "kubernetes.io/no-provisioner",
            "metadata": {"name": "local", "annotations": {"storageclass.beta.kubernetes.io/is-default-class": "true"}}}),
        );
        assert!(legacy.dump().contains("badges: [Default info]\n"), "{}", legacy.dump());
        // The server's defaults are spelled out when the fields are absent.
        assert_eq!(
            legacy.section("storage-class"),
            "== storage-class: Storage class (fields)\n  Provisioner: `kubernetes.io/no-provisioner`\n  Reclaim policy: [Delete neutral]\n  Volume binding mode: Immediate\n  Volume expansion: No\n"
        );
        assert_eq!(legacy.section("parameters"), "");
        let bare =
            Case::of(json!({"apiVersion": "storage.k8s.io/v1", "kind": "StorageClass", "metadata": {"name": "x"}}));
        assert!(bare.section("storage-class").contains("  Provisioner: -\n"));
    }

    const DEPLOYMENT_HEADERS: &[&str] = &["Name", "Ready", "Up-to-date", "Available"];

    #[test]
    fn a_scale_target_without_an_api_version_is_still_found() {
        // `scaleTargetRef.apiVersion` is optional (autoscaling/v1 objects written by hand
        // often leave it out): the kind is then looked up in whatever group serves it.
        let mut hpa = fixture("hpa");
        hpa["spec"]["scaleTargetRef"].as_object_mut().expect("the fixture names its target").remove("apiVersion");
        let case = Case::of(hpa).rows("target", DEPLOYMENT_HEADERS, &[&["api", "4/4", "4", "4"]]);
        let target = case.query("target");
        assert_eq!(target.problem, None);
        assert_eq!(watches(&case, "target"), [(ns(), by_name("api"))]);
        let served = crate::pages::resolve_type(&case.types, &target.target).expect("served");
        assert_eq!((&*served.key.group, &*served.kind), ("apps", "Deployment"));
        assert!(case.page().diagnostics.is_empty(), "{}", case.dump());
        // The field links to the Deployment with its live status, as with an apiVersion.
        assert!(case.section("scaling").contains("  Target: ->Deployment/api (good)\n"), "{}", case.dump());
        assert!(case.section("target").contains("[4/4 good] api"), "{}", case.dump());
    }

    #[test]
    fn a_steady_autoscaler() {
        let case = Case::of(fixture("hpa")).rows("target", DEPLOYMENT_HEADERS, &[&["api", "4/4", "4", "4"]]);
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:config_storage/horizontalpodautoscaler.yaml\nbadges: [Stable good]\nstats: Replicas 4 (range 2–10) (neutral)\n"),
            "{dump}"
        );
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "replicas", "scaling", "metrics", "scale-down-rules", "target", "conditions"]);
        assert_eq!(case.section("replicas"), "== replicas: Replicas (progress)\n  Current of desired 4/4 good\n");
        assert_eq!(
            case.section("scaling"),
            "== scaling: Scaling (fields)\n  Target: ->Deployment/api (good)\n  Minimum replicas: 2\n  Maximum replicas: 10\n  Current replicas: 4\n  Desired replicas: 4\n  Last scaled: @1749996000\n  Scale-down stabilization: 5m\n  Scale-down policy: Max\n"
        );
        // The external metric has no current value in the status.
        assert_eq!(
            case.section("metrics"),
            "== metrics: Metrics (table)\n  | Metric* | Type | Current | Target |\n  | `cpu` | Resource | 55% | 70% |\n  | `memory` | Resource | 612Mi | 800Mi |\n  | `http_requests_per_second` | Pods | 82 | 100 |\n  | `queue_depth` | External | [Unknown warn] | 500 |\n"
        );
        assert_eq!(
            case.section("scale-down-rules"),
            "== scale-down-rules: Scale-down rules (table)\n  | Type | Amount | Every |\n  | Percent | 50 | 1m |\n"
        );
        assert_eq!(
            case.section("target"),
            "== target: Scale target (related) [1/1 ready good]\n  (ready) 1/1 ready good\n  [4/4 good] api  4/4 | 4 | 4\n"
        );
        assert!(case.section("conditions").contains("  ScalingLimited [False neutral] DesiredWithinRange"), "{dump}");
        // The target is found through its apiVersion.
        let target = case.query("target");
        assert_eq!((&*target.target.group, &*target.target.kind), ("apps", "Deployment"));
        assert_eq!(watches(&case, "target"), [(ns(), by_name("api"))]);
    }

    #[test]
    fn autoscalers_in_trouble() {
        let conditions = |limited: (&str, &str), active: (&str, &str), able: &str| {
            json!([
                {"type": "AbleToScale", "status": able, "reason": "FailedGetScale", "message": "deployments.apps \"api\" not found"},
                {"type": "ScalingActive", "status": active.0, "reason": active.1, "message": "failed to get cpu utilization"},
                {"type": "ScalingLimited", "status": limited.0, "reason": limited.1, "message": "the desired replica count is more than the maximum replica count"}
            ])
        };
        let badges = |patch: Json| {
            let page = Case::of(patched("hpa", patch)).page();
            page.header.badges.iter().map(|b| format!("{} {:?}", b.text, b.tone)).collect::<Vec<_>>().join(", ")
        };

        // Pinned at the maximum and still over target: the metric is flagged.
        let pinned = patched(
            "hpa",
            json!({"status": {"currentReplicas": 10, "desiredReplicas": 10,
                "conditions": conditions(("True", "TooManyReplicas"), ("True", "ValidMetricFound"), "True"),
                "currentMetrics": [{"type": "Resource", "resource": {"name": "cpu", "current": {"averageUtilization": 93}}}]}}),
        );
        let case = Case::of(pinned);
        let dump = case.dump();
        assert!(dump.contains("badges: [At maximum warn]\nstats: Replicas 10 (range 2–10) (neutral)\n"), "{dump}");
        assert!(case.section("metrics").contains("  | `cpu` | Resource | [93% warn] | 70% |\n"), "{dump}");
        assert!(case.section("metrics").contains("  | `memory` | Resource | [Unknown warn] | 800Mi |\n"), "{dump}");
        // The condition is a state the header already judged (warn), not a fault of its own.
        assert!(case.section("conditions").contains("  ScalingLimited [True neutral] TooManyReplicas"), "{dump}");
        let badge = &case.page().header.badges[0];
        assert_eq!(badge.tooltip.as_deref(), Some("the desired replica count is more than the maximum replica count"));

        // Over target with room left is the autoscaler at work.
        let scaling = Case::of(patched(
            "hpa",
            json!({"status": {"desiredReplicas": 6,
                "currentMetrics": [{"type": "Resource", "resource": {"name": "cpu", "current": {"averageUtilization": 93}}}]}}),
        ));
        assert!(scaling.dump().contains("badges: [Scaling 4 → 6 info]\n"), "{}", scaling.dump());
        assert!(scaling.section("metrics").contains("| [93% info] | 70% |"), "{}", scaling.section("metrics"));
        assert_eq!(scaling.section("replicas"), "== replicas: Replicas (progress)\n  Current of desired 4/6 warn\n");

        assert_eq!(
            badges(
                json!({"status": {"conditions": conditions(("False", "DesiredWithinRange"), ("False", "FailedGetResourceMetric"), "True")}})
            ),
            "Metrics unavailable Bad"
        );
        assert_eq!(
            badges(
                json!({"status": {"conditions": conditions(("False", ""), ("False", "FailedGetResourceMetric"), "False")}})
            ),
            "Unable to scale Bad, Metrics unavailable Bad"
        );
        assert_eq!(
            badges(json!({"status": {"currentReplicas": 0, "desiredReplicas": 0,
                "conditions": conditions(("False", ""), ("False", "ScalingDisabled"), "True")}})),
            "Scaling disabled Neutral"
        );
        assert_eq!(
            badges(json!({"status": {"currentReplicas": 2, "desiredReplicas": 2,
                "conditions": conditions(("True", "TooFewReplicas"), ("True", ""), "True")}})),
            "At minimum Neutral"
        );

        // The target does not exist: the link and the section say so.
        let orphan = Case::of(fixture("hpa"));
        assert!(orphan.section("scaling").contains("  Target: ->Deployment/api (warn)\n"));
        assert!(orphan.section("target").contains("[Not found warn] api"));
        // A target of a kind this cluster does not serve is plain text and is not looked up.
        let custom = Case::of(patched(
            "hpa",
            json!({"spec": {"scaleTargetRef": {"apiVersion": "argoproj.io/v1alpha1", "kind": "Rollout", "name": "api"}}}),
        ));
        assert!(
            custom.section("scaling").contains("  Target: ->Rollout/api (unresolved)\n"),
            "{}",
            custom.section("scaling")
        );
        assert!(
            custom.section("target").contains("unavailable: This cluster does not serve Rollout"),
            "{}",
            custom.section("target")
        );
    }

    #[test]
    fn old_and_bare_autoscalers() {
        // autoscaling/v1: one CPU target, no metrics list.
        let v1 = Case::of(json!({
            "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "web", "namespace": "team-search"},
            "spec": {"scaleTargetRef": {"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "web"},
                "maxReplicas": 5, "targetCPUUtilizationPercentage": 80},
            "status": {"currentReplicas": 1, "desiredReplicas": 1, "currentCPUUtilizationPercentage": 12}
        }));
        let dump = v1.dump();
        assert!(dump.contains("source: builtin:config_storage/horizontalpodautoscaler.yaml\nbadges: [Stable good]\nstats: Replicas 1 (range 1–5) (neutral)\n"), "{dump}");
        assert_eq!(
            v1.section("metrics"),
            "== metrics: Metrics (table)\n  | Metric* | Type | Current | Target |\n  | `cpu` | Resource | 12% | 80% |\n"
        );
        assert_eq!((&*v1.query("target").target.group, &*v1.query("target").target.kind), ("apps", "StatefulSet"));

        // Container and object metrics name what they measure.
        let named = Case::of(patched(
            "hpa",
            json!({"spec": {"metrics": [
                {"type": "ContainerResource", "containerResource": {"name": "cpu", "container": "app", "target": {"type": "Utilization", "averageUtilization": 60}}},
                {"type": "Object", "object": {"metric": {"name": "requests"}, "describedObject": {"kind": "Ingress", "name": "main"}, "target": {"type": "Value", "value": "2k"}}},
                {"type": "Surprise"}
            ]}, "status": {"currentMetrics": [
                {"type": "ContainerResource", "containerResource": {"name": "cpu", "container": "sidecar", "current": {"averageUtilization": 5}}},
                {"type": "ContainerResource", "containerResource": {"name": "cpu", "container": "app", "current": {"averageUtilization": 41}}},
                {"type": "Object", "object": {"metric": {"name": "requests"}, "current": {"value": "1500"}}}
            ]}}),
        ));
        assert_eq!(
            named.section("metrics"),
            "== metrics: Metrics (table)\n  | Metric* | Type | Current | Target |\n  | `cpu of container app` | ContainerResource | 41% | 60% |\n  | `requests on Ingress/main` | Object | 1500 | 2k |\n"
        );

        // Just created: no status, no metrics.
        let bare = Case::of(json!({"apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "new", "namespace": "x"}, "spec": {"maxReplicas": 3}}));
        let page = bare.page();
        assert!(page.diagnostics.is_empty(), "{}", bare.dump());
        assert!(bare.dump().contains("badges: \nstats: Replicas 0 (range 1–3) (neutral)\n"), "{}", bare.dump());
        assert_eq!(page.sections.iter().map(|s| &*s.id).collect::<Vec<_>>(), ["metadata", "scaling", "target"]);
        assert_eq!(
            bare.section("scaling"),
            "== scaling: Scaling (fields)\n  Minimum replicas: 1\n  Maximum replicas: 3\n"
        );
        let nothing = Case::of(
            json!({"apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler", "metadata": {"name": "n", "namespace": "x"}}),
        );
        assert!(nothing.page().diagnostics.is_empty(), "{}", nothing.dump());
    }

    #[test]
    fn a_disruption_budget_and_its_pods() {
        let case = Case::of(fixture("pdb")).rows(
            "pods",
            POD_HEADERS,
            &[
                &["search-main-nodes-green-0", "1/1", "Running", "0", "node-a"],
                &["search-main-nodes-green-1", "1/1", "Running", "0", "node-b"],
                &["search-main-nodes-green-2", "1/1", "Running", "1", "node-c"],
            ],
        );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:config_storage/poddisruptionbudget.yaml\nbadges: [Allowed disruptions: 1 good]\nstats: Pods 3/3 ready (good) -> pods\n"),
            "{dump}"
        );
        assert_eq!(
            case.section("budget"),
            "== budget: Budget (progress)\n  Healthy of required 3/2 good\n  Healthy of expected 3/3 good\n"
        );
        assert_eq!(
            case.section("spec"),
            "== spec: Spec (fields)\n  Max unavailable: 1\n  Selector: opster.io/opensearch-cluster=search-main, opster.io/opensearch-nodepool=nodes\n"
        );
        assert_eq!(
            case.section("status"),
            "== status: Status (fields)\n  Allowed disruptions: [1 good]\n  Currently healthy: 3\n  Required healthy: 2\n  Expected pods: 3\n  Generation: 1 observed of 1\n"
        );
        let pods = case.section("pods");
        assert!(pods.starts_with("== pods: Pods (related) [3/3 ready good]\n"), "{pods}");
        assert!(pods.ends_with("  open: Pods of poddisruptionbudget/search-main-nodes-pdb\n"), "{pods}");
        let selector = "opster.io/opensearch-cluster=search-main,opster.io/opensearch-nodepool=nodes";
        assert_eq!(
            watches(&case, "pods"),
            [(ns(), TableQuery { label_selector: Some(selector.into()), ..TableQuery::default() })]
        );
        assert_eq!(case.query("pods").want, Some(3));
    }

    #[test]
    fn a_budget_that_blocks_evictions() {
        let blocking = Case::of(patched(
            "pdb",
            json!({"spec": {"maxUnavailable": null, "minAvailable": "100%", "unhealthyPodEvictionPolicy": "AlwaysAllow",
                    "selector": {"matchExpressions": [{"key": "tier", "operator": "In", "values": ["data"]}]}},
                "status": {"currentHealthy": 2, "desiredHealthy": 3, "disruptionsAllowed": 0,
                    "disruptedPods": {"search-main-nodes-green-1": "2025-06-15T15:00:00Z"}}}),
        ))
        .rows(
            "pods",
            POD_HEADERS,
            &[
                &["search-main-nodes-green-0", "1/1", "Running", "0", "node-a"],
                &["search-main-nodes-green-1", "0/1", "Running", "0", "node-b"],
                &["search-main-nodes-green-2", "1/1", "Running", "1", "node-c"],
            ],
        );
        let dump = blocking.dump();
        assert!(dump.contains("badges: [Blocks evictions warn]\nstats: Pods 2/3 ready (warn) -> pods\n"), "{dump}");
        assert_eq!(
            blocking.section("budget"),
            "== budget: Budget (progress)\n  Healthy of required 2/3 warn\n  Healthy of expected 2/3 warn\n"
        );
        assert!(blocking.section("spec").contains("  Min available: 100%\n"), "{dump}");
        assert!(blocking.section("spec").contains("  Unhealthy pod eviction: AlwaysAllow\n"), "{dump}");
        assert!(blocking.section("status").contains("  Allowed disruptions: [0 warn]\n"), "{dump}");
        assert!(
            blocking.section("status").contains("  Being evicted: search-main-nodes-green-1=2025-06-15T15:00:00Z\n"),
            "{dump}"
        );
        assert!(blocking.section("pods").contains("  [Running 0/1 warn] search-main-nodes-green-1"), "{dump}");
        let selector = blocking.query("pods").select.labels;
        assert_eq!(
            selector.as_deref(),
            Some("opster.io/opensearch-cluster=search-main,opster.io/opensearch-nodepool=nodes,tier in (data)")
        );

        // Just created (no status), and a selector that covers the whole namespace: nothing is
        // listed rather than every pod.
        let bare = Case::of(json!({"apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
            "metadata": {"name": "all", "namespace": "team-search"}, "spec": {"minAvailable": 1, "selector": {}}}));
        let page = bare.page();
        assert!(page.diagnostics.is_empty(), "{}", bare.dump());
        assert!(
            bare.dump().contains("badges: \nstats: \n"),
            "a budget without a status blocks nothing: {}",
            bare.dump()
        );
        // A budget whose selector matches no pod has nothing to block either.
        let mut uncovered = bare.obj.value().clone();
        uncovered["status"] =
            json!({"expectedPods": 0, "disruptionsAllowed": 0, "currentHealthy": 0, "desiredHealthy": 0});
        let dump = Case::of(uncovered.clone()).dump();
        assert!(dump.contains("badges: [No pods covered neutral]\n"), "{dump}");
        uncovered["status"] =
            json!({"expectedPods": 3, "disruptionsAllowed": 0, "currentHealthy": 1, "desiredHealthy": 2});
        let dump = Case::of(uncovered).dump();
        assert!(dump.contains("badges: [Blocks evictions warn]\n"), "{dump}");
        assert_eq!(bare.section("budget"), "");
        assert_eq!(bare.section("status"), "== status: Status (fields)\n  Allowed disruptions: -\n");
        assert!(bare.query("pods").problem.is_some(), "an empty selector is never sent");
        assert!(watches(&bare, "pods").is_empty());
    }

    fn with_quotas(value: Json) -> Case {
        let mut all = types();
        all.push(ty("", "v1", "resourcequotas", "ResourceQuota", true));
        all.push(ty("", "v1", "limitranges", "LimitRange", true));
        Case::with_types(value, all)
    }

    #[test]
    fn a_namespace_rolls_up_what_runs_in_it() {
        let case = with_quotas(fixture("namespace"))
            .rows(
                "quotas",
                &["Name", "Request", "Limit"],
                &[&["compute", "requests.cpu: 12/16, requests.memory: 40Gi/64Gi", "limits.memory: 60Gi/64Gi"]],
            )
            .rows("limits", &["Name", "Created At"], &[&["defaults", "2024-01-01T00:00:00Z"]])
            .rows("deployments", DEPLOYMENT_HEADERS, &[&["api", "3/3", "3", "3"], &["worker", "1/2", "2", "1"]])
            .rows("statefulsets", &["Name", "Ready"], &[&["search-main-nodes-green", "3/3"]])
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["api-7f6b4d-y1", "1/1", "Running", "0", "node-a"],
                    &["worker-5d9c7b-x2", "0/1", "ImagePullBackOff", "0", "node-b"],
                ],
            );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:config_storage/namespace.yaml\nbadges: [Active good]\nstats: Deployments 1/2 ready (warn) -> deployments · StatefulSets 1/1 ready (good) -> statefulsets · Pods 1/2 ready (bad) -> pods\n"),
            "{dump}"
        );
        let ids: Vec<&str> = page.sections.iter().map(|s| &*s.id).collect();
        assert_eq!(ids, ["metadata", "namespace", "quotas", "limits", "deployments", "statefulsets", "pods"]);
        assert_eq!(
            case.section("namespace"),
            "== namespace: Namespace (fields)\n  Phase: [Active good]\n  Finalizers: kubernetes\n"
        );
        assert_eq!(
            case.section("quotas"),
            "== quotas: Resource quotas (related) [1 neutral]\n  (ready) 1 neutral\n  [ neutral] compute  requests.cpu: 12/16, requests.memory: 40Gi/64Gi | limits.memory: 60Gi/64Gi\n  open: Resource quotas of namespace/team-search\n"
        );
        assert_eq!(
            case.section("deployments"),
            "== deployments: Deployments (related) [1/2 ready warn]\n  (ready) 1/2 ready warn\n  [1/2 warn] worker  1/2 | 2 | 1\n  [3/3 good] api  3/3 | 3 | 3\n  open: Deployments of namespace/team-search\n"
        );
        let pods = case.section("pods");
        assert!(pods.starts_with("== pods: Pods (related) [1/2 ready bad]\n  (ready) 1/2 ready bad\n  [ImagePullBackOff bad] worker-5d9c7b-x2"), "{pods}");
        // Every list is the namespace itself: one unfiltered watch each, scoped to it.
        for id in ["quotas", "limits", "deployments", "statefulsets", "daemonsets", "pods"] {
            assert_eq!(watches(&case, id), [(ns(), TableQuery::default())], "{id}");
        }
        assert_eq!(case.query("pods").limit, 10);
    }

    #[test]
    fn terminating_and_bare_namespaces() {
        let stuck = Case::of(patched(
            "namespace",
            json!({"metadata": {"deletionTimestamp": "2025-06-15T14:00:00Z"},
                "status": {"phase": "Terminating", "conditions": [
                    {"type": "NamespaceDeletionContentFailure", "status": "True", "reason": "ContentDeletionFailed", "message": "unable to delete widgets.example.com"},
                    {"type": "NamespaceFinalizersRemaining", "status": "True", "reason": "SomeFinalizersRemain", "message": "example.com/finalizer in 2 resource instances"}]}}),
        ));
        let dump = stuck.dump();
        assert!(dump.contains("badges: [Terminating warn]\n"), "{dump}");
        assert!(
            dump.contains("  Phase: [Terminating warn]\n  Finalizers: kubernetes\n  Deleted: @1749996000\n"),
            "{dump}"
        );
        assert!(dump.contains("  NamespaceDeletionContentFailure [True bad] ContentDeletionFailed unable to delete widgets.example.com\n"), "{dump}");
        // A cluster without quotas (the kinds are not even served here) hides those sections,
        // and empty workload lists are hidden; Pods always shows.
        let ids: Vec<String> = stuck.page().sections.iter().map(|s| s.id.to_string()).collect();
        assert_eq!(ids, ["metadata", "namespace", "pods", "conditions"]);

        let bare = Case::of(json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": "new"}}));
        let page = bare.page();
        assert!(page.diagnostics.is_empty(), "{}", bare.dump());
        assert_eq!(bare.section("namespace"), "== namespace: Namespace (fields)\n  Phase: -\n");
        assert_eq!(watches(&bare, "pods"), [(Scope::Namespace("new".into()), TableQuery::default())]);
        // Not allowed to list pods there: the section says so, the rest stays.
        let denied = Case::of(fixture("namespace")).state("pods", SetState::Forbidden("pods is forbidden".into()));
        assert!(denied.section("pods").contains("(forbidden: pods is forbidden)"), "{}", denied.section("pods"));
    }

    #[test]
    fn a_service_account_with_its_secrets_and_pods() {
        let case = Case::of(fixture("serviceaccount"))
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["api-7f6b4d-y1", "1/1", "Running", "0", "node-a"],
                    &["api-7f6b4d-y2", "0/1", "ImagePullBackOff", "0", "node-b"],
                ],
            )
            .rows(
                "pullsecrets",
                &["Name", "Type", "Data"],
                &[&["registry-credentials", "kubernetes.io/dockerconfigjson", "1"]],
            )
            .rows(
                "tokens",
                &["Name", "Type", "Data"],
                &[&["api-token-x7k2p", "kubernetes.io/service-account-token", "3"]],
            );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with("source: builtin:config_storage/serviceaccount.yaml\nbadges: \nstats: IAM role arn:aws:iam::123456789012:role/team-search-api (neutral) · Pods 1/2 ready (bad) -> pods\n"),
            "{dump}"
        );
        // The pull secret that does not exist is flagged on the link and in the list.
        assert_eq!(
            case.section("service-account"),
            "== service-account: Service account (fields)\n  Automount API token: No\n  Image pull secrets: ->registry-credentials (neutral), ->old-registry (warn)\n  Token secrets: ->api-token-x7k2p (neutral)\n"
        );
        assert_eq!(
            case.section("cloud-identity"),
            "== cloud-identity: Cloud identity (fields)\n  AWS IAM role: `arn:aws:iam::123456789012:role/team-search-api`\n"
        );
        let pulls = case.section("pullsecrets");
        assert!(pulls.contains("  [Not found warn] old-registry  \n"), "{pulls}");
        assert!(pulls.contains("registry-credentials  kubernetes.io/dockerconfigjson\n"), "{pulls}");
        let pods = case.section("pods");
        assert!(pods.starts_with("== pods: Pods (related) [1/2 ready bad]\n"), "{pods}");
        // Pods are selected on the server by the field the API indexes.
        assert_eq!(
            watches(&case, "pods"),
            [(
                ns(),
                TableQuery { field_selector: Some("spec.serviceAccountName=api".into()), ..TableQuery::default() }
            )]
        );
        assert_eq!(
            watches(&case, "pullsecrets"),
            [(ns(), by_name("registry-credentials")), (ns(), by_name("old-registry"))]
        );
    }

    #[test]
    fn a_bare_service_account() {
        let bare = Case::of(
            json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": "default", "namespace": "team-search"}}),
        );
        let page = bare.page();
        assert!(page.diagnostics.is_empty(), "{}", bare.dump());
        assert!(bare.dump().contains("badges: \nstats: \n"), "{}", bare.dump());
        // Nothing to say about the account itself; the pods running as it are still listed.
        assert_eq!(page.sections.iter().map(|s| &*s.id).collect::<Vec<_>>(), ["metadata", "pods"]);
        assert!(bare.query("pullsecrets").problem.is_some());
        assert!(bare.query("tokens").problem.is_some());
        let gke = Case::of(json!({"apiVersion": "v1", "kind": "ServiceAccount",
            "metadata": {"name": "w", "namespace": "x", "annotations": {"iam.gke.io/gcp-service-account": "w@proj.iam.gserviceaccount.com"}},
            "automountServiceAccountToken": true}));
        assert!(gke.section("service-account").contains("  Automount API token: Yes\n"));
        assert!(gke.section("cloud-identity").contains("  GCP service account: `w@proj.iam.gserviceaccount.com`\n"));
    }
}
