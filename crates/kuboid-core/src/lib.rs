//! Kuboid's UI-independent Kubernetes engine.
//!
//! Module ownership (see each file's header):
//! * `provider`, `types` — shared contracts.
//! * `kubeconfig`, `session`, `discovery`, `table`, `watch`, `object` — the Kubernetes side (tokio).
//! * `model`, `format`, `dashboard`, `fuzzy` — pure logic consumed by the UI thread.
//! * `mock` — in-process fake API server (feature `mock`).

pub mod dashboard;
pub mod discovery;
pub mod format;
pub mod fuzzy;
pub mod kubeconfig;
#[cfg(feature = "mock")]
pub mod mock;
pub mod model;
pub mod object;
pub mod provider;
pub mod session;
pub mod table;
pub mod types;
pub mod watch;
