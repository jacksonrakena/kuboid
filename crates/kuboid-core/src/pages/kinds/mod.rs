//! The built-in pages, one file per group of kinds. Page authors edit their group file, its
//! YAML directory and its fixtures; this file only concatenates the groups.

mod config_storage;
mod networking;
mod opensearch;
mod pods_nodes;
mod workloads;

use super::registry::Builtin;

pub(super) fn builtins() -> Vec<Builtin> {
    let mut all = workloads::pages();
    all.extend(pods_nodes::pages());
    all.extend(networking::pages());
    all.extend(config_storage::pages());
    all.extend(opensearch::pages());
    all
}
