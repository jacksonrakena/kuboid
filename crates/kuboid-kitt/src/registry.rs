//! Offline cluster enumeration from the local KITT cache.
//!
//! KITT has no "list clusters" command; the CLI keeps one directory per cluster the user's AD
//! groups match:
//!
//! ```text
//! <kitt_home>/cache/clusters/<customer>/<env>/<region>/<uid>/
//!     registry          cluster record (JSON, two schema generations coexist)
//!     config-<base64>   one kubeconfig per grant; <base64> encodes "<accessLevel>,<namespace>"
//! ```
//!
//! Only the `registry` file is ever opened. The `config-*` files can hold bearer tokens, so the
//! grants are derived from their **names** alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use kuboid_core::provider::ClusterEntry;
use serde_json::Value;

use crate::cli::is_safe_identifier;
use crate::lock;
use crate::policy::{AccessPolicy, DEFAULT_LEVEL};

#[cfg(test)]
mod tests;

/// Registry records are a few KiB (they embed a CA bundle); anything far larger is not one.
const MAX_REGISTRY_BYTES: u64 = 1 << 20;

/// One `(accessLevel, namespace)` pair KITT has cached for a cluster.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Grant {
    pub access_level: String,
    pub namespace: String,
}

/// A cluster found in the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KittCluster {
    /// Short unique id (e.g. `2jzg`); what the CLI is asked for.
    pub uid: String,
    /// Full name, e.g. `apollo-dev-apse2-2jzg`.
    pub name: String,
    pub customer: String,
    /// `dev`, `stg`, `prod`, ...
    pub environment: String,
    /// Short region code from the cache layout, e.g. `apse2`.
    pub region: String,
    /// `aws`, `gcp` or empty when the record does not say.
    pub cloud_provider: String,
    /// The provider's region name (e.g. `ap-southeast-2`); falls back to `region`.
    pub cloud_region: String,
    /// Cell label, when the record has one.
    pub cell: String,
    /// Sorted, `read` first, without duplicates.
    pub grants: Vec<Grant>,
}

impl KittCluster {
    /// Distinct access levels in grant order.
    pub fn access_levels(&self) -> Vec<&str> {
        let mut levels: Vec<&str> = Vec::new();
        for grant in &self.grants {
            if !levels.contains(&grant.access_level.as_str()) {
                levels.push(&grant.access_level);
            }
        }
        levels
    }

    /// Namespaces granted for `access_level`, in grant order.
    pub fn namespaces(&self, access_level: &str) -> Vec<&str> {
        self.grants.iter().filter(|g| g.access_level == access_level).map(|g| g.namespace.as_str()).collect()
    }

    /// The list entry under the default (read-only) policy.
    pub fn to_entry(&self) -> ClusterEntry {
        self.to_entry_with(&AccessPolicy::default())
    }

    /// The list entry for this cluster. Only levels `policy` allows are shown in the subtitle
    /// or made searchable: a level Kuboid will never use (`admin`, `local`, ...) must not be
    /// advertised, not even as "you hold it".
    pub fn to_entry_with(&self, policy: &AccessPolicy) -> ClusterEntry {
        let levels = policy.filter(self.access_levels());
        let access = if levels.is_empty() { format!("no {DEFAULT_LEVEL} access") } else { levels.join(", ") };
        let subtitle: Vec<&str> = [self.cloud_provider.as_str(), self.cloud_region.as_str(), access.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect();
        let search = [
            self.name.as_str(),
            self.uid.as_str(),
            self.customer.as_str(),
            self.environment.as_str(),
            self.region.as_str(),
            self.cloud_region.as_str(),
            self.cloud_provider.as_str(),
            self.cell.as_str(),
        ]
        .into_iter()
        .chain(levels.iter().copied())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
        ClusterEntry {
            id: self.uid.as_str().into(),
            title: self.name.as_str().into(),
            subtitle: subtitle.join(" · ").into(),
            group: format!("{} / {}", self.customer, self.environment).into(),
            tags: [&self.environment, &self.cloud_provider]
                .into_iter()
                .filter(|tag| !tag.is_empty())
                .map(|tag| tag.as_str().into())
                .collect(),
            search_text: search.into(),
        }
    }
}

/// Result of one walk over the cache.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Sorted by customer, then environment (`dev` < `stg` < `prod` < others), then name.
    pub clusters: Vec<KittCluster>,
    /// Cache entries that were ignored: unreadable or unrecognised registry records, unexpected
    /// directory names, undecodable `config-*` names.
    pub skipped: usize,
}

impl Snapshot {
    pub fn find(&self, uid: &str) -> Option<&KittCluster> {
        self.clusters.iter().find(|cluster| cluster.uid == uid)
    }
}

/// `~/.kube/kitt`, where the CLI keeps its state.
pub fn default_home() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".kube").join("kitt"))
}

/// In-memory view of the cache directory: scanned on first use, then only on [`Registry::refresh`].
#[derive(Clone)]
pub struct Registry {
    home: Option<PathBuf>,
    cached: Arc<Mutex<Option<Arc<Snapshot>>>>,
}

impl Registry {
    /// `home` is the KITT state directory (normally [`default_home`]); `None` behaves as empty.
    pub fn new(home: Option<PathBuf>) -> Self {
        Self { home, cached: Arc::default() }
    }

    /// The cached snapshot, scanning the directory if this is the first call.
    pub async fn snapshot(&self) -> io::Result<Arc<Snapshot>> {
        let cached = lock(&self.cached).clone();
        match cached {
            Some(snapshot) => Ok(snapshot),
            None => self.refresh().await,
        }
    }

    /// Re-reads the cache directory (on the blocking pool). Runs no CLI command.
    pub async fn refresh(&self) -> io::Result<Arc<Snapshot>> {
        let Some(home) = self.home.clone() else { return Ok(Arc::default()) };
        let snapshot = Arc::new(tokio::task::spawn_blocking(move || scan(&home)).await.map_err(io::Error::other)??);
        *lock(&self.cached) = Some(snapshot.clone());
        Ok(snapshot)
    }
}

/// Walks `<kitt_home>/cache/clusters`. Blocking. A missing cache is an empty snapshot, not an error.
pub fn scan(kitt_home: &Path) -> io::Result<Snapshot> {
    let root = kitt_home.join("cache").join("clusters");
    let mut snapshot = Snapshot::default();
    let customers = match subdirectories(&root, &mut snapshot.skipped) {
        Ok(customers) => customers,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(snapshot),
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("cannot read the KITT cache at {}: {error}", root.display()),
            ));
        }
    };
    // Below the root, an unreadable directory only costs its own subtree.
    let children = |dir: &Path, skipped: &mut usize| {
        subdirectories(dir, skipped).unwrap_or_else(|_| {
            *skipped += 1;
            Vec::new()
        })
    };
    for (customer, customer_dir) in customers {
        for (environment, environment_dir) in children(&customer_dir, &mut snapshot.skipped) {
            for (region, region_dir) in children(&environment_dir, &mut snapshot.skipped) {
                for (uid, cluster_dir) in children(&region_dir, &mut snapshot.skipped) {
                    let location =
                        Location { customer: &customer, environment: &environment, region: &region, uid: &uid };
                    match read_cluster(&cluster_dir, location, &mut snapshot.skipped) {
                        Some(cluster) => snapshot.clusters.push(cluster),
                        None => snapshot.skipped += 1,
                    }
                }
            }
        }
    }
    snapshot.clusters.sort_by(|a, b| {
        (&a.customer, environment_rank(&a.environment), &a.environment, &a.name).cmp(&(
            &b.customer,
            environment_rank(&b.environment),
            &b.environment,
            &b.name,
        ))
    });
    Ok(snapshot)
}

fn environment_rank(environment: &str) -> u8 {
    match environment {
        "dev" => 0,
        "stg" => 1,
        "prod" => 2,
        _ => 3,
    }
}

/// Real (non-symlink) subdirectories with identifier-like names, sorted for determinism.
fn subdirectories(dir: &Path, skipped: &mut usize) -> io::Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            *skipped += 1;
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            // Stray files (e.g. `.DS_Store`) are not cache entries; do not count them.
            continue;
        }
        match entry.file_name().into_string() {
            Ok(name) if is_safe_identifier(&name) && !name.starts_with('.') => found.push((name, entry.path())),
            _ => *skipped += 1,
        }
    }
    found.sort();
    Ok(found)
}

/// The cache path components, which are the CLI's own keys and therefore authoritative.
#[derive(Clone, Copy)]
struct Location<'a> {
    customer: &'a str,
    environment: &'a str,
    region: &'a str,
    uid: &'a str,
}

fn read_cluster(dir: &Path, at: Location<'_>, skipped: &mut usize) -> Option<KittCluster> {
    let record = read_registry(&dir.join("registry"))?;
    let details = RegistryDetails::parse(&record)?;

    let mut grants = Vec::new();
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        if !name.starts_with(CONFIG_PREFIX) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        match decode_config_name(&name) {
            Some(grant) => grants.push(grant),
            None => *skipped += 1,
        }
    }
    grants.sort_by(|a, b| (a.access_level != "read", a).cmp(&(b.access_level != "read", b)));
    grants.dedup();

    // The record's own name is used only if it is the full name of this very cluster.
    let suffix = format!("-{}", at.uid);
    let name = details
        .names
        .iter()
        .find(|name| name.ends_with(&suffix) && is_safe_identifier(name))
        .map(|name| (*name).to_owned())
        .unwrap_or_else(|| format!("{}-{}-{}-{}", at.customer, at.environment, at.region, at.uid));
    Some(KittCluster {
        uid: at.uid.to_owned(),
        name,
        customer: at.customer.to_owned(),
        environment: at.environment.to_owned(),
        region: at.region.to_owned(),
        cloud_provider: details.cloud_provider.to_lowercase(),
        cloud_region: if details.cloud_region.is_empty() {
            at.region.to_owned()
        } else {
            details.cloud_region.to_owned()
        },
        cell: details.cell.to_owned(),
        grants,
    })
}

fn read_registry(path: &Path) -> Option<Value> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_REGISTRY_BYTES {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// The fields Kuboid shows, extracted from either registry schema. Lookups are by JSON pointer
/// so that an unexpected type in an unrelated field never rejects the record.
struct RegistryDetails<'a> {
    /// Candidate full names, most specific first.
    names: Vec<&'a str>,
    cloud_provider: &'a str,
    cloud_region: &'a str,
    cell: &'a str,
}

impl<'a> RegistryDetails<'a> {
    fn parse(record: &'a Value) -> Option<Self> {
        let text = |pointer: &str| record.pointer(pointer).and_then(Value::as_str).unwrap_or_default();
        let first = |pointers: &[&str]| pointers.iter().map(|p| text(p)).find(|v| !v.is_empty()).unwrap_or_default();
        let has = |key: &str| record.get(key).is_some_and(Value::is_object);

        if has("metadata") {
            // Old Kubernetes-style record: {kind, apiVersion, metadata{name,labels,annotations}, spec}.
            Some(Self {
                names: vec![text("/metadata/annotations/oidc.kitt-inf.net~1name"), text("/metadata/name")],
                cloud_provider: first(&["/metadata/labels/csp", "/metadata/labels/cloud_type"]),
                cloud_region: first(&["/metadata/labels/region", "/metadata/annotations/oidc.kitt-inf.net~1region"]),
                cell: text("/metadata/labels/cell"),
            })
        } else if has("auth") || has("cluster") || has("cloud") {
            // New flat record: {auth, cluster, cloud, network, connection, features}.
            Some(Self {
                names: vec![text("/cluster/name"), text("/auth/name")],
                cloud_provider: text("/cloud/provider"),
                cloud_region: first(&["/cloud/aws/region", "/cloud/gcp/location", "/auth/region"]),
                cell: text("/cluster/cell"),
            })
        } else {
            None
        }
    }
}

const CONFIG_PREFIX: &str = "config-";

/// Decodes a cache kubeconfig file name (`config-<base64("accessLevel,namespace")>`) into its
/// grant, with or without `=` padding. Only the standard alphabet is needed: its two symbols
/// that differ from the URL-safe one cannot occur when encoding identifier characters.
pub fn decode_config_name(file_name: &str) -> Option<Grant> {
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );

    let decoded = ENGINE.decode(file_name.strip_prefix(CONFIG_PREFIX)?).ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (access_level, namespace) = decoded.split_once(',')?;
    (is_safe_identifier(access_level) && is_safe_identifier(namespace))
        .then(|| Grant { access_level: access_level.to_owned(), namespace: namespace.to_owned() })
}
