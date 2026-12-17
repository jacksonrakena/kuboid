//! From a line of a page's metrics section to the numbers the renderer draws.
//!
//! A [`MetricsBlock`] names what to show; the numbers live in the [`MetricsStore`] and change
//! with every poll. [`resolve`] joins the two at paint time, so the renderer computes nothing
//! and the page is never rebuilt for a poll.

use super::{Budget, MAX_ROLLUP_BUDGETS, Members, MetricsDemand, MetricsStore, NodeBudget, PodKey, Usage};
use crate::pages::{BudgetSource, MetricsBlock, MetricsLine};

/// One line, resolved.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LineView {
    /// `None`: nothing reports (no sample yet, or the pods are not running).
    pub usage: Option<Usage>,
    /// Requests and limits to measure against; empty while unknown, when there are none, and
    /// for a node (see `node`).
    pub budget: Budget,
    /// A node line: what the node offers.
    pub node: Option<NodeBudget>,
    /// `(members with a sample, members)`: "5 of 6 pods reporting".
    pub reporting: (usize, usize),
    /// `(pods whose budget is known, pods)` behind `budget`. When the two differ the budget is
    /// a partial sum and should not be drawn as a total.
    pub budgets: (usize, usize),
    /// Unix seconds of the newest sample in `usage`.
    pub at: Option<i64>,
}

impl LineView {
    /// Whether `budget` covers every member (so a bar against it means something).
    pub fn budget_complete(&self) -> bool {
        self.budgets.0 == self.budgets.1
    }
}

/// The numbers of `line`, read from the answers to `demands` (the block's).
pub fn resolve(line: &MetricsLine, store: &MetricsStore, demands: &[MetricsDemand]) -> LineView {
    let members = line.members.len();
    let sample = store.current(&line.members, demands);
    let mut view = LineView {
        usage: sample.map(|sample| sample.usage),
        reporting: (sample.map_or(0, |sample| sample.reporting as usize), members),
        at: sample.map(|sample| sample.at),
        ..LineView::default()
    };
    match &line.budget {
        BudgetSource::Known(budget) => {
            view.budget = *budget;
            view.budgets = (members, members);
        }
        BudgetSource::Node(node) => view.node = Some(*node),
        BudgetSource::None => {}
        BudgetSource::PodSpecs => match &line.members {
            Members::Pods(pods) => {
                // Too many to fetch: usage only.
                if pods.len() <= MAX_ROLLUP_BUDGETS {
                    let (budget, known) = store.budget_sum(pods);
                    view.budget = budget;
                    view.budgets = (known, pods.len());
                } else {
                    view.budgets = (0, pods.len());
                }
            }
            Members::Pod(key) => {
                let budget = store.budget(key);
                view.budgets = (usize::from(budget.is_some()), 1);
                view.budget = budget.map(|budget| budget.total).unwrap_or_default();
            }
            Members::Container(key, container) => {
                let budget = store.budget(key).and_then(|budget| budget.container(container).copied());
                view.budgets = (usize::from(budget.is_some()), 1);
                view.budget = budget.unwrap_or_default();
            }
            Members::Node(_) => {}
        },
    }
    view
}

/// Asks the store for the pod specs behind the block's `PodSpecs` budgets, if any are
/// missing. Call it after the page was rebuilt; it is cheap, bounded and deduplicated.
///
/// One list by label selector when the block polls a selector, else one GET per pod. Nothing
/// is asked when more than [`MAX_ROLLUP_BUDGETS`] pods are involved.
pub fn request_budgets(block: &MetricsBlock, store: &MetricsStore) {
    if block.total.budget != BudgetSource::PodSpecs {
        return;
    }
    let pods: &[PodKey] = match &block.total.members {
        Members::Pods(pods) => pods,
        Members::Pod(key) => std::slice::from_ref(key),
        _ => return,
    };
    if pods.is_empty() || pods.len() > MAX_ROLLUP_BUDGETS {
        return;
    }
    let (_, known) = store.budget_sum(pods);
    if known == pods.len() {
        return;
    }
    match block.demands.as_slice() {
        [MetricsDemand::SelectedPods { namespace, label_selector }] => {
            store.want_selected_budgets(namespace.as_deref(), label_selector);
        }
        _ => {
            let missing: Vec<PodKey> = pods.iter().filter(|key| store.budget(key).is_none()).cloned().collect();
            store.want_budgets(&missing);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use smallvec::smallvec;

    use super::*;
    use crate::metrics::store::Data;
    use crate::metrics::{ContainerSample, NodeSample, NodeSamples, PodBudget, PodSample, PodSamples, SeriesId};
    use crate::pages::LineKind;

    const MI: u64 = 1 << 20;

    fn pods(at: i64, pods: &[(&str, &str, u64)]) -> Data {
        let mut samples = PodSamples::default();
        for (namespace, name, cpu) in pods {
            let main = Usage { cpu_nanos: *cpu, memory_bytes: 100 * MI };
            let side = Usage { cpu_nanos: 1, memory_bytes: MI };
            let sample = PodSample {
                usage: Usage { cpu_nanos: cpu + 1, memory_bytes: 101 * MI },
                containers: smallvec![
                    ContainerSample { name: "main".into(), usage: main },
                    ContainerSample { name: "side".into(), usage: side },
                ],
                at,
                window_ms: 15_000,
            };
            samples.by_namespace.entry((*namespace).into()).or_default().insert((*name).into(), sample);
            samples.len += 1;
        }
        Data::Pods(Arc::new(samples))
    }

    fn line(members: Members, budget: BudgetSource) -> MetricsLine {
        MetricsLine {
            series: SeriesId::new("s"),
            label: "line".into(),
            kind: LineKind::Total,
            link: None,
            members,
            budget,
            sparkline: false,
        }
    }

    fn budget(cpu_request: u64, memory_limit: u64) -> Budget {
        Budget { cpu_request: Some(cpu_request), memory_limit: Some(memory_limit), ..Budget::default() }
    }

    #[test]
    fn a_pod_and_its_containers() {
        let store = MetricsStore::for_tests();
        let key = PodKey::new("a", "web");
        let demand = MetricsDemand::Pod(key.clone());
        let total = line(Members::Pod(key.clone()), BudgetSource::Known(budget(500, 512 * MI)));
        // Nothing answered yet.
        let view = resolve(&total, &store, std::slice::from_ref(&demand));
        assert_eq!((view.usage, view.reporting, view.at), (None, (0, 1), None));
        assert_eq!((view.budget, view.budgets), (budget(500, 512 * MI), (1, 1)));
        assert!(view.budget_complete());

        store.inject(&demand, pods(100, &[("a", "web", 40)]));
        let view = resolve(&total, &store, std::slice::from_ref(&demand));
        assert_eq!(view.usage, Some(Usage { cpu_nanos: 41, memory_bytes: 101 * MI }));
        assert_eq!((view.reporting, view.at), ((1, 1), Some(100)));

        let container = line(Members::Container(key.clone(), "side".into()), BudgetSource::Known(Budget::default()));
        let view = resolve(&container, &store, std::slice::from_ref(&demand));
        assert_eq!(view.usage, Some(Usage { cpu_nanos: 1, memory_bytes: MI }));
        let gone = line(Members::Container(key, "init".into()), BudgetSource::None);
        assert_eq!(resolve(&gone, &store, std::slice::from_ref(&demand)).usage, None);
    }

    #[test]
    fn a_rollup_sums_usage_and_cached_budgets() {
        let store = MetricsStore::for_tests();
        let demand = MetricsDemand::SelectedPods { namespace: Some("a".into()), label_selector: "app=web".into() };
        let keys: Arc<[PodKey]> = ["web-1", "web-2", "web-3"].into_iter().map(|name| PodKey::new("a", name)).collect();
        let total = line(Members::Pods(keys.clone()), BudgetSource::PodSpecs);
        store.inject(&demand, pods(100, &[("a", "web-1", 10), ("a", "web-2", 20), ("a", "other", 99)]));

        let view = resolve(&total, &store, std::slice::from_ref(&demand));
        assert_eq!(view.usage.map(|usage| usage.cpu_nanos), Some(32));
        assert_eq!(view.reporting, (2, 3), "two of three pods reporting");
        assert_eq!((view.budget, view.budgets), (Budget::default(), (0, 3)));
        assert!(!view.budget_complete());

        let pod_budget =
            PodBudget { total: budget(100, 256 * MI), containers: smallvec![("main".into(), budget(100, 256 * MI))] };
        for key in keys.iter().take(2) {
            store.inject_budget(key.clone(), pod_budget.clone());
        }
        let view = resolve(&total, &store, std::slice::from_ref(&demand));
        assert_eq!((view.budget, view.budgets), (budget(200, 512 * MI), (2, 3)));
        store.inject_budget(keys[2].clone(), pod_budget);
        let view = resolve(&total, &store, std::slice::from_ref(&demand));
        assert_eq!((view.budget, view.budgets), (budget(300, 768 * MI), (3, 3)));

        // A pod line of the same block reads its own budget; a container line its container's.
        let pod = line(Members::Pod(keys[0].clone()), BudgetSource::PodSpecs);
        let view = resolve(&pod, &store, std::slice::from_ref(&demand));
        assert_eq!(
            (view.usage.map(|u| u.cpu_nanos), view.budget, view.budgets),
            (Some(11), budget(100, 256 * MI), (1, 1))
        );
        let container = line(Members::Container(keys[0].clone(), "main".into()), BudgetSource::PodSpecs);
        assert_eq!(resolve(&container, &store, std::slice::from_ref(&demand)).budget, budget(100, 256 * MI));
        let unknown = line(Members::Pod(PodKey::new("a", "other")), BudgetSource::PodSpecs);
        assert_eq!(resolve(&unknown, &store, std::slice::from_ref(&demand)).budgets, (0, 1));

        // Nothing reporting at all.
        let idle = line(Members::Pods([PodKey::new("a", "nope")].into_iter().collect()), BudgetSource::PodSpecs);
        let view = resolve(&idle, &store, std::slice::from_ref(&demand));
        assert_eq!((view.usage, view.reporting), (None, (0, 1)));
    }

    #[test]
    fn a_line_falls_back_to_any_demand_that_has_the_pod() {
        let store = MetricsStore::for_tests();
        let key = PodKey::new("a", "web");
        store.inject(&MetricsDemand::NamespacePods("a".into()), pods(100, &[("a", "web", 5)]));
        let line = line(Members::Pod(key.clone()), BudgetSource::None);
        let view = resolve(&line, &store, &[MetricsDemand::Pod(key)]);
        assert_eq!(view.usage.map(|usage| usage.cpu_nanos), Some(6), "the pods table already has it");
        assert_eq!(resolve(&line, &store, &[]).reporting, (1, 1));
    }

    #[test]
    fn a_node() {
        let store = MetricsStore::for_tests();
        let node = NodeBudget {
            allocatable: Usage { cpu_nanos: 16_000_000_000, memory_bytes: 64 << 30 },
            capacity: Usage { cpu_nanos: 16_000_000_000, memory_bytes: 64 << 30 },
        };
        let demand = MetricsDemand::Node("node-a".into());
        let line = line(Members::Node("node-a".into()), BudgetSource::Node(node));
        let mut samples = NodeSamples::default();
        let usage = Usage { cpu_nanos: 3_100_000_000, memory_bytes: 24 << 30 };
        samples.by_name.insert("node-a".into(), NodeSample { usage, at: 7, window_ms: 0 });
        store.inject(&demand, Data::Nodes(Arc::new(samples)));
        let view = resolve(&line, &store, std::slice::from_ref(&demand));
        assert_eq!((view.usage, view.node, view.at), (Some(usage), Some(node), Some(7)));
        assert_eq!(view.budget, Budget::default());
    }

    #[test]
    fn budgets_are_requested_once_and_only_when_missing() {
        let block = |demands: Vec<MetricsDemand>, pods: usize| {
            let keys: Arc<[PodKey]> = (0..pods).map(|i| PodKey::new("a", format!("web-{i}"))).collect();
            MetricsBlock {
                demands,
                total: line(Members::Pods(keys), BudgetSource::PodSpecs),
                lines: Vec::new(),
                hidden: 0,
                problem: None,
            }
        };
        let selected = MetricsDemand::SelectedPods { namespace: Some("a".into()), label_selector: "app=web".into() };

        // A selector: one list.
        let store = MetricsStore::for_tests();
        request_budgets(&block(vec![selected.clone()], 3), &store);
        request_budgets(&block(vec![selected.clone()], 3), &store);
        assert_eq!(store.stats().budget_requests, 0, "nothing is sent before the poller plans");
        assert!(!store.selected_budgets_skipped(Some("a"), "app=web"));

        // No selector: one GET per missing pod.
        let store = MetricsStore::for_tests();
        store.inject_budget(PodKey::new("a", "web-0"), PodBudget::default());
        let namespace = block(vec![MetricsDemand::NamespacePods("a".into())], 3);
        request_budgets(&namespace, &store);
        assert_eq!(store.stats().budgets_cached, 1);
        for i in 1..3 {
            store.inject_budget(PodKey::new("a", format!("web-{i}")), PodBudget::default());
        }
        request_budgets(&namespace, &store);
        assert_eq!(resolve(&namespace.total, &store, &namespace.demands).budgets, (3, 3));

        // Too many pods: nothing is asked and the total shows usage only.
        let store = MetricsStore::for_tests();
        let huge = block(vec![selected], MAX_ROLLUP_BUDGETS + 1);
        request_budgets(&huge, &store);
        assert_eq!(resolve(&huge.total, &store, &huge.demands).budgets, (0, MAX_ROLLUP_BUDGETS + 1));

        // A pod page knows its budget: nothing to ask.
        let known = MetricsBlock {
            demands: vec![MetricsDemand::Pod(PodKey::new("a", "web-0"))],
            total: line(Members::Pod(PodKey::new("a", "web-0")), BudgetSource::Known(Budget::default())),
            lines: Vec::new(),
            hidden: 0,
            problem: None,
        };
        request_budgets(&known, &store);
    }
}
