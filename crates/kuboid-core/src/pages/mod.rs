//! Detail pages as data: `(object JSON, related rows) -> Page`.
//!
//! One evaluator and one renderer serve every kind. A page is a declarative definition
//! ([`def`], YAML): built-in kinds are embedded files under `kinds/`, a user's CRD pages are
//! files in the state directory, and the fallback for everything else is itself an embedded
//! definition (`generic.yaml`). A built-in may add Rust hooks where logic is richer than the
//! format ([`Builtin::queries`], [`Builtin::extend`]).
//!
//! ```text
//!   YAML ──parse──> PageDef ──compile──> CompiledPage ─┐
//!                                                      ├─ PageSpec::queries(obj) -> [RelatedQuery]
//!   KubeObject ────────────────────────────────────────┤        │ (the app watches them)
//!                                                      │        v
//!                                                      └─ PageSpec::build(obj, RelatedData) -> Page
//! ```
//!
//! Nothing here knows about gpui and nothing does I/O except [`PageRegistry::with_user_dir`].
//! Evaluation never fails: whatever is wrong with a definition is found by [`compile`] and
//! reported as a [`DefError`]; whatever an object lacks is simply not shown.
//!
//! Related resources ([`related`]) are queries the app resolves with narrowed Table watches
//! (label / field selectors, by name) or with one list per namespace that captures owner uids
//! (children), shared by every page. The namespace filter of the app is never involved.

pub mod builtin;
pub mod compile;
mod cond;
pub mod def;
mod eval;
mod generic;
pub mod health;
mod kinds;
#[cfg(test)]
mod metrics_tests;
#[cfg(all(test, feature = "mock"))]
mod mock_tests;
pub mod model;
pub mod path;
pub mod registry;
pub mod related;
pub mod template;
#[cfg(test)]
pub(crate) mod testing;

pub use compile::DefError;
pub use health::{Health, StatusRule};
pub use model::*;
pub use registry::{Builtin, ExtendFn, PageRegistry, PageSpec, QueriesFn};
pub use related::{
    NOTHING_REFERENCED, NameRef, QueryScope, RelatedData, RelatedQuery, RelatedSet, RowFilter, Select, SetState, Sort,
    TypeRef, merged_view, resolve_type, section_summary, view,
};

use crate::types::ResourceType;

/// What evaluation needs besides the object and its related rows.
#[derive(Clone, Copy)]
pub struct PageContext<'a> {
    /// Type of the object being shown.
    pub ty: &'a ResourceType,
    /// Discovery, to turn kinds into links and queries.
    pub types: &'a [ResourceType],
    /// Unix seconds.
    pub now: i64,
    /// `metadata.name` of the object being shown (labels of "open table" links).
    pub object_name: &'a str,
}
