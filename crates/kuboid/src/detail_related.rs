//! Resolves the related-resource queries of an object page into narrowed Table stores.
//!
//! Each [`RelatedQuery`] becomes one store per engine request ([`RelatedQuery::watches`]):
//! a label / field selector list, a namespace list, or one by-name watch per name. Stores come
//! from [`StoreRegistry::acquire_related`], so they are shared with other panes asking for the
//! same thing, never with the cluster-wide tables, and dropped soon after the pane goes away.
//! The app's namespace filter is not consulted anywhere here.
//!
//! A query for the children of an object (`owned`) asks for the namespace's list with the
//! owner uids of each row captured in a column, not for a list filtered by this object's uid:
//! the request is the same for every object of the namespace, so every open page shares one
//! store per kind. Which rows belong to the object is decided when the page is built
//! (`RelatedData::narrowed`), as is any `match:` of the definition.

use std::time::Duration;

use gpui::{App, Context, Entity, Subscription};
use kuboid_core::pages::{RelatedData, RelatedQuery, RelatedSet, SetState, resolve_type};
use kuboid_core::types::{ApiErrorKind, ColumnDef, ResourceType, TableQuery, TypeKey};

use super::DetailView;
use crate::session_state::ClusterSession;
use crate::stores::{StoreHandle, StoreScope};

/// What a slot's stores were acquired for.
type WatchKey = (Option<TypeKey>, Vec<(StoreScope, TableQuery)>);

struct Slot {
    query: RelatedQuery,
    /// `None`: discovery does not offer the kind (or it cannot be listed).
    ty: Option<ResourceType>,
    /// A re-plan with an equal key keeps the handles.
    key: WatchKey,
    handles: Vec<StoreHandle>,
    _observers: Vec<Subscription>,
}

pub(super) struct RelatedResolver {
    session: Entity<ClusterSession>,
    slots: Vec<Slot>,
}

/// For each entry of `new`, the index of the entry of `old` whose watches it can keep: the
/// first unused one with an equal key. Queries are re-planned on every object update, and
/// almost always nothing changed.
pub(super) fn plan_diff<K: PartialEq>(old: &[K], new: &[K]) -> Vec<Option<usize>> {
    let mut used = vec![false; old.len()];
    new.iter()
        .map(|key| {
            let found = old.iter().enumerate().position(|(at, known)| !used[at] && known == key)?;
            used[found] = true;
            Some(found)
        })
        .collect()
}

impl RelatedResolver {
    pub fn new(session: Entity<ClusterSession>) -> Self {
        Self { session, slots: Vec::new() }
    }

    /// Diffs the new plan against the current slots by (target type, requests): unchanged
    /// slots keep their watches, new ones acquire, the rest are dropped.
    pub fn sync(&mut self, queries: Vec<RelatedQuery>, cx: &mut Context<DetailView>) {
        let session = self.session.read(cx);
        let registry = session.registry().clone();
        let planned: Vec<(RelatedQuery, Option<ResourceType>, WatchKey)> = queries
            .into_iter()
            .map(|query| {
                let ty = resolve_type(session.types(), &query.target).filter(|ty| ty.listable()).cloned();
                let watches = ty.as_ref().map(|ty| query.watches(ty)).unwrap_or_default();
                let key = (
                    ty.as_ref().map(|ty| ty.key.clone()),
                    watches.into_iter().map(|(scope, query)| (StoreScope::from(scope), query)).collect(),
                );
                (query, ty, key)
            })
            .collect();

        let old_keys: Vec<&WatchKey> = self.slots.iter().map(|slot| &slot.key).collect();
        let new_keys: Vec<&WatchKey> = planned.iter().map(|(_, _, key)| key).collect();
        let kept = plan_diff(&old_keys, &new_keys);
        let mut old: Vec<Option<Slot>> = std::mem::take(&mut self.slots).into_iter().map(Some).collect();

        for ((query, ty, key), kept) in planned.into_iter().zip(kept) {
            let slot = match kept.and_then(|at| old[at].take()) {
                Some(slot) => Slot { query, ty, ..slot },
                None => {
                    let handles: Vec<StoreHandle> = match &ty {
                        Some(ty) => key
                            .1
                            .iter()
                            .map(|(scope, query)| {
                                registry.update(cx, |registry, cx| {
                                    registry.acquire_related(ty, scope.clone(), query.clone(), cx)
                                })
                            })
                            .collect(),
                        None => Vec::new(),
                    };
                    let observers = handles
                        .iter()
                        .map(|handle| cx.observe(handle.store(), |this, _, cx| this.related_changed(cx)))
                        .collect();
                    Slot { query, ty, key, handles, _observers: observers }
                }
            };
            self.slots.push(slot);
        }
        // Whatever is left in `old` is dropped here: its stores idle out.
    }

    /// Borrows columns and rows straight from the stores: no copies.
    pub fn data<'a>(&'a self, cx: &'a App) -> RelatedData<'a> {
        let sets = self
            .slots
            .iter()
            .map(|slot| {
                let stores = || slot.handles.iter().map(|handle| handle.read(cx));
                let failure = stores().find_map(|store| store.failure());
                let state = match failure {
                    Some(error) if error.kind == ApiErrorKind::Forbidden => {
                        SetState::Forbidden(error.message.as_str().into())
                    }
                    Some(error) => SetState::Failed(error.message.as_str().into()),
                    // A by-name lookup has answered when every name has.
                    None if stores().all(|store| store.model().has_loaded()) => SetState::Ready,
                    None => SetState::Loading,
                };
                const NO_COLUMNS: &[ColumnDef] = &[];
                // The stores of one slot list one type: the first that knows its columns speaks
                // for all (a by-name store that found nothing may have none yet).
                let columns = stores()
                    .map(|store| &**store.model().columns())
                    .find(|columns| !columns.is_empty())
                    .unwrap_or(NO_COLUMNS);
                let rows = stores()
                    .filter(|store| store.model().columns().len() == columns.len())
                    .flat_map(|store| store.model().rows())
                    .collect();
                RelatedSet { query: &slot.query, ty: slot.ty.as_ref(), state, columns, rows }
            })
            .collect();
        RelatedData { sets }
    }

    /// Stores held for the page.
    pub fn store_count(&self) -> usize {
        self.slots.iter().map(|slot| slot.handles.len()).sum()
    }

    /// Restarts the failed stores of the query `id` (and of its expansions `id/0`, ...).
    pub fn retry(&mut self, id: &str, cx: &mut App) {
        for slot in self.slots.iter().filter(|slot| slot.query.base_id() == id) {
            for handle in &slot.handles {
                handle.store().update(cx, |store, cx| store.restart(cx));
            }
        }
    }

    /// Tells every store how long this pane takes to digest a change, so a busy store paces
    /// its batches to what the page can show.
    pub fn report_cost(&self, cost: Duration, cx: &mut App) {
        for handle in self.slots.iter().flat_map(|slot| &slot.handles) {
            handle.store().update(cx, |store, _| store.report_view_cost(cost));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replan_keeps_what_did_not_change() {
        // Nothing changed: every slot keeps its watches, in place.
        assert_eq!(plan_diff(&["pods", "sts", "svc"], &["pods", "sts", "svc"]), [Some(0), Some(1), Some(2)]);
        // One selector changed, one query appeared, one went away.
        assert_eq!(plan_diff(&["pods", "sts", "svc"], &["pods2", "svc", "jobs"]), [None, Some(2), None]);
        // Reordered queries find their watches.
        assert_eq!(plan_diff(&["a", "b"], &["b", "a"]), [Some(1), Some(0)]);
        // Two queries asking for the same thing each get their own slot; an old one is reused once.
        assert_eq!(plan_diff(&["a"], &["a", "a"]), [Some(0), None]);
        assert_eq!(plan_diff(&["a", "a"], &["a", "a", "a"]), [Some(0), Some(1), None]);
        assert_eq!(plan_diff::<&str>(&[], &["a"]), [None]);
        assert!(plan_diff(&["a"], &[]).is_empty());
    }

    #[test]
    fn watch_keys_compare_by_type_scope_and_query() {
        let key = |plural: &str, ns: Option<&str>, selector: Option<&str>| -> WatchKey {
            let scope = ns.map_or(StoreScope::All, |ns| StoreScope::Namespace(ns.into()));
            let query = TableQuery { label_selector: selector.map(str::to_owned), ..TableQuery::default() };
            (Some(TypeKey::new("", "v1", plural)), vec![(scope, query)])
        };
        let old = [key("pods", Some("a"), Some("app=x")), key("services", Some("a"), None)];
        let same = [key("pods", Some("a"), Some("app=x")), key("services", Some("a"), None)];
        assert_eq!(plan_diff(&old, &same), [Some(0), Some(1)]);
        // Another namespace, another selector or another type is another watch.
        assert_eq!(plan_diff(&old, &[key("pods", Some("b"), Some("app=x"))]), [None]);
        assert_eq!(plan_diff(&old, &[key("pods", Some("a"), Some("app=y"))]), [None]);
        assert_eq!(plan_diff(&old, &[key("configmaps", Some("a"), None)]), [None]);
        // A kind the cluster does not serve has nothing to keep, and is equal to itself.
        let unserved: WatchKey = (None, Vec::new());
        assert_eq!(plan_diff(std::slice::from_ref(&unserved), std::slice::from_ref(&unserved)), [Some(0)]);
    }
}
