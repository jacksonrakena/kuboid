//! Pages for: Service, Ingress, EndpointSlice, NetworkPolicy.
//!
//! Definitions live in `networking/*.yaml`, fixtures in `../fixtures/networking/*.json`. The
//! hooks here add what the format cannot say: badges that compare values (headless, pending
//! load balancer, nothing ready), the Ingress rules table (host of the rule next to each of
//! its paths) and the NetworkPolicy rules (peers and ports that read differently depending on
//! which of their fields are set).

use serde_json::Value as Json;

use crate::format::cell_text;
use crate::object::KubeObject;
use crate::pages::model::limits;
use crate::pages::registry::Builtin;
use crate::pages::related::selector_requirements;
use crate::pages::{
    Badge, DataTable, Field, Message, NameRef, Page, PageContext, RelatedData, RelatedQuery, RelatedSet, Section,
    SectionBody, Stat, Tone, TypeRef, Value, builtin,
};

pub(super) fn pages() -> Vec<Builtin> {
    vec![
        Builtin::yaml("networking/service.yaml", include_str!("networking/service.yaml")).extend(service),
        Builtin::yaml("networking/ingress.yaml", include_str!("networking/ingress.yaml"))
            .queries(ingress_queries)
            .extend(ingress),
        Builtin::yaml("networking/endpointslice.yaml", include_str!("networking/endpointslice.yaml"))
            .extend(endpoint_slice),
        Builtin::yaml("networking/networkpolicy.yaml", include_str!("networking/networkpolicy.yaml"))
            .extend(network_policy),
    ]
}

fn list<'a>(value: &'a Json, pointer: &str) -> &'a [Json] {
    value.pointer(pointer).and_then(Json::as_array).map_or(&[], Vec::as_slice)
}

fn string<'a>(value: &'a Json, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Json::as_str).filter(|text| !text.is_empty())
}

/// A port as an API field holds it: a number or a name.
fn port_text(value: Option<&Json>) -> Option<String> {
    match value? {
        Json::Number(n) => Some(n.to_string()),
        Json::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------------------------

fn service(obj: &KubeObject, related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let service = obj.value();
    let ty = string(service, "/spec/type").unwrap_or("ClusterIP");
    if string(service, "/spec/clusterIP") == Some("None") {
        page.push_badge(
            Badge::new("Headless", Tone::Neutral)
                .tooltip("No cluster IP: DNS answers with the addresses of the pods themselves"),
        );
    }
    match ty {
        "LoadBalancer" => {
            let address = list(service, "/status/loadBalancer/ingress")
                .iter()
                .find_map(|entry| string(entry, "/hostname").or_else(|| string(entry, "/ip")));
            match address {
                Some(address) => page.header.stats.push(Stat {
                    label: "Address".into(),
                    value: address.into(),
                    tone: Tone::Neutral,
                    section: Some("load-balancer".into()),
                    link: None,
                }),
                None => {
                    page.push_badge(
                        Badge::new("Load balancer pending", Tone::Warn)
                            .tooltip("The cloud provider has not assigned an address yet"),
                    );
                    page.fill_slot(
                        "pending",
                        SectionBody::Message(Message {
                            tone: Tone::Warn,
                            title: "Waiting for a load balancer address".into(),
                            detail: Some(
                                "The Service has no address in status.loadBalancer yet. The events of the Service \
                                 say why when provisioning fails."
                                    .into(),
                            ),
                        }),
                    );
                }
            }
        }
        "ExternalName" => {
            if let Some(name) = string(service, "/spec/externalName") {
                page.header.stats.push(Stat {
                    label: "External name".into(),
                    value: name.into(),
                    tone: Tone::Neutral,
                    section: None,
                    link: None,
                });
            }
        }
        _ => {}
    }
    // A selector that finds nothing ready: the Service answers nobody.
    if let Some(pods) = related.get("pods").filter(|pods| pods.is_ready()) {
        if pods.rows.is_empty() {
            page.push_badge(
                Badge::new("No pods match", Tone::Warn)
                    .tooltip("No pod in the namespace has the labels of the selector"),
            );
        } else if serving_pods(pods) == Some(0) {
            // A Service that publishes the addresses of pods that are not ready (the discovery
            // Service of a StatefulSet or an operator) has endpoints all the same.
            page.push_badge(match service.pointer("/spec/publishNotReadyAddresses").and_then(Json::as_bool) {
                Some(true) => Badge::new("Pods not ready", Tone::Info).tooltip(
                    "None of the selected pods is ready; their addresses are published all the same \
                     (publishNotReadyAddresses)",
                ),
                _ => Badge::new("No ready pods", Tone::Bad)
                    .tooltip("None of the selected pods is ready: the Service has no endpoint to send traffic to"),
            });
        }
    }
}

/// How many of the pods can take traffic: every container ready (`2/2`). A pod that ran to
/// completion (`0/1 Completed`) is healthy and serves nobody. `None` when the table has no
/// `Ready` column to read.
fn serving_pods(pods: &RelatedSet) -> Option<usize> {
    let ready = |row: &&crate::types::Row| {
        let text = pods.cell(row, "Ready").map(|cell| cell_text(cell, 0))?;
        let (have, want) = text.trim().split_once('/')?;
        Some(have.trim().parse::<u32>().ok()? > 0 && have.trim() == want.trim())
    };
    pods.rows.iter().map(ready).try_fold(0, |count, ready| Some(count + usize::from(ready?)))
}

// ---------------------------------------------------------------------------------------------
// Ingress
// ---------------------------------------------------------------------------------------------

/// The default backend is looked up together with the backends of the rules.
// The signature is `QueriesFn`'s.
#[allow(clippy::ptr_arg)]
fn ingress_queries(obj: &KubeObject, _cx: &PageContext, queries: &mut Vec<RelatedQuery>) {
    let Some(default) = string(obj.value(), "/spec/defaultBackend/service/name") else { return };
    let Some(query) = queries.iter_mut().find(|query| &*query.id == "services") else { return };
    let names = &mut query.select.names;
    if names.iter().any(|known| *known.name == *default) {
        return;
    }
    if names.is_empty() {
        // "Nothing is referenced" by the rules; the default backend is.
        query.problem = None;
    }
    if names.len() < limits::MAX_NAMES {
        names.push(NameRef { name: default.into(), uid: None });
    } else {
        query.dropped_names += 1;
    }
}

fn ingress(obj: &KubeObject, related: &RelatedData, cx: &PageContext, page: &mut Page) {
    let ingress = obj.value();
    let service_link = |name: &str| {
        let mut link = builtin::link_to(cx.types, &TypeRef::new("", "Service"), obj.namespace(), name);
        link.tone = link.target.as_ref().and_then(|target| builtin::live_tone(related, target));
        Value::Link(link)
    };
    // A `tls` entry without hosts stands for the controller's wildcard host and covers every
    // rule; a rule without a host takes whatever certificate there is.
    let tls = list(ingress, "/spec/tls");
    let covers_all = tls.iter().any(|tls| list(tls, "/hosts").is_empty());
    let tls_hosts: Vec<&str> = tls.iter().flat_map(|tls| list(tls, "/hosts")).filter_map(Json::as_str).collect();
    let secured = |host: Option<&str>| {
        let covered = match host {
            _ if tls.is_empty() => false,
            Some(host) => covers_all || tls_hosts.iter().any(|pattern| host_matches(pattern, host)),
            None => true,
        };
        if covered { Value::badge("TLS", Tone::Good) } else { Value::Missing }
    };
    let mut rows: Vec<Vec<Value>> = Vec::new();
    for rule in list(ingress, "/spec/rules") {
        let host = string(rule, "/host");
        let host_cell = || host.map_or_else(|| Value::text("*"), Value::mono);
        let paths = list(rule, "/http/paths");
        if paths.is_empty() {
            // A host without paths: everything goes to the default backend.
            rows.push(vec![host_cell(), Value::Missing, Value::Missing, Value::Missing, Value::Missing, secured(host)]);
        }
        for path in paths {
            let (backend, port) = match string(path, "/backend/service/name") {
                Some(name) => {
                    let port = path.pointer("/backend/service/port");
                    let port =
                        port.and_then(|port| port_text(port.get("number")).or_else(|| port_text(port.get("name"))));
                    (service_link(name), port.map_or(Value::Missing, Value::text))
                }
                None => match (string(path, "/backend/resource/kind"), string(path, "/backend/resource/name")) {
                    (Some(kind), Some(name)) => (Value::mono(format!("{kind}/{name}")), Value::Missing),
                    _ => (Value::Missing, Value::Missing),
                },
            };
            rows.push(vec![
                host_cell(),
                Value::mono(string(path, "/path").unwrap_or("/")),
                Value::optional(string(path, "/pathType")),
                backend,
                port,
                secured(host),
            ]);
        }
    }
    if !rows.is_empty() {
        let titles = ["Host", "Path", "Path type", "Service", "Port", "TLS"];
        page.fill_slot("rules", SectionBody::Table(DataTable::sized(&titles, Some(0), rows, "No rules")));
    } else if string(ingress, "/spec/defaultBackend/service/name").is_none() {
        page.fill_slot(
            "rules",
            SectionBody::Message(Message {
                tone: Tone::Warn,
                title: "No rules and no default backend".into(),
                detail: Some("This Ingress routes nothing.".into()),
            }),
        );
    }
}

/// Whether the TLS host `pattern` (maybe `*.example.com`) covers `host`. A wildcard stands for
/// exactly one DNS label, as in the Ingress API.
fn host_matches(pattern: &str, host: &str) -> bool {
    if pattern.eq_ignore_ascii_case(host) {
        return true;
    }
    let (Some(suffix), Some((_, rest))) = (pattern.strip_prefix("*."), host.split_once('.')) else { return false };
    suffix.eq_ignore_ascii_case(rest)
}

// ---------------------------------------------------------------------------------------------
// EndpointSlice
// ---------------------------------------------------------------------------------------------

fn endpoint_slice(obj: &KubeObject, _related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let endpoints = list(obj.value(), "/endpoints");
    let total = endpoints.len();
    // `ready` unset means ready (the API says to read it so).
    let ready =
        endpoints.iter().filter(|e| e.pointer("/conditions/ready").and_then(Json::as_bool) != Some(false)).count();
    let terminating =
        endpoints.iter().filter(|e| e.pointer("/conditions/terminating").and_then(Json::as_bool) == Some(true)).count();
    let badge = match (ready, total) {
        (_, 0) => Badge::new("No endpoints", Tone::Warn).tooltip("The slice lists no address"),
        (0, _) => Badge::new(format!("0/{total} ready"), Tone::Bad).tooltip("No endpoint of this slice is ready"),
        (ready, total) if ready < total => Badge::new(format!("{ready}/{total} ready"), Tone::Warn),
        _ => Badge::new(format!("{ready}/{total} ready"), Tone::Good),
    };
    page.header.badges.insert(0, badge);
    if terminating > 0 {
        page.push_badge(Badge::new(format!("{terminating} terminating"), Tone::Warn));
    }
}

// ---------------------------------------------------------------------------------------------
// NetworkPolicy
// ---------------------------------------------------------------------------------------------

/// A LabelSelector as `kubectl` writes it; `None` for one that selects everything.
fn selector_text(selector: Option<&Json>) -> Result<Option<String>, String> {
    let Some(selector) = selector.filter(|selector| !selector.is_null()) else { return Ok(None) };
    let requirements = selector_requirements(selector)?;
    Ok((!requirements.is_empty()).then(|| requirements.join(", ")))
}

/// One peer of a rule (`from` / `to` entry) in words.
fn peer_text(peer: &Json) -> String {
    if let Some(cidr) = string(peer, "/ipBlock/cidr") {
        let except: Vec<&str> = list(peer, "/ipBlock/except").iter().filter_map(Json::as_str).collect();
        return if except.is_empty() { cidr.to_owned() } else { format!("{cidr} except {}", except.join(", ")) };
    }
    let words = |selector: Option<&Json>, all: &str, some: &str| match selector_text(selector) {
        Ok(None) => all.to_owned(),
        Ok(Some(text)) => format!("{some} {text}"),
        Err(_) => format!("{some} (invalid selector)"),
    };
    match (peer.get("podSelector"), peer.get("namespaceSelector")) {
        (Some(pods), None) => words(Some(pods), "All pods in this namespace", "Pods"),
        (None, Some(namespaces)) => words(Some(namespaces), "All namespaces", "Namespaces"),
        (Some(pods), Some(namespaces)) => format!(
            "{} in {}",
            words(Some(pods), "All pods", "Pods"),
            words(Some(namespaces), "all namespaces", "namespaces")
        ),
        (None, None) => "Unknown peer".to_owned(),
    }
}

/// `TCP 8080`, `UDP 53`, `TCP 8000-9000`, `TCP http`, or just the protocol for every port.
fn policy_port_text(port: &Json) -> String {
    let protocol = string(port, "/protocol").unwrap_or("TCP");
    match (port_text(port.get("port")), port.get("endPort").and_then(Json::as_i64)) {
        (Some(from), Some(to)) => format!("{protocol} {from}-{to}"),
        (Some(port), None) => format!("{protocol} {port}"),
        (None, _) => format!("{protocol} (all ports)"),
    }
}

struct Direction {
    /// `ingress` / `egress`: the field of the spec and the slot of the page.
    key: &'static str,
    policy_type: &'static str,
    label: &'static str,
    peers_field: &'static str,
    peers_title: &'static str,
    traffic: &'static str,
}

const DIRECTIONS: [Direction; 2] = [
    Direction {
        key: "ingress",
        policy_type: "Ingress",
        label: "Inbound",
        peers_field: "from",
        peers_title: "From",
        traffic: "inbound traffic to",
    },
    Direction {
        key: "egress",
        policy_type: "Egress",
        label: "Outbound",
        peers_field: "to",
        peers_title: "To",
        traffic: "outbound traffic from",
    },
];

/// Whether the policy restricts this direction: as `policyTypes` says, else Ingress always and
/// Egress when there are egress rules (the API's default).
fn covers(spec: Option<&Json>, direction: &Direction) -> bool {
    let types = spec.and_then(|spec| spec.get("policyTypes")).and_then(Json::as_array).filter(|t| !t.is_empty());
    match types {
        Some(types) => types.iter().any(|t| t.as_str() == Some(direction.policy_type)),
        None => direction.key == "ingress" || spec.and_then(|spec| spec.get("egress")).is_some(),
    }
}

fn network_policy(obj: &KubeObject, related: &RelatedData, _cx: &PageContext, page: &mut Page) {
    let spec = obj.value().get("spec");
    let selector = selector_text(spec.and_then(|spec| spec.get("podSelector")));
    let mut fields = vec![Field::new(
        "Applies to",
        match &selector {
            Ok(None) => Value::text("Every pod in the namespace"),
            Ok(Some(text)) => Value::mono(format!("Pods {text}")),
            Err(reason) => Value::badge(format!("Invalid pod selector: {reason}"), Tone::Bad),
        },
    )];
    for direction in &DIRECTIONS {
        let rules = spec.map_or(&[][..], |spec| list(spec, &format!("/{}", direction.key)));
        if !covers(spec, direction) {
            fields.push(Field::new(direction.label, Value::text("Not restricted by this policy")));
            continue;
        }
        // A rule without peers allows every peer; without ports, every port.
        let peers = |rule: &Json| list(rule, &format!("/{}", direction.peers_field)).to_vec();
        let open = rules.iter().any(|rule| peers(rule).is_empty() && list(rule, "/ports").is_empty());
        let (summary, badge) = if rules.is_empty() {
            (
                Value::badge("All denied", Tone::Warn),
                Some(Badge::new(format!("Denies all {}", direction.key), Tone::Warn)),
            )
        } else if open {
            (
                Value::badge("All allowed", Tone::Neutral),
                Some(Badge::new(format!("Allows all {}", direction.key), Tone::Neutral)),
            )
        } else {
            let plural = if rules.len() == 1 { "rule" } else { "rules" };
            (
                Value::text(format!("Allowed by {} {plural}", rules.len())),
                Some(Badge::new(direction.policy_type, Tone::Neutral)),
            )
        };
        fields.push(Field::new(direction.label, summary));
        if let Some(badge) = badge {
            let what = format!("This policy restricts {} the selected pods", direction.traffic);
            page.push_badge(badge.tooltip(what));
        }
        let rows: Vec<Vec<Value>> = rules
            .iter()
            .enumerate()
            .map(|(at, rule)| {
                let peers = peers(rule);
                let ports = list(rule, "/ports");
                let cap = |items: Vec<Value>, total: usize| {
                    let mut items = items;
                    if total > limits::MAX_LIST_ITEMS {
                        items.push(Value::text(format!("+{}", total - limits::MAX_LIST_ITEMS)));
                    }
                    Value::List(items)
                };
                vec![
                    Value::text((at + 1).to_string()),
                    if peers.is_empty() {
                        Value::text("Anywhere")
                    } else {
                        cap(
                            peers
                                .iter()
                                .take(limits::MAX_LIST_ITEMS)
                                .map(|peer| Value::text(peer_text(peer)))
                                .collect(),
                            peers.len(),
                        )
                    },
                    if ports.is_empty() {
                        Value::text("All ports")
                    } else {
                        cap(
                            ports
                                .iter()
                                .take(limits::MAX_LIST_ITEMS)
                                .map(|port| Value::mono(policy_port_text(port)))
                                .collect(),
                            ports.len(),
                        )
                    },
                ]
            })
            .collect();
        let empty = format!("No rules: all {} the selected pods is denied", direction.traffic);
        let table = DataTable::sized(&["Rule", direction.peers_title, "Ports"], Some(1), rows, &empty);
        page.fill_slot(direction.key, SectionBody::Table(table));
    }
    page.fill_slot("policy", SectionBody::Fields(fields));

    // The pods the policy applies to.
    match &selector {
        Ok(None) => {
            let namespace = obj.namespace().unwrap_or("the namespace");
            let message = Message {
                tone: Tone::Info,
                title: format!("Applies to every pod in {namespace}").into(),
                detail: Some("The pod selector is empty, so the pods are not listed here.".into()),
            };
            page.insert_after("egress", Section::new("all-pods", "Affected pods", SectionBody::Message(message)));
        }
        Ok(Some(_)) => {
            if related.get("pods").is_some_and(|pods| pods.is_ready() && pods.rows.is_empty()) {
                page.push_badge(
                    Badge::new("No pods match", Tone::Warn).tooltip(
                        "No pod in the namespace has the labels of the pod selector: the policy has no effect",
                    ),
                );
            }
        }
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value as Json, json};

    use super::*;
    use crate::pages::testing::Case;

    fn fixture(name: &str) -> Json {
        let text = match name {
            "service-web" => include_str!("../fixtures/networking/service-web.json"),
            "service-headless" => include_str!("../fixtures/networking/service-headless.json"),
            "ingress-shop" => include_str!("../fixtures/networking/ingress-shop.json"),
            "endpointslice-web" => include_str!("../fixtures/networking/endpointslice-web.json"),
            "networkpolicy-api" => include_str!("../fixtures/networking/networkpolicy-api.json"),
            other => panic!("no fixture {other}"),
        };
        serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    const POD_HEADERS: &[&str] = &["Name", "Ready", "Status", "IP", "Node"];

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

    fn patched(name: &str, patch: Json) -> Json {
        let mut value = fixture(name);
        merge(&mut value, &patch);
        value
    }

    fn ids(page: &Page) -> Vec<&str> {
        page.sections.iter().map(|section| &*section.id).collect()
    }

    // -- Service -----------------------------------------------------------------------------

    #[test]
    fn a_load_balancer_service_with_ready_pods() {
        let case = Case::of(fixture("service-web"))
            .rows(
                "pods",
                POD_HEADERS,
                &[
                    &["web-7f6b4d-a1", "1/1", "Running", "10.4.1.17", "node-a"],
                    &["web-7f6b4d-b2", "1/1", "Running", "10.4.2.9", "node-b"],
                ],
            )
            .rows(
                "slices",
                &["Name", "AddressType", "Ports", "Endpoints"],
                &[&["web-x7k2p", "IPv4", "8080,8443", "10.4.1.17,10.4.2.9"]],
            )
            .rows(
                "ingresses",
                &["Name", "Class", "Hosts", "Address"],
                &[&["shop", "nginx", "shop.example.com", "203.0.113.10"]],
            );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:networking/service.yaml\nbadges: [LoadBalancer neutral]\nstats: Cluster IP 172.20.14.7 (neutral) · Ports 80, 443 (neutral) · Pods 2/2 ready (good) -> pods · Address a1b2c3.elb.us-west-2.amazonaws.com (neutral) -> load-balancer\n"
            ),
            "{dump}"
        );
        assert_eq!(ids(&page), ["metadata", "service", "ports", "load-balancer", "pods", "slices", "ingresses"]);
        assert_eq!(
            case.section("service"),
            "== service: Service (fields)\n  Type: LoadBalancer\n  Cluster IP: `172.20.14.7`\n  Selector: app.kubernetes.io/name=web\n  Session affinity: None\n  Internal traffic policy: Cluster\n  External traffic policy: Local\n  IP families: IPv4\n  IP family policy: SingleStack\n  Load balancer source ranges: `10.0.0.0/8, 192.168.0.0/16`\n  Allocate node ports: Yes\n  Health check node port: 32011\n"
        );
        assert_eq!(
            case.section("ports"),
            "== ports: Ports (table)\n  | Name | Port | Protocol | Target port | Node port | App protocol |\n  | `http` | 80 | TCP | 8080 | 31080 | - |\n  | `https` | 443 | TCP | tls | 31443 | https |\n"
        );
        assert_eq!(
            case.section("load-balancer"),
            "== load-balancer: Load balancer (table)\n  | IP | Hostname* | Mode | Ports | Port errors |\n  | - | `a1b2c3.elb.us-west-2.amazonaws.com` | - | 80, 443 | - |\n"
        );
        let pods = case.section("pods");
        assert!(pods.starts_with("== pods: Pods (related) [2/2 ready good]\n"), "{pods}");
        assert!(pods.contains("  [Running good] web-7f6b4d-a1  1/1 | Running | 10.4.1.17 | node-a\n"), "{pods}");
        assert!(pods.ends_with("  open: Pods of service/web\n"), "{pods}");
        assert_eq!(
            case.section("slices"),
            "== slices: Endpoint slices (related) [1 neutral]\n  (ready) 1 neutral\n  [ neutral] web-x7k2p  IPv4 | 8080,8443 | 10.4.1.17,10.4.2.9\n  open: Endpoint slices of service/web\n"
        );
        // The Ingresses are the namespace's, and the title says so; they start collapsed.
        let ingresses = case.section("ingresses");
        assert!(
            ingresses.starts_with("== ingresses: Ingresses in this namespace (related) [1 neutral] collapsed\n"),
            "{ingresses}"
        );
        assert!(ingresses.contains("shop  nginx | shop.example.com | 203.0.113.10\n"), "{ingresses}");
    }

    #[test]
    fn the_queries_of_a_service() {
        use crate::types::{Scope, TableQuery};
        let case = Case::of(fixture("service-web"));
        let ids: Vec<String> = case.queries().iter().map(|q| q.id.to_string()).collect();
        assert_eq!(ids, ["pods", "slices", "ingresses"]);
        let types = crate::pages::testing::types();
        let watches = |id: &str| {
            let query = case.query(id);
            query.watches(crate::pages::resolve_type(&types, &query.target).expect("served"))
        };
        let ns = Scope::Namespace("team-search".into());
        let selected =
            |selector: &str| TableQuery { label_selector: Some(selector.to_owned()), ..TableQuery::default() };
        assert_eq!(watches("pods"), [(ns.clone(), selected("app.kubernetes.io/name=web"))]);
        assert_eq!(watches("slices"), [(ns.clone(), selected("kubernetes.io/service-name=web"))]);
        assert_eq!(watches("ingresses"), [(ns, TableQuery::default())]);
        assert!(case.query("pods").header && !case.query("slices").header && !case.query("ingresses").header);
    }

    #[test]
    fn a_service_nothing_answers_for() {
        // Pods exist but none is ready, and the cloud has not given the load balancer an address.
        let pending = patched("service-web", json!({"status": {"loadBalancer": {"ingress": null}}}));
        let case = Case::of(pending).rows(
            "pods",
            POD_HEADERS,
            &[
                &["web-7f6b4d-a1", "0/1", "CrashLoopBackOff", "10.4.1.17", "node-a"],
                &["web-7f6b4d-b2", "0/1", "Pending", "", ""],
            ],
        );
        let dump = case.dump();
        assert!(
            dump.contains("badges: [LoadBalancer neutral] [Load balancer pending warn] [No ready pods bad]\n"),
            "{dump}"
        );
        assert!(dump.contains("Pods 0/2 ready (bad) -> pods\n"), "{dump}");
        assert!(!dump.contains("Address "), "{dump}");
        assert!(
            case.section("pending")
                .starts_with("== pending: Load balancer (message)\n  warn: Waiting for a load balancer address\n"),
            "{dump}"
        );
        assert_eq!(case.section("load-balancer"), "", "no empty table next to the message");
        let pods = case.section("pods");
        assert!(
            pods.contains("  [CrashLoopBackOff bad] web-7f6b4d-a1  0/1 | CrashLoopBackOff | 10.4.1.17 | node-a\n"),
            "{pods}"
        );

        // A Service that publishes the addresses of pods that are not ready has endpoints:
        // it is not broken while its pods start (a StatefulSet's discovery Service).
        let discovery = patched("service-web", json!({"spec": {"publishNotReadyAddresses": true}}));
        let case =
            Case::of(discovery).rows("pods", POD_HEADERS, &[&["web-0", "0/1", "Running", "10.4.1.17", "node-a"]]);
        let page = case.page();
        let badge = page.header.badges.iter().find(|badge| &*badge.text == "Pods not ready");
        assert_eq!(badge.map(|badge| badge.tone), Some(Tone::Info), "{}", case.dump());
        assert!(!case.dump().contains("No ready pods"), "{}", case.dump());
        // Pods that ran to completion are healthy and serve nobody.
        let finished = Case::of(fixture("service-web")).rows(
            "pods",
            POD_HEADERS,
            &[&["job-a", "0/1", "Completed", "10.4.1.18", "node-a"]],
        );
        assert!(finished.dump().contains("[No ready pods bad]"), "{}", finished.dump());
        // One pod that serves is enough.
        let serving = Case::of(fixture("service-web")).rows(
            "pods",
            POD_HEADERS,
            &[&["job-a", "0/1", "Completed", "", ""], &["web-1", "1/1", "Running", "10.4.1.19", "node-a"]],
        );
        assert!(!serving.dump().contains("ready pods"), "{}", serving.dump());

        // The selector matches no pod at all.
        let dump = Case::of(fixture("service-web")).dump();
        assert!(dump.contains("badges: [LoadBalancer neutral] [No pods match warn]\n"), "{dump}");
        // While the pods are still loading nothing is claimed.
        let dump = Case::of(fixture("service-web")).loading().dump();
        assert!(dump.contains("badges: [LoadBalancer neutral]\n"), "{dump}");
        // Pods that cannot be listed are not "no pods".
        let forbidden = Case::of(fixture("service-web"))
            .state("pods", crate::pages::SetState::Forbidden("pods is forbidden".into()));
        assert!(forbidden.dump().contains("badges: [LoadBalancer neutral]\n"), "{}", forbidden.dump());
        assert!(forbidden.section("pods").contains("(forbidden: pods is forbidden)"), "{}", forbidden.section("pods"));
    }

    #[test]
    fn headless_external_and_minimal_services() {
        let case = Case::of(fixture("service-headless")).rows(
            "pods",
            POD_HEADERS,
            &[&["search-main-masters-0", "1/1", "Running", "10.4.1.3", "node-a"]],
        );
        let dump = case.dump();
        assert!(dump.contains("badges: [ClusterIP neutral] [Headless neutral]\n"), "{dump}");
        assert!(
            dump.contains(
                "stats: Cluster IP None (neutral) · Ports 9200, 9300 (neutral) · Pods 1/1 ready (good) -> pods\n"
            ),
            "{dump}"
        );
        assert!(case.section("service").contains("  Publish not-ready addresses: [Yes info]\n"), "{dump}");
        assert_eq!(
            case.query("pods").select.labels.as_deref(),
            Some("opster.io/opensearch-cluster=search-main,opster.io/opensearch-nodepool=masters")
        );

        // ExternalName: no selector, so no pods are looked up and no pods section is shown.
        let external = json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "billing-db", "namespace": "team-search", "uid": "u"},
            "spec": {"type": "ExternalName", "externalName": "db.billing.example.com"}
        });
        let case = Case::of(external);
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.contains("badges: [ExternalName neutral]\nstats: External name db.billing.example.com (neutral)\n"),
            "{dump}"
        );
        assert_eq!(case.query("pods").problem.as_deref(), Some("The object has no selector"));
        assert_eq!(ids(&page), ["metadata", "service", "ports"]);
        assert_eq!(
            case.section("service"),
            "== service: Service (fields)\n  Type: ExternalName\n  External name: `db.billing.example.com`\n  Selector: -\n"
        );
        assert_eq!(
            case.section("ports"),
            "== ports: Ports (table)\n  | Name | Port | Protocol | Target port | Node port | App protocol |\n  (No ports)\n"
        );

        // Nothing but a name: still a page, nothing looked up by a guessed selector.
        let bare = Case::of(json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "x"}}));
        let dump = bare.dump();
        assert!(dump.contains("badges: [ClusterIP neutral]\nstats: \n"), "{dump}");
        assert!(bare.queries().iter().all(|query| query.problem.is_some()), "{dump}");
        // Odd types where lists and maps are expected do not panic.
        let odd = json!({
            "apiVersion": "v1", "kind": "Service", "metadata": {"name": "odd", "namespace": "team-search"},
            "spec": {"type": 7, "ports": "http", "selector": ["a"], "clusterIPs": {}},
            "status": {"loadBalancer": {"ingress": "soon"}}
        });
        let odd = Case::of(odd);
        assert!(odd.dump().contains("== service: Service (fields)\n"), "{}", odd.dump());
        assert!(odd.query("pods").problem.is_some());
    }

    // -- Ingress -----------------------------------------------------------------------------

    const SERVICE_HEADERS: &[&str] = &["Name", "Type", "Cluster-IP", "Port(s)"];

    #[test]
    fn an_ingress_with_rules_tls_and_a_default_backend() {
        let case = Case::of(fixture("ingress-shop"))
            .rows(
                "services",
                SERVICE_HEADERS,
                &[&["web", "ClusterIP", "172.20.14.7", "80/TCP"], &["fallback", "ClusterIP", "172.20.3.3", "80/TCP"]],
            )
            .rows("secrets", &["Name", "Type", "Data"], &[&["shop-tls", "kubernetes.io/tls", "2"]])
            .rows("class", &["Name", "Controller"], &[&["nginx", "k8s.io/ingress-nginx"]]);
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:networking/ingress.yaml\nbadges: [Address assigned good] [TLS neutral]\nstats: Class nginx (neutral) · Hosts shop.example.com, v2.api.example.com, legacy.example.com (neutral) · Address 203.0.113.10 (neutral) · Backend services 2/3 ready (warn) -> services\n"
            ),
            "{dump}"
        );
        assert_eq!(ids(&page), ["metadata", "ingress", "rules", "tls", "load-balancer", "services", "secrets"]);
        assert_eq!(
            case.section("ingress"),
            "== ingress: Ingress (fields)\n  Class: ->nginx (neutral)\n  Default backend: ->fallback (neutral)\n  Default backend port: 80\n"
        );
        // `api` does not exist: its links are flagged in the rules and it is listed as not found.
        assert_eq!(
            case.section("rules"),
            "== rules: Rules (table)\n  | Host* | Path | Path type | Service | Port | TLS |\n  | `shop.example.com` | `/` | Prefix | ->web (neutral) | 80 | [TLS good] |\n  | `shop.example.com` | `/api` | Prefix | ->api (warn) | http | [TLS good] |\n  | `v2.api.example.com` | `/` | ImplementationSpecific | ->api (warn) | 8080 | [TLS good] |\n  | * | `/assets` | Exact | `StorageBucket/static` | - | [TLS good] |\n  | `legacy.example.com` | - | - | - | - | - |\n"
        );
        assert_eq!(
            case.section("tls"),
            "== tls: TLS (table)\n  | Hosts* | Secret |\n  | shop.example.com, *.api.example.com | ->shop-tls (neutral) |\n"
        );
        assert_eq!(
            case.section("load-balancer"),
            "== load-balancer: Load balancer (table)\n  | IP | Hostname* | Ports | Port errors |\n  | `203.0.113.10` | - | - | - |\n  | `203.0.113.11` | - | 443 | PortConflict |\n"
        );
        let services = case.section("services");
        assert!(services.starts_with("== services: Backend services (related) [2/3 ready warn]\n"), "{services}");
        assert!(services.contains("  [Not found warn] api  "), "{services}");
        assert!(services.contains("web  ClusterIP | 172.20.14.7 | 80/TCP\n"), "{services}");
        assert!(case.section("secrets").contains("shop-tls  kubernetes.io/tls\n"), "{dump}");
    }

    #[test]
    fn the_queries_of_an_ingress() {
        let case = Case::of(fixture("ingress-shop"));
        let names = |id: &str| -> Vec<String> {
            case.query(id).select.names.iter().map(|name| name.name.to_string()).collect()
        };
        // Each backend once, the default backend last.
        assert_eq!(names("services"), ["web", "api", "fallback"]);
        assert_eq!(names("secrets"), ["shop-tls"]);
        assert_eq!(names("class"), ["nginx"]);
        assert_eq!(case.query("class").scope, crate::pages::QueryScope::Cluster);

        // Only a default backend: it alone is looked up.
        let only_default = json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "catch-all", "namespace": "team-search", "uid": "u"},
            "spec": {"defaultBackend": {"service": {"name": "web", "port": {"name": "http"}}}}
        });
        let case =
            Case::of(only_default).rows("services", SERVICE_HEADERS, &[&["web", "ClusterIP", "172.20.14.7", "80/TCP"]]);
        let query = case.query("services");
        assert_eq!((query.problem.as_deref(), query.select.names.len()), (None, 1));
        let dump = case.dump();
        assert!(dump.contains("badges: [No address warn]\n"), "{dump}");
        assert_eq!(
            case.section("ingress"),
            "== ingress: Ingress (fields)\n  Default backend: ->web (neutral)\n  Default backend port: `http`\n"
        );
        assert_eq!(case.section("rules"), "", "no rules table without rules");
        assert!(case.section("services").contains("web  ClusterIP"), "{dump}");

        // More backends than a page looks up by name: the rest are counted, never dropped silently.
        let paths: Vec<Json> = (0..10)
            .map(|n| json!({"path": format!("/{n}"), "backend": {"service": {"name": format!("svc-{n}"), "port": {"number": 80}}}}))
            .collect();
        let many = json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "wide", "namespace": "team-search", "uid": "u"},
            "spec": {"defaultBackend": {"service": {"name": "fallback"}}, "rules": [{"host": "a.example.com", "http": {"paths": paths}}]}
        });
        let case = Case::of(many);
        let query = case.query("services");
        assert_eq!((query.select.names.len(), query.dropped_names), (limits::MAX_NAMES, 3));
        let rules = case.page();
        let Some(SectionBody::Table(table)) = rules.section("rules").map(|section| &section.body) else {
            panic!("no rules table: {}", case.dump());
        };
        assert_eq!(table.rows.len(), 10);
    }

    #[test]
    fn tls_without_hosts_covers_every_rule() {
        // `tls: [{secretName}]` with no hosts is the controller's wildcard certificate.
        let ingress = |tls: Json| {
            Case::of(json!({
                "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
                "metadata": {"name": "wild", "namespace": "team-search"},
                "spec": {"tls": tls, "rules": [
                    {"host": "a.example.com", "http": {"paths": [{"path": "/", "pathType": "Prefix",
                        "backend": {"service": {"name": "web", "port": {"number": 80}}}}]}},
                    {"http": {"paths": [{"path": "/any", "pathType": "Prefix",
                        "backend": {"service": {"name": "web", "port": {"number": 80}}}}]}}]}
            }))
        };
        let tls_column = |case: &Case| -> Vec<String> {
            let rules = case.section("rules");
            rules
                .lines()
                .skip(2)
                .map(|line| line.rsplit(" | ").next().unwrap_or("").trim_end_matches(" |").to_owned())
                .collect()
        };
        assert_eq!(tls_column(&ingress(json!([{"secretName": "wild"}]))), ["[TLS good]", "[TLS good]"]);
        assert_eq!(tls_column(&ingress(json!([{"secretName": "wild", "hosts": []}]))), ["[TLS good]", "[TLS good]"]);
        // Hosts that name another host cover only the rule without one.
        assert_eq!(tls_column(&ingress(json!([{"secretName": "b", "hosts": ["b.example.com"]}]))), ["-", "[TLS good]"]);
        assert_eq!(tls_column(&ingress(json!([]))), ["-", "-"]);
    }

    #[test]
    fn an_ingress_that_routes_nothing_and_odd_ingresses() {
        let bare = Case::of(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "empty", "namespace": "team-search"}
        }));
        let page = bare.page();
        let dump = bare.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(dump.contains("badges: [No address warn]\nstats: \n"), "{dump}");
        assert_eq!(
            bare.section("rules"),
            "== rules: Rules (message)\n  warn: No rules and no default backend\n  This Ingress routes nothing.\n"
        );
        assert_eq!(ids(&page), ["metadata", "rules"]);

        // The class named only by the legacy annotation; a hostname as the address.
        let legacy = json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "old", "namespace": "team-search", "annotations": {"kubernetes.io/ingress.class": "alb"}},
            "spec": {"rules": [{"host": "old.example.com", "http": {"paths": [{"backend": {"service": {"name": "web"}}}]}}]},
            "status": {"loadBalancer": {"ingress": [{"hostname": "k8s-old.elb.amazonaws.com"}]}}
        });
        let legacy = Case::of(legacy);
        let dump = legacy.dump();
        assert!(dump.contains("stats: Class alb (neutral) · Hosts old.example.com (neutral) · Address k8s-old.elb.amazonaws.com (neutral)"), "{dump}");
        assert!(legacy.section("ingress").contains("  Class annotation: `alb`\n"), "{dump}");
        assert!(
            legacy.section("rules").contains("  | `old.example.com` | `/` | - | ->web (warn) | - | - |\n"),
            "{dump}"
        );

        // Wrong shapes do not panic.
        let odd = json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "Ingress", "metadata": {"name": "odd", "namespace": "team-search"},
            "spec": {"rules": [7, {"host": 3, "http": {"paths": ["x", {"backend": {"service": {"name": 5, "port": "http"}}}]}}], "tls": [{"hosts": "a"}, 4]},
            "status": {"loadBalancer": {"ingress": {}}}
        });
        let odd = Case::of(odd);
        assert!(odd.dump().contains("== rules: Rules (table)\n"), "{}", odd.dump());
    }

    #[test]
    fn tls_hosts_cover_exactly_one_label_with_a_wildcard() {
        assert!(host_matches("shop.example.com", "SHOP.example.com"));
        assert!(host_matches("*.example.com", "shop.example.com"));
        assert!(!host_matches("*.example.com", "a.shop.example.com"));
        assert!(!host_matches("*.example.com", "example.com"));
        assert!(!host_matches("shop.example.com", "example.com"));
    }

    // -- EndpointSlice -----------------------------------------------------------------------

    #[test]
    fn an_endpoint_slice_with_unready_endpoints() {
        let case = Case::of(fixture("endpointslice-web")).rows(
            "owners/0",
            SERVICE_HEADERS,
            &[&["web", "LoadBalancer", "172.20.14.7", "80/TCP"]],
        );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:networking/endpointslice.yaml\nbadges: [2/4 ready warn] [1 terminating warn]\nstats: Service web (neutral) · Address type IPv4 (neutral)\n"
            ),
            "{dump}"
        );
        assert_eq!(ids(&page), ["metadata", "slice", "ports", "endpoints"]);
        assert!(case.section("slice").starts_with("== slice: Slice (fields)\n  Service: ->web"), "{dump}");
        assert_eq!(
            case.section("ports"),
            "== ports: Ports (table)\n  | Name | Port | Protocol | App protocol |\n  | `http` | 8080 | TCP | - |\n  | `tls` | 8443 | TCP | https |\n"
        );
        assert_eq!(
            case.section("endpoints"),
            "== endpoints: Endpoints (table)\n  | Addresses | Ready | Serving | Terminating | Target* | Node | Zone | Hostname |\n  | `10.4.1.17` | [Yes good] | Yes | [No neutral] | ->web-7f6b4d-a1 | ->node-a | us-west-2a | - |\n  | `10.4.2.9` | [No warn] | No | [No neutral] | ->web-7f6b4d-b2 | ->node-b | us-west-2b | - |\n  | `10.4.3.30` | [No warn] | Yes | [Yes warn] | ->web-66f9aa-c3 | ->node-c | us-west-2c | - |\n  | `192.0.2.44` | [Yes good] | - | - | - | - | - | `external-db` |\n"
        );
        // The target links go to the pod and the node of the endpoint.
        let Some(SectionBody::Table(table)) = page.section("endpoints").map(|section| &section.body) else {
            panic!("{dump}")
        };
        let target = table.rows[0][4].first_link().and_then(|link| link.target.clone()).expect("a pod link");
        assert_eq!(
            (&*target.ty.plural, target.namespace.as_deref(), &*target.name),
            ("pods", Some("team-search"), "web-7f6b4d-a1")
        );
        let node = table.rows[0][5].first_link().and_then(|link| link.target.clone()).expect("a node link");
        assert_eq!((&*node.ty.plural, node.namespace.as_deref()), ("nodes", None));
    }

    #[test]
    fn endpoint_slice_header_badges() {
        let badges = |endpoints: Json| {
            let mut slice = fixture("endpointslice-web");
            slice["endpoints"] = endpoints;
            let page = Case::of(slice).page();
            page.header.badges.iter().map(|b| (b.text.to_string(), b.tone)).collect::<Vec<_>>()
        };
        let endpoint = |ready: Json| json!({"addresses": ["10.0.0.1"], "conditions": {"ready": ready}});
        assert_eq!(
            badges(json!([endpoint(json!(true)), endpoint(Json::Null)])),
            [("2/2 ready".to_owned(), Tone::Good)]
        );
        assert_eq!(
            badges(json!([endpoint(json!(false)), endpoint(json!(false))])),
            [("0/2 ready".to_owned(), Tone::Bad)]
        );
        assert_eq!(badges(json!([])), [("No endpoints".to_owned(), Tone::Warn)]);
        assert_eq!(badges(Json::Null), [("No endpoints".to_owned(), Tone::Warn)]);
        assert_eq!(badges(json!("soon")), [("No endpoints".to_owned(), Tone::Warn)]);

        // A slice with nothing in it still has a page, with the empty table saying so.
        let bare = Case::of(json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {"name": "bare", "namespace": "team-search"}, "addressType": "IPv6"
        }));
        let dump = bare.dump();
        assert!(dump.contains("badges: [No endpoints warn]\nstats: Address type IPv6 (neutral)\n"), "{dump}");
        assert!(bare.section("endpoints").ends_with("  (No endpoints)\n"), "{dump}");
    }

    // -- NetworkPolicy -----------------------------------------------------------------------

    #[test]
    fn a_network_policy_with_rules_in_both_directions() {
        let case = Case::of(fixture("networkpolicy-api")).rows(
            "pods",
            POD_HEADERS,
            &[
                &["api-5d9c7b-x1", "1/1", "Running", "10.4.1.20", "node-a"],
                &["api-5d9c7b-x2", "0/1", "ContainerCreating", "", "node-b"],
            ],
        );
        let page = case.page();
        let dump = case.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(
            dump.starts_with(
                "source: builtin:networking/networkpolicy.yaml\nbadges: [Ingress neutral] [Egress neutral]\nstats: Affected pods 1/2 ready (warn) -> pods\n"
            ),
            "{dump}"
        );
        assert_eq!(ids(&page), ["metadata", "policy", "ingress", "egress", "pods"]);
        assert_eq!(
            case.section("policy"),
            "== policy: Policy (fields)\n  Applies to: `Pods app.kubernetes.io/name=api, tier in (backend,data)`\n  Inbound: Allowed by 2 rules\n  Outbound: Allowed by 2 rules\n"
        );
        assert_eq!(
            case.section("ingress"),
            "== ingress: Inbound rules (table)\n  | Rule | From* | Ports |\n  | 1 | Pods app.kubernetes.io/name=web, Namespaces kubernetes.io/metadata.name=ingress-nginx, Pods role=monitoring in all namespaces | `TCP 8080`, `TCP metrics` |\n  | 2 | 10.0.0.0/8 except 10.9.0.0/16 | All ports |\n"
        );
        assert_eq!(
            case.section("egress"),
            "== egress: Outbound rules (table)\n  | Rule | To* | Ports |\n  | 1 | All namespaces | `UDP 53`, `TCP 53` |\n  | 2 | Anywhere | `TCP 32000-32768` |\n"
        );
        assert_eq!(
            case.query("pods").select.labels.as_deref(),
            Some("app.kubernetes.io/name=api,tier in (backend,data)")
        );
        assert!(case.section("pods").starts_with("== pods: Affected pods (related) [1/2 ready warn]\n"), "{dump}");

        // The selector matches nothing: the policy has no effect, and the header says so.
        let dump = Case::of(fixture("networkpolicy-api")).dump();
        assert!(dump.contains("badges: [Ingress neutral] [Egress neutral] [No pods match warn]\n"), "{dump}");
    }

    #[test]
    fn default_deny_and_allow_all_policies() {
        let policy = |spec: Json| {
            Case::of(json!({
                "apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
                "metadata": {"name": "p", "namespace": "team-search", "uid": "u"}, "spec": spec
            }))
        };
        // Default deny for both directions: every pod, no rules.
        let deny = policy(json!({"podSelector": {}, "policyTypes": ["Ingress", "Egress"]}));
        let page = deny.page();
        let dump = deny.dump();
        assert!(page.diagnostics.is_empty(), "{dump}");
        assert!(dump.contains("badges: [Denies all ingress warn] [Denies all egress warn]\nstats: \n"), "{dump}");
        assert_eq!(ids(&page), ["metadata", "policy", "ingress", "egress", "all-pods"]);
        assert_eq!(
            deny.section("policy"),
            "== policy: Policy (fields)\n  Applies to: Every pod in the namespace\n  Inbound: [All denied warn]\n  Outbound: [All denied warn]\n"
        );
        assert_eq!(
            deny.section("ingress"),
            "== ingress: Inbound rules (table)\n  | Rule | From* | Ports |\n  (No rules: all inbound traffic to the selected pods is denied)\n"
        );
        assert_eq!(
            deny.section("all-pods"),
            "== all-pods: Affected pods (message)\n  info: Applies to every pod in team-search\n  The pod selector is empty, so the pods are not listed here.\n"
        );
        // Every pod of the namespace is never listed (or watched) for it.
        assert_eq!(deny.query("pods").problem.as_deref(), Some("Selects everything in team-search"));

        // Ingress only (the default without policyTypes), with a rule that allows everything.
        let allow = policy(json!({"podSelector": {"matchLabels": {"app": "web"}}, "ingress": [{}]}));
        let dump = allow.dump();
        assert!(dump.contains("badges: [Allows all ingress neutral] [No pods match warn]\n"), "{dump}");
        assert_eq!(
            allow.section("policy"),
            "== policy: Policy (fields)\n  Applies to: `Pods app=web`\n  Inbound: [All allowed neutral]\n  Outbound: Not restricted by this policy\n"
        );
        assert_eq!(
            allow.section("ingress"),
            "== ingress: Inbound rules (table)\n  | Rule | From* | Ports |\n  | 1 | Anywhere | All ports |\n"
        );
        assert_eq!(allow.section("egress"), "", "a direction the policy does not cover has no table");

        // Egress rules without policyTypes make it an egress policy too.
        let egress = policy(
            json!({"podSelector": {"matchLabels": {"app": "web"}}, "egress": [{"to": [{"ipBlock": {"cidr": "0.0.0.0/0"}}], "ports": [{"port": 443}]}]}),
        );
        assert!(egress.dump().contains("badges: [Denies all ingress warn] [Egress neutral]"), "{}", egress.dump());
        assert!(egress.section("egress").contains("  | 1 | 0.0.0.0/0 | `TCP 443` |\n"), "{}", egress.dump());
    }

    #[test]
    fn odd_network_policies() {
        // No spec at all: the API's defaults, no panic.
        let bare = Case::of(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "bare", "namespace": "team-search"}
        }));
        let dump = bare.dump();
        assert!(bare.page().diagnostics.is_empty(), "{dump}");
        assert!(dump.contains("  Applies to: Every pod in the namespace\n  Inbound: [All denied warn]\n  Outbound: Not restricted by this policy\n"), "{dump}");

        // A selector the API would reject is shown as such and never widened.
        let invalid = Case::of(json!({
            "apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": {"name": "bad", "namespace": "team-search"},
            "spec": {
                "podSelector": {"matchLabels": {"app": "not valid!"}},
                "ingress": [7, {"from": "all", "ports": [{"port": {}}, 9]}, {"from": [{}, {"podSelector": {"matchExpressions": [{"key": "a", "operator": "Near"}]}}]}]
            }
        }));
        let dump = invalid.dump();
        assert!(dump.contains("  Applies to: [Invalid pod selector: "), "{dump}");
        assert!(invalid.query("pods").problem.is_some());
        assert_eq!(invalid.section("pods"), "", "{dump}");
        assert_eq!(invalid.section("all-pods"), "", "{dump}");
        assert!(dump.contains("  | 3 | Unknown peer, Pods (invalid selector) | All ports |\n"), "{dump}");
        assert!(dump.contains("`TCP (all ports)`"), "{dump}");
    }

    #[test]
    fn peers_and_ports_in_words() {
        let peer = |value: Json| peer_text(&value);
        assert_eq!(peer(json!({"podSelector": {}})), "All pods in this namespace");
        assert_eq!(peer(json!({"namespaceSelector": {}})), "All namespaces");
        assert_eq!(peer(json!({"podSelector": {}, "namespaceSelector": {}})), "All pods in all namespaces");
        assert_eq!(
            peer(
                json!({"podSelector": {"matchLabels": {"a": "b"}}, "namespaceSelector": {"matchExpressions": [{"key": "team", "operator": "Exists"}]}})
            ),
            "Pods a=b in namespaces team"
        );
        assert_eq!(peer(json!({"ipBlock": {"cidr": "192.168.0.0/16"}})), "192.168.0.0/16");
        assert_eq!(policy_port_text(&json!({"port": 53, "protocol": "UDP"})), "UDP 53");
        assert_eq!(policy_port_text(&json!({"port": "dns"})), "TCP dns");
        assert_eq!(policy_port_text(&json!({"protocol": "SCTP"})), "SCTP (all ports)");
    }
}
