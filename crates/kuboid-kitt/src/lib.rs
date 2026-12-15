//! Atlassian-only Kuboid plugin: discovers KITT clusters from the local KITT cache and
//! authenticates to them through the `atlas kitt agent` CLI contract.
//!
//! Compiled into the app by its default `kitt` cargo feature and shown only on machines where
//! [`detected`] finds KITT; public release bundles leave it out. See the crate README for the safety
//! policy (read-only access levels, no ambient `KUBECONFIG`, explicit sign-in only).
//!
//! * [`cli`] — typed, timeout-bounded wrapper around `atlas kitt agent ...`.
//! * [`registry`] — offline cluster enumeration from `~/.kube/kitt/cache/clusters`.
//! * [`policy`] — which access levels may be used.
//! * [`provider`] — the [`kuboid_core::provider::ClusterProvider`] implementation.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub mod cli;
#[cfg(test)]
mod fixtures;
mod journal;
pub mod policy;
pub mod provider;
pub mod registry;

pub use cli::{CliError, Environment, KittCli, ProcessRunner, RunError, Runner};
pub use policy::{ALLOW_LEVELS_ENV, AccessPolicy};
pub use provider::KittProvider;

/// Adds the KITT provider to `registry` and returns it, so the application can keep a handle
/// for [`KittProvider::cleanup_all`] at quit.
pub fn register(
    registry: &mut kuboid_core::provider::ProviderRegistry,
    rt: tokio::runtime::Handle,
) -> Arc<KittProvider> {
    let provider = Arc::new(KittProvider::new(rt));
    registry.register(provider.clone());
    provider
}

/// Whether this machine looks like it uses KITT: the KITT state directory exists, or an `atlas`
/// binary is at its standard location or on `PATH`. Cheap and offline (runs nothing), so the
/// application can decide at startup whether to show the provider at all. Outside Atlassian this
/// is false and the plugin stays invisible.
pub fn detected() -> bool {
    let home = registry::default_home().is_some_and(|home| home.is_dir());
    let on_path = || {
        std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("atlas").is_file()))
    };
    home || std::path::Path::new("/opt/atlassian/bin/atlas").is_file() || on_path()
}

/// Locks a mutex that only guards plain data: a panic elsewhere cannot leave it inconsistent,
/// so poisoning is ignored instead of propagated.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
