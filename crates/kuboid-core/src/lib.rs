//! Kuboid's UI-independent Kubernetes engine.
//!
//! Module ownership (see each file's header):
//! * `provider`, `types` — shared contracts.
//! * `kubeconfig`, `session`, `discovery`, `table`, `watch`, `object` — the Kubernetes side (tokio).
//! * `model`, `format`, `dashboard`, `fuzzy` — pure logic consumed by the UI thread.
//! * `pages` — detail pages as data: declarative definitions, related-resource queries and the
//!   page model the app renders (pure; no I/O beyond reading the user's definition directory).
//! * `logs` — pod log streaming, bounded storage, filtering and structured rendering.
//! * `metrics` — CPU and memory usage from `metrics.k8s.io`: polling by demand, history,
//!   requests and limits.
//! * `mock` — in-process fake API server (feature `mock`).

pub mod dashboard;
pub mod discovery;
pub mod format;
pub mod fuzzy;
pub mod kubeconfig;
pub mod logs;
pub mod metrics;
#[cfg(feature = "mock")]
pub mod mock;
pub mod model;
pub mod object;
pub mod pages;
pub mod provider;
pub mod session;
pub mod table;
pub mod types;
pub mod watch;
