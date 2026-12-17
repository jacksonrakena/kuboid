//! API discovery: which resource types does the cluster serve?
//!
//! Aggregated discovery (`/api` + `/apis` with the `APIGroupDiscoveryList` media type, Kubernetes
//! 1.27+) answers in two requests regardless of how many CRD groups exist. Older servers ignore
//! that media type and answer with the legacy documents, in which case every group version is
//! fetched individually, a bounded number at a time.
//!
//! The wire structs are defined here rather than taken from `k8s-openapi` so that each document
//! is parsed once into exactly the fields the sidebar needs.

use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use serde::{Deserialize, Deserializer};

use crate::session::{ACCEPT_JSON, Core, Session};
use crate::types::{ApiError, ApiErrorKind, ResourceType, TypeKey};

/// Prefer the aggregated document, accept the legacy one.
const ACCEPT_AGGREGATED: &str = "application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList,application/json;g=apidiscovery.k8s.io;v=v2beta1;as=APIGroupDiscoveryList,application/json";

/// Concurrent requests during legacy discovery.
const LEGACY_CONCURRENCY: usize = 16;

impl Session {
    /// Lists every resource type the server offers: one entry per (group, resource) at the
    /// group's preferred version, subresources excluded. Core group first, then groups
    /// alphabetically; within a group by kind. Safe to call again to pick up new CRDs.
    ///
    /// A successful run also tells the session's metrics store whether `metrics.k8s.io` is
    /// served (no extra request): polling waits for that.
    pub async fn discover(&self) -> Result<Vec<ResourceType>, ApiError> {
        let core = self.core().clone();
        let types = self.run(async move { discover(&core).await }).await?;
        self.metrics().record_discovery(&types);
        Ok(types)
    }
}

async fn discover(core: &Arc<Core>) -> Result<Vec<ResourceType>, ApiError> {
    let (core_doc, groups_doc) =
        tokio::join!(core.get("/api", ACCEPT_AGGREGATED), core.get("/apis", ACCEPT_AGGREGATED));
    let mut groups = Vec::new();
    let mut legacy = Vec::new();
    // A cluster without any aggregated/CRD groups may not serve /apis at all.
    let groups_doc = match groups_doc {
        Ok(document) => Some(document),
        Err(error) if error.kind == ApiErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    for (document, is_core) in [(Some(core_doc?), true), (groups_doc, false)] {
        let Some(document) = document else { continue };
        match parse_root(&document, is_core)? {
            Root::Aggregated(found) => groups.extend(found),
            Root::Legacy(found) => legacy.extend(found),
        }
    }
    if !legacy.is_empty() {
        groups.extend(fetch_legacy(core, legacy).await?);
    }
    Ok(assemble(groups))
}

/// One API group with its versions in preference order.
#[derive(Debug, PartialEq)]
struct Group {
    name: String,
    versions: Vec<Version>,
}

#[derive(Debug, PartialEq)]
struct Version {
    version: String,
    resources: Vec<Resource>,
}

#[derive(Debug, PartialEq)]
struct Resource {
    plural: String,
    kind: String,
    namespaced: bool,
    verbs: Vec<String>,
    short_names: Vec<String>,
    categories: Vec<String>,
}

/// A group known only by name: its versions (preferred first) still have to be fetched.
#[derive(Debug, PartialEq)]
struct LegacyGroup {
    name: String,
    versions: Vec<String>,
}

#[derive(Debug, PartialEq)]
enum Root {
    Aggregated(Vec<Group>),
    Legacy(Vec<LegacyGroup>),
}

/// Go encodes nil slices as `null`; treat that like an absent field.
fn null_as_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RootWire {
    /// `APIGroupDiscoveryList`.
    #[serde(default, deserialize_with = "null_as_default")]
    items: Option<Vec<AggregatedGroupWire>>,
    /// Legacy `APIGroupList` (`/apis`).
    #[serde(default, deserialize_with = "null_as_default")]
    groups: Option<Vec<LegacyGroupWire>>,
    /// Legacy `APIVersions` (`/api`).
    #[serde(default, deserialize_with = "null_as_default")]
    versions: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct AggregatedGroupWire {
    #[serde(default)]
    metadata: NameWire,
    #[serde(default, deserialize_with = "null_as_default")]
    versions: Vec<AggregatedVersionWire>,
}

#[derive(Deserialize, Default)]
struct NameWire {
    #[serde(default, deserialize_with = "null_as_default")]
    name: String,
}

#[derive(Deserialize)]
struct AggregatedVersionWire {
    version: String,
    #[serde(default, deserialize_with = "null_as_default")]
    resources: Vec<AggregatedResourceWire>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AggregatedResourceWire {
    resource: String,
    #[serde(default, deserialize_with = "null_as_default")]
    response_kind: KindWire,
    #[serde(default, deserialize_with = "null_as_default")]
    scope: String,
    #[serde(default, deserialize_with = "null_as_default")]
    verbs: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    short_names: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    categories: Vec<String>,
}

#[derive(Deserialize, Default)]
struct KindWire {
    #[serde(default, deserialize_with = "null_as_default")]
    kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyGroupWire {
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    versions: Vec<LegacyVersionWire>,
    #[serde(default)]
    preferred_version: Option<LegacyVersionWire>,
}

#[derive(Deserialize)]
struct LegacyVersionWire {
    version: String,
}

#[derive(Deserialize)]
struct ResourceListWire {
    #[serde(default, deserialize_with = "null_as_default")]
    resources: Vec<LegacyResourceWire>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyResourceWire {
    name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    kind: String,
    #[serde(default)]
    namespaced: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    verbs: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    short_names: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    categories: Vec<String>,
}

fn decode_error(what: &str, error: serde_json::Error) -> ApiError {
    ApiError::new(ApiErrorKind::Decode, None, format!("unexpected {what} discovery response: {error}"))
}

/// Parses the answer to `/api` (`is_core`) or `/apis`, whichever flavour the server chose.
fn parse_root(body: &[u8], is_core: bool) -> Result<Root, ApiError> {
    let what = if is_core { "/api" } else { "/apis" };
    let wire: RootWire = serde_json::from_slice(body).map_err(|e| decode_error(what, e))?;
    if let Some(items) = wire.items {
        let groups = items
            .into_iter()
            .map(|group| Group {
                name: group.metadata.name,
                versions: group
                    .versions
                    .into_iter()
                    .map(|version| Version {
                        version: version.version,
                        resources: version
                            .resources
                            .into_iter()
                            .map(|r| Resource {
                                plural: r.resource,
                                kind: r.response_kind.kind,
                                namespaced: r.scope == "Namespaced",
                                verbs: r.verbs,
                                short_names: r.short_names,
                                categories: r.categories,
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect();
        return Ok(Root::Aggregated(groups));
    }
    if let Some(groups) = wire.groups {
        let groups = groups
            .into_iter()
            .map(|group| {
                let preferred = group.preferred_version.map(|v| v.version);
                let mut versions: Vec<String> = preferred.iter().cloned().collect();
                versions
                    .extend(group.versions.into_iter().map(|v| v.version).filter(|v| Some(v) != preferred.as_ref()));
                LegacyGroup { name: group.name, versions }
            })
            .collect();
        return Ok(Root::Legacy(groups));
    }
    if let Some(versions) = wire.versions.filter(|_| is_core) {
        return Ok(Root::Legacy(vec![LegacyGroup { name: String::new(), versions }]));
    }
    Err(ApiError::new(
        ApiErrorKind::Decode,
        None,
        format!("unexpected {what} discovery response: no groups or versions"),
    ))
}

fn parse_resource_list(body: &[u8]) -> Result<Vec<Resource>, ApiError> {
    let wire: ResourceListWire = serde_json::from_slice(body).map_err(|e| decode_error("group", e))?;
    Ok(wire
        .resources
        .into_iter()
        .map(|r| Resource {
            plural: r.name,
            kind: r.kind,
            namespaced: r.namespaced,
            verbs: r.verbs,
            short_names: r.short_names,
            categories: r.categories,
        })
        .collect())
}

fn group_version_path(group: &str, version: &str) -> String {
    if group.is_empty() { format!("/api/{version}") } else { format!("/apis/{group}/{version}") }
}

/// Legacy discovery: one request per group version, [`LEGACY_CONCURRENCY`] at a time. A group
/// version that fails (typically an aggregated API whose backend is down) is skipped so one
/// broken extension cannot hide the rest of the cluster; only the core group is mandatory.
async fn fetch_legacy(core: &Arc<Core>, groups: Vec<LegacyGroup>) -> Result<Vec<Group>, ApiError> {
    let requests = groups
        .iter()
        .enumerate()
        .flat_map(|(group_index, group)| {
            group.versions.iter().enumerate().map(move |(version_index, version)| {
                let path = group_version_path(&group.name, version);
                async move { (group_index, version_index, core.get(&path, ACCEPT_JSON).await) }
            })
        })
        .collect::<Vec<_>>();
    let mut fetched: Vec<Vec<Option<Vec<Resource>>>> =
        groups.iter().map(|g| g.versions.iter().map(|_| None).collect()).collect();
    let mut responses = futures::stream::iter(requests).buffer_unordered(LEGACY_CONCURRENCY);
    while let Some((group_index, version_index, response)) = responses.next().await {
        let group = &groups[group_index];
        match response.and_then(|body| parse_resource_list(&body)) {
            Ok(resources) => fetched[group_index][version_index] = Some(resources),
            Err(error) if group.name.is_empty() => return Err(error),
            Err(error) => {
                tracing::warn!(group = %group.name, version = %group.versions[version_index], %error, "skipping API group version");
            }
        }
    }
    drop(responses);
    Ok(groups
        .into_iter()
        .zip(fetched)
        .map(|(group, versions)| Group {
            name: group.name,
            versions: group
                .versions
                .into_iter()
                .zip(versions)
                .filter_map(|(version, resources)| Some(Version { version, resources: resources? }))
                .collect(),
        })
        .collect())
}

/// Picks each resource at the first (most preferred) version that serves it, drops
/// subresources and orders the result for display.
fn assemble(groups: Vec<Group>) -> Vec<ResourceType> {
    let shared = |values: Vec<String>| values.into_iter().map(Arc::<str>::from).collect::<Vec<_>>();
    let mut types = Vec::new();
    let mut seen: HashSet<(Arc<str>, String)> = HashSet::new();
    for group in groups {
        let group_name: Arc<str> = Arc::from(group.name);
        for version in group.versions {
            let version_name: Arc<str> = Arc::from(version.version);
            for resource in version.resources {
                if resource.plural.contains('/') || !seen.insert((group_name.clone(), resource.plural.clone())) {
                    continue;
                }
                types.push(ResourceType {
                    key: TypeKey {
                        group: group_name.clone(),
                        version: version_name.clone(),
                        plural: resource.plural.into(),
                    },
                    kind: resource.kind.into(),
                    namespaced: resource.namespaced,
                    verbs: shared(resource.verbs),
                    short_names: shared(resource.short_names),
                    categories: shared(resource.categories),
                });
            }
        }
    }
    // (false, "") sorts the core group before every named group.
    types.sort_by(|a, b| {
        (!a.key.group.is_empty(), &a.key.group, &a.kind, &a.key.plural).cmp(&(
            !b.key.group.is_empty(),
            &b.key.group,
            &b.kind,
            &b.key.plural,
        ))
    });
    types
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGGREGATED_CORE: &str = r#"{"kind":"APIGroupDiscoveryList","apiVersion":"apidiscovery.k8s.io/v2","metadata":{},
      "items":[{"metadata":{"creationTimestamp":null},"versions":[{"version":"v1","freshness":"Current","resources":[
        {"resource":"pods","responseKind":{"group":"","version":"","kind":"Pod"},"scope":"Namespaced","singularResource":"pod",
         "verbs":["create","delete","get","list","watch"],"shortNames":["po"],"categories":["all"],
         "subresources":[{"subresource":"log","responseKind":{"group":"","version":"","kind":"Pod"},"verbs":["get"]}]},
        {"resource":"nodes","responseKind":{"group":"","version":"","kind":"Node"},"scope":"Cluster","singularResource":"node","verbs":["get","list","watch"],"shortNames":["no"]},
        {"resource":"bindings","responseKind":{"group":"","version":"","kind":"Binding"},"scope":"Namespaced","singularResource":"binding","verbs":["create"]}
      ]}]}]}"#;

    const AGGREGATED_GROUPS: &str = r#"{"kind":"APIGroupDiscoveryList","apiVersion":"apidiscovery.k8s.io/v2","metadata":{},
      "items":[
       {"metadata":{"name":"batch"},"versions":[
         {"version":"v1","resources":[
           {"resource":"jobs","responseKind":{"group":"batch","version":"v1","kind":"Job"},"scope":"Namespaced","verbs":["list","watch"],"categories":["all"]},
           {"resource":"cronjobs","responseKind":{"group":"batch","version":"v1","kind":"CronJob"},"scope":"Namespaced","verbs":["list","watch"],"shortNames":["cj"]}]},
         {"version":"v1beta1","resources":[
           {"resource":"cronjobs","responseKind":{"group":"batch","version":"v1beta1","kind":"CronJob"},"scope":"Namespaced","verbs":["list"]},
           {"resource":"legacyjobs","responseKind":{"group":"batch","version":"v1beta1","kind":"LegacyJob"},"scope":"Namespaced","verbs":["list"]}]}]},
       {"metadata":{"name":"apps"},"versions":[{"version":"v1","resources":[
           {"resource":"deployments","responseKind":{"group":"apps","version":"v1","kind":"Deployment"},"scope":"Namespaced","verbs":["list","watch"],"shortNames":["deploy"]},
           {"resource":"deployments/scale","responseKind":{"group":"autoscaling","version":"v1","kind":"Scale"},"scope":"Namespaced","verbs":["get"]}]}]},
       {"metadata":{"name":"stale.example.io"},"versions":[{"version":"v1","freshness":"Stale","resources":null}]}
      ]}"#;

    fn summary(types: &[ResourceType]) -> Vec<String> {
        types.iter().map(|t| format!("{} {}", t.key, t.kind)).collect()
    }

    #[test]
    fn aggregated_discovery() {
        let mut groups = Vec::new();
        for (doc, is_core) in [(AGGREGATED_GROUPS, false), (AGGREGATED_CORE, true)] {
            let Root::Aggregated(found) = parse_root(doc.as_bytes(), is_core).expect("valid document") else {
                panic!("aggregated")
            };
            groups.extend(found);
        }
        let types = assemble(groups);
        assert_eq!(
            summary(&types),
            [
                "v1/bindings Binding",
                "v1/nodes Node",
                "v1/pods Pod",
                "apps/v1/deployments Deployment",
                "batch/v1/cronjobs CronJob",
                "batch/v1/jobs Job",
                // Only served at a non-preferred version, so it is still listed, at that version.
                "batch/v1beta1/legacyjobs LegacyJob",
            ]
        );
        let pods = &types[2];
        assert!(pods.namespaced && pods.listable() && pods.supports("watch"));
        assert_eq!(pods.short_names, [Arc::<str>::from("po")]);
        assert_eq!(pods.categories, [Arc::<str>::from("all")]);
        assert_eq!(pods.group_label(), "Core");
        assert!(!types[1].namespaced);
        assert!(!types[0].listable());
        let cronjobs = &types[4];
        assert_eq!((&*cronjobs.key.version, &cronjobs.short_names[..]), ("v1", &[Arc::<str>::from("cj")][..]));
    }

    #[test]
    fn legacy_documents() {
        let api = br#"{"kind":"APIVersions","versions":["v1"],"serverAddressByClientCIDRs":[{"clientCIDR":"0.0.0.0/0","serverAddress":"10.0.0.1:6443"}]}"#;
        assert_eq!(
            parse_root(api, true).expect("valid"),
            Root::Legacy(vec![LegacyGroup { name: String::new(), versions: vec!["v1".into()] }])
        );

        let apis = br#"{"kind":"APIGroupList","apiVersion":"v1","groups":[
          {"name":"batch","versions":[{"groupVersion":"batch/v1beta1","version":"v1beta1"},{"groupVersion":"batch/v1","version":"v1"}],"preferredVersion":{"groupVersion":"batch/v1","version":"v1"}},
          {"name":"example.io","versions":[{"groupVersion":"example.io/v1alpha1","version":"v1alpha1"}]}]}"#;
        assert_eq!(
            parse_root(apis, false).expect("valid"),
            Root::Legacy(vec![
                LegacyGroup { name: "batch".into(), versions: vec!["v1".into(), "v1beta1".into()] },
                LegacyGroup { name: "example.io".into(), versions: vec!["v1alpha1".into()] },
            ])
        );

        let list = br#"{"kind":"APIResourceList","groupVersion":"v1","resources":[
          {"name":"pods","singularName":"pod","namespaced":true,"kind":"Pod","verbs":["get","list","watch"],"shortNames":["po"],"categories":["all"]},
          {"name":"pods/log","singularName":"","namespaced":true,"kind":"Pod","verbs":["get"]},
          {"name":"namespaces","singularName":"namespace","namespaced":false,"kind":"Namespace","verbs":null,"shortNames":null}]}"#;
        let resources = parse_resource_list(list).expect("valid");
        let types =
            assemble(vec![Group { name: String::new(), versions: vec![Version { version: "v1".into(), resources }] }]);
        assert_eq!(summary(&types), ["v1/namespaces Namespace", "v1/pods Pod"]);
        assert!(types[0].verbs.is_empty() && !types[0].namespaced);
        assert_eq!(types[1].short_names, [Arc::<str>::from("po")]);
    }

    #[test]
    fn malformed_documents_are_decode_errors() {
        for (body, is_core) in [
            (&b"<html>"[..], true),
            (b"{}", true),
            (b"{\"versions\":[\"v1\"]}", false),
            (b"{\"items\":[{\"versions\":[{}]}]}", false),
        ] {
            let err = parse_root(body, is_core).expect_err("invalid");
            assert_eq!(err.kind, ApiErrorKind::Decode);
        }
        assert_eq!(parse_resource_list(b"\"text\"").expect_err("invalid").kind, ApiErrorKind::Decode);
        assert!(parse_resource_list(b"{\"resources\":null}").expect("null list").is_empty());
    }

    #[test]
    fn paths() {
        assert_eq!(group_version_path("", "v1"), "/api/v1");
        assert_eq!(group_version_path("apps", "v1"), "/apis/apps/v1");
    }
}
