//! The self-test's steps for resource metrics: the `CPU` and `Memory` columns of the pods and
//! nodes tables (arriving, repainting without a recompute, sorting, widths), the metrics
//! sections of a pod, an OpenSearch cluster and a Deployment, the quiet states (a namespace
//! whose metrics may not be read, a cluster without the API), and that nothing is polled for a
//! tab in the background.
//!
//! Run with `KUBOID_METRICS_INTERVAL_MS=1000`, or the steps that wait for polls take the
//! product's 15 and 30 seconds each and time out. The demo clusters' values change every 15
//! seconds whatever the interval, so the steps that wait for a value to change allow for that.
//!
//! What the mock serves is counted for the whole process by `kuboid_core::mock::metrics_activity`
//! (requests so far): that is how polling that should have stopped is seen from here.
//!
//! Starts with one window holding one tab, the script's first workspace, and leaves that tab
//! on the route it was on. Whatever else is left behind is for `selftest_tabs::tidy_up`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{AnyWindowHandle, App, AsyncApp, Entity};
use kuboid_core::metrics::{MetricsDemand, MetricsIntervals, parse_cpu};
use kuboid_core::mock::{METRICS_FORBIDDEN_NAMESPACE, MockMetrics, MockProvider, metrics_activity};
use kuboid_core::types::{ObjectRef, ResourceType, Scope};

use crate::metrics::{INTERVAL_ENV, NODE_COLUMN_WIDTH, POD_COLUMN_WIDTH, parse_interval};
use crate::nav::{ObjectTab, Route};
use crate::selftest::{
    MetricsSnapshot, Report, TableSelfTest as _, TableSnapshot, detail_snapshot, eventually, eventually_within, press,
    say, sleep, table_snapshot, wait_for,
};
use crate::selftest_tabs::{tabs_of, ws_at};
use crate::session_state::ClusterSession;
use crate::window_shell::WindowShell;
use crate::workspace::Workspace;

/// The demo clusters' values change this often, whatever the poll interval.
const BUCKET: Duration = Duration::from_secs(15);

/// The timing in force: the narrow interval and the linger.
fn timing(session: &Entity<ClusterSession>, cx: &App) -> MetricsIntervals {
    session.read(cx).metrics().read(cx).store().intervals()
}

fn column<'a>(snapshot: &'a TableSnapshot, name: &str) -> Option<(usize, &'a crate::selftest::ColumnWidth)> {
    snapshot.columns.iter().enumerate().find(|(_, column)| column.name == name)
}

fn has_metric_columns(snapshot: &TableSnapshot) -> bool {
    column(snapshot, "CPU").is_some() && column(snapshot, "Memory").is_some()
}

/// Requests the engine has sent for pod metrics so far, whichever demands the table chose.
fn pod_requests(session: &Entity<ClusterSession>, cx: &App) -> u64 {
    let stats = session.read(cx).metrics().read(cx).store().stats();
    let pods = stats.demands.iter().filter(|stats| stats.demand != MetricsDemand::AllNodes);
    pods.map(|stats| stats.requests).sum()
}

/// Opens `r` and waits until its page has a metrics section for which `probe` holds.
async fn open_metrics(
    workspace: &Entity<Workspace>,
    r: &ObjectRef,
    timeout: Duration,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    mut probe: impl FnMut(&MetricsSnapshot) -> bool,
) -> Result<Option<MetricsSnapshot>, String> {
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    cx.update(|cx| nav.navigate(Route::Object { r: r.clone(), tab: ObjectTab::Overview }, cx));
    let section = |cx: &App| {
        matches!(workspace.read(cx).route(), Route::Object { r: shown, .. } if shown == r).then_some(())?;
        detail_snapshot(workspace, cx)?.page?.metrics.into_iter().next()
    };
    wait_for(cx, &format!("the page of {}", r.url_path()), |cx| {
        matches!(workspace.read(cx).route(), Route::Object { r: shown, .. } if shown == r).then_some(())?;
        detail_snapshot(workspace, cx)?.page.map(|_| ())
    })
    .await?;
    eventually_within(timeout, window, cx, |_, cx| section(cx).is_some_and(|metrics| probe(&metrics))).await?;
    let found = cx.update(|cx| section(cx));
    if let Some(metrics) = &found {
        let labels: Vec<&str> = metrics.lines.iter().map(|line| line.label.as_str()).collect();
        say(format!(
            "{}: section {:?} is {} for {:?}, lines {labels:?}",
            r.url_path(),
            metrics.section,
            metrics.phase,
            metrics.demands
        ));
    }
    Ok(found)
}

/// Whether the mock's request count stays where it is for `over`.
async fn quiet(over: Duration, cx: &mut AsyncApp) -> (bool, u64) {
    let before = metrics_activity();
    sleep(cx, over).await;
    let after = metrics_activity();
    (after == before, after)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn metrics(
    demo: &str,
    window: AnyWindowHandle,
    shell: &Entity<WindowShell>,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let Some(config) = MockProvider::config_for(demo) else {
        say("SKIP: metrics (not a demo cluster)");
        return Ok(());
    };
    if parse_interval(std::env::var(INTERVAL_ENV).ok().as_deref()).is_none_or(|narrow| narrow > Duration::from_secs(2))
    {
        say(format!("SKIP: metrics (set {INTERVAL_ENV}=1000: the steps wait for several polls)"));
        return Ok(());
    }
    let origin = cx.update(|cx| workspace.read(cx).route().clone());
    let outcome = match config.metrics {
        MockMetrics::Served => served(demo, window, shell, workspace, session, pods, cx, report).await,
        MockMetrics::Absent => absent(window, workspace, session, pods, cx, report).await,
        other => {
            say(format!("SKIP: metrics (this demo cluster's metrics API is {other:?})"));
            Ok(())
        }
    };
    // The first tab goes back to where it was, whatever happened above.
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    cx.update(|cx| nav.navigate(origin.clone(), cx));
    let back = wait_for(cx, "the first tab to return to its route", |cx| {
        (*workspace.read(cx).route() == origin).then_some(())
    })
    .await;
    outcome.and(back)
}

/// Steps 1 to 9, on a cluster that serves metrics.
#[allow(clippy::too_many_arguments)]
async fn served(
    demo: &str,
    window: AnyWindowHandle,
    shell: &Entity<WindowShell>,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let ws = workspace;
    let nav = cx.update(|cx| ws.read(cx).navigator().clone());
    let intervals = cx.update(|cx| timing(session, cx));
    let poll = intervals.all_pods.max(intervals.narrow);
    let churn = MockProvider::config_for(demo).map_or(0., |config| config.churn_per_second);
    let table = |cx: &App| table_snapshot(ws, cx);

    // 1. The pods table: the columns arrive with the first answer.
    cx.update(|cx| nav.navigate(Route::Table(pods.key.clone()), cx));
    wait_for(cx, "the pods table", |cx| table(cx).filter(|s| s.visible_rows > 0)).await?;
    let arrived = eventually_within(Duration::from_secs(5), window, cx, |_, cx| {
        table(cx).is_some_and(|s| has_metric_columns(&s) && s.metric_cells.iter().any(|(_, cpu, _)| !cpu.is_empty()))
    })
    .await?;
    let first = cx.update(|cx| table(cx)).ok_or("the pods table is gone")?;
    report.check("pods: CPU and Memory appear within 5 s and a visible row has a value", arrived);
    if !arrived {
        return Err("the pods table has no metric columns".into());
    }
    let (cpu_at, age_at) = (column(&first, "CPU").map(|(at, _)| at), column(&first, "Age").map(|(at, _)| at));
    report.check(
        "pods: the two columns sit together before Age, at their fixed width",
        cpu_at.zip(age_at).is_some_and(|(cpu, age)| cpu + 2 == age)
            && column(&first, "Memory").map(|(at, _)| at) == cpu_at.map(|at| at + 1)
            && ["CPU", "Memory"]
                .iter()
                .all(|name| column(&first, name).is_some_and(|(_, c)| c.width == POD_COLUMN_WIDTH)),
    );

    // 2. New answers repaint: the values change, the view is not recomputed for them and no
    // column moves.
    let texts = |s: &TableSnapshot| -> HashMap<Arc<str>, (String, String)> {
        s.metric_cells.iter().map(|(name, cpu, memory)| (name.clone(), (cpu.clone(), memory.clone()))).collect()
    };
    let before = texts(&first);
    let changed = eventually_within(BUCKET + Duration::from_secs(5), window, cx, |_, cx| {
        table(cx).is_some_and(|s| {
            texts(&s).iter().any(|(name, now)| before.get(name).is_some_and(|then| !then.0.is_empty() && then != now))
        })
    })
    .await?;
    let second = cx.update(|cx| table(cx)).ok_or("the pods table is gone")?;
    report.check("pods: the values of visible rows change with the polls", changed);
    report.check(
        format!("pods: no recompute was caused by a poll ({} so far)", second.metric_recomputes),
        second.metric_recomputes == first.metric_recomputes,
    );
    let widths = |s: &TableSnapshot| s.columns.iter().map(|c| (c.name.clone(), c.width)).collect::<Vec<_>>();
    let metric_widths = |s: &TableSnapshot| {
        widths(s).into_iter().filter(|(name, _)| name == "CPU" || name == "Memory").collect::<Vec<_>>()
    };
    // Rows that come and go on a cluster that changes by itself may widen a fitted column.
    let same =
        if churn == 0. { widths(&first) == widths(&second) } else { metric_widths(&first) == metric_widths(&second) };
    report.check("pods: no column width changed with the polls", same);

    // 3. Sorted by CPU, largest first: one recompute per answer, the selection stays.
    let pane = cx.update(|cx| ws.read(cx).table_pane().cloned()).ok_or("the table pane is gone")?;
    let selected = cx.update(|cx| pane.update(cx, |pane, cx| pane.selftest_select_row(3, cx)));
    let chosen = cx.update(|cx| table(cx)).and_then(|s| s.selected.map(|(_, name)| name));
    let sorted = cx.update(|cx| pane.update(cx, |pane, cx| pane.selftest_sort_by_column("CPU", true, cx)));
    let ordered = eventually(window, cx, |_, cx| {
        table(cx).is_some_and(|s| {
            let values: Vec<Option<u64>> = s.metric_cells.iter().map(|(_, cpu, _)| parse_cpu(cpu)).collect();
            values.len() >= 2 && values[0].is_some() && values[0] >= values[1]
        })
    })
    .await?;
    report.check("pods: sorted by CPU descending, the first row uses at least what the second does", sorted && ordered);
    let (recomputes, requests) =
        cx.update(|cx| (table(cx).map_or(0, |s| s.metric_recomputes), pod_requests(session, cx)));
    sleep(cx, poll * 3 + Duration::from_millis(500)).await;
    let (snapshot, answered) = cx.update(|cx| (table(cx), pod_requests(session, cx) - requests));
    let snapshot = snapshot.ok_or("the pods table is gone")?;
    let resorted = u64::from(snapshot.metric_recomputes - recomputes);
    report.check(
        format!("pods: sorted by usage, each answer re-sorts once ({resorted} recomputes for {answered} answers)"),
        resorted >= 1 && resorted <= answered + 1,
    );
    report.check(
        "pods: the selected row stays selected while the order changes under it",
        selected && chosen.is_some() && snapshot.selected.map(|(_, name)| name) == chosen,
    );
    cx.update(|cx| pane.update(cx, |pane, cx| pane.selftest_sort_by_column("", false, cx)));
    drop(pane);

    // 4. The nodes table.
    let nodes = cx.update(|cx| session.read(cx).find_type("nodes").cloned()).ok_or("discovery did not report nodes")?;
    cx.update(|cx| nav.navigate(Route::Table(nodes.key.clone()), cx));
    wait_for(cx, "the nodes table", |cx| table(cx).filter(|s| s.visible_rows > 0)).await?;
    let percentages = |s: &TableSnapshot| -> Vec<Option<f64>> {
        let cells = s.metric_cells.iter().flat_map(|(_, cpu, memory)| [cpu, memory]);
        cells.map(|text| text.rsplit_once(" / ")?.1.strip_suffix('%')?.parse().ok()).collect()
    };
    let shown = eventually_within(Duration::from_secs(8), window, cx, |_, cx| {
        table(cx).is_some_and(|s| {
            let shares = percentages(&s);
            has_metric_columns(&s) && !shares.is_empty() && shares.iter().all(Option::is_some)
        })
    })
    .await?;
    let snapshot = cx.update(|cx| table(cx)).ok_or("the nodes table is gone")?;
    report.check(
        "nodes: CPU and Memory are shown with the share of allocatable, each between 0 and 100%",
        shown
            && percentages(&snapshot).iter().all(|share| share.is_some_and(|share| (0. ..=100.).contains(&share)))
            && column(&snapshot, "CPU").is_some_and(|(_, c)| c.width == NODE_COLUMN_WIDTH),
    );

    // 5. A pod: a line per running container, and a history that grows.
    let cluster = MockProvider::config_for(demo).and_then(|config| config.opensearch_cluster(0));
    let search = cx.update(|cx| session.read(cx).find_type("opensearchclusters").cloned());
    if let (Some((namespace, name)), Some(search)) = (&cluster, &search) {
        let namespace: Arc<str> = namespace.as_str().into();
        let pod = ObjectRef {
            ty: pods.key.clone(),
            namespace: Some(namespace.clone()),
            name: format!("{name}-nodes-green-0").into(),
        };
        let ready = |m: &MetricsSnapshot| m.phase == "ready" && m.total.usage.is_some();
        let section = open_metrics(ws, &pod, Duration::from_secs(8), window, cx, ready).await?;
        let containers = cx
            .update(|cx| detail_snapshot(ws, cx))
            .and_then(|snapshot| snapshot.page)
            .and_then(|page| page.sections.iter().find(|(id, ..)| id == "containers").map(|(_, _, rows)| *rows))
            .unwrap_or(0);
        let lines = section.as_ref().map_or(0, |m| m.lines.len());
        say(format!("pod {}: {lines} metric lines for {containers} containers", pod.name));
        report.check(
            "pod: the metrics section has a line for every container that runs, each with a value",
            section.as_ref().is_some_and(|m| {
                ready(m) && m.polled && lines > 0 && lines <= containers && m.lines.iter().all(|l| l.usage.is_some())
            }),
        );
        let grown = eventually_within(BUCKET * 2 + Duration::from_secs(5), window, cx, |_, cx| {
            detail_snapshot(ws, cx)
                .and_then(|snapshot| snapshot.page)
                .is_some_and(|page| page.metrics.first().is_some_and(|m| m.total.history >= 2))
        })
        .await?;
        report.check("pod: the total's history has at least two samples after a while", grown);

        // 6. An OpenSearch cluster: a line per node pool, adding up to the total.
        let r = ObjectRef { ty: search.key.clone(), namespace: Some(namespace), name: (*name).into() };
        let section = open_metrics(ws, &r, Duration::from_secs(8), window, cx, |m| {
            m.phase == "ready" && m.lines.len() >= 2 && m.lines.iter().all(|l| l.usage.is_some())
        })
        .await?;
        report.check(
            "OpenSearch cluster: one line per node pool, and the total is their sum",
            section.as_ref().is_some_and(|m| {
                let sum = m.lines.iter().filter_map(|l| l.usage).fold((0u64, 0u64), |a, u| (a.0 + u.0, a.1 + u.1));
                m.lines.len() >= 2
                    && m.total.usage == Some(sum)
                    && m.total.reporting.1 == m.lines.iter().map(|l| l.reporting.1).sum::<usize>()
            }),
        );
    } else {
        say("SKIP: metrics of a pod and an OpenSearch cluster (this demo cluster has none)");
    }

    // 7. A Deployment: the pods summed, and how many of them report.
    let deployments =
        cx.update(|cx| session.read(cx).find_type("deploy").cloned()).ok_or("discovery did not report deployments")?;
    let deployment =
        ObjectRef { ty: deployments.key.clone(), namespace: Some("default".into()), name: "api-gateway".into() };
    let section = open_metrics(ws, &deployment, Duration::from_secs(8), window, cx, |m| m.phase == "ready").await?;
    let reporting = section.as_ref().map(|m| m.total.reporting);
    report.check(
        format!("Deployment: the metrics section says how many pods report ({reporting:?})"),
        section.as_ref().is_some_and(|m| m.phase == "ready" && m.total.usage.is_some())
            && reporting.is_some_and(|(have, all)| all > 0 && have > 0 && have <= all),
    );

    // 8. A pod whose metrics may not be read: one quiet line, and no request after the refusal.
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(pods, Scope::All, cx)));
    let refused = cx.update(|cx| {
        let rows = handle.read(cx).model().rows();
        rows.iter()
            .find(|row| row.namespace.as_deref() == Some(METRICS_FORBIDDEN_NAMESPACE))
            .map(|row| row.name.clone())
    });
    drop(handle);
    match refused {
        None => say(format!("SKIP: forbidden metrics (no pod in {METRICS_FORBIDDEN_NAMESPACE})")),
        Some(name) => {
            let pod = ObjectRef { ty: pods.key.clone(), namespace: Some(METRICS_FORBIDDEN_NAMESPACE.into()), name };
            let forbidden = |m: &MetricsSnapshot| m.phase == "forbidden";
            let section = open_metrics(ws, &pod, Duration::from_secs(8), window, cx, forbidden).await?;
            report.check(
                "a pod whose metrics may not be read says so in one line and shows no values",
                section.as_ref().is_some_and(|m| {
                    forbidden(m)
                        && m.note.as_deref() == Some("You are not allowed to read metrics here.")
                        && m.total.usage.is_none()
                }),
            );
            // What the pages before lingered on has stopped by now.
            sleep(cx, intervals.linger + intervals.narrow * 2).await;
            let (flat, requests) = quiet(intervals.narrow * 3, cx).await;
            report.check(format!("and a refused demand is not asked for again ({requests} requests)"), flat);
        }
    }

    // 9. In the background nothing is polled; back in front it is again.
    cx.update(|cx| nav.navigate(Route::Table(pods.key.clone()), cx));
    let polling = eventually_within(Duration::from_secs(5), window, cx, |_, cx| {
        table(cx).is_some_and(|s| has_metric_columns(&s))
    })
    .await?;
    let (flat, _) = quiet(poll * 2 + Duration::from_millis(500), cx).await;
    report.check("the pods table in the active tab is polled for", polling && !flat);
    if cx.update(|cx| tabs_of(shell, cx)) != (1, 0) {
        return Err("the metrics steps with tabs start with one tab".into());
    }
    press(window, cx, "cmd-t")?;
    let opened = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 1) && ws_at(shell, 1, cx).is_some()).await?;
    if !opened {
        return Err("cmd-t did not open a second tab".into());
    }
    // The new tab shows something that has no metrics.
    let second = cx.update(|cx| ws_at(shell, 1, cx)).ok_or("the second tab has no workspace")?;
    if let Some(namespaces) = cx.update(|cx| session.read(cx).namespaces_type().cloned()) {
        cx.update(|cx| second.read(cx).navigator().clone().navigate(Route::Table(namespaces.key.clone()), cx));
    }
    drop(second);
    sleep(cx, intervals.linger + poll * 2).await;
    let (flat, requests) = quiet(poll * 3, cx).await;
    report
        .check(format!("with its tab in the background the table is no longer polled for ({requests} requests)"), flat);
    press(window, cx, "cmd-1")?;
    let front = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 0)).await?;
    let resumed =
        eventually_within(poll * 2 + Duration::from_secs(1), window, cx, move |_, _| metrics_activity() > requests)
            .await?;
    report.check("back in the foreground it is polled for again within two intervals", front && resumed);
    press(window, cx, "cmd-2")?;
    press(window, cx, "cmd-w")?;
    let closed = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (1, 0)).await?;
    report.check("the second tab is closed again", closed);
    Ok(())
}

/// Step 10, on a cluster without the API: nothing is shown and nothing is asked.
async fn absent(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let intervals = cx.update(|cx| timing(session, cx));
    cx.update(|cx| nav.navigate(Route::Table(pods.key.clone()), cx));
    wait_for(cx, "the pods table", |cx| table_snapshot(workspace, cx).filter(|s| s.visible_rows > 0)).await?;
    sleep(cx, intervals.all_pods * 2).await;
    let snapshot = cx.update(|cx| table_snapshot(workspace, cx)).ok_or("the pods table is gone")?;
    report.check(
        "without the metrics API the pods table has no CPU or Memory column",
        column(&snapshot, "CPU").is_none() && column(&snapshot, "Memory").is_none() && snapshot.metric_cells.is_empty(),
    );
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(pods, Scope::All, cx)));
    let pod = cx.update(|cx| {
        let row = handle.read(cx).model().rows().first()?;
        Some(ObjectRef { ty: pods.key.clone(), namespace: row.namespace.clone(), name: row.name.clone() })
    });
    drop(handle);
    let pod = pod.ok_or("the cluster has no pod")?;
    let unsupported = |m: &MetricsSnapshot| m.phase == "unsupported";
    let section = open_metrics(workspace, &pod, Duration::from_secs(5), window, cx, unsupported).await?;
    report.check(
        "and a pod's page says in one line that the cluster does not serve metrics",
        section.as_ref().is_some_and(|m| {
            unsupported(m) && m.note.as_deref() == Some("This cluster does not serve metrics (metrics.k8s.io).")
        }),
    );
    sleep(cx, intervals.narrow * 2).await;
    let requests = metrics_activity();
    report.check(format!("nothing was ever asked of the metrics API ({requests} requests)"), requests == 0);
    Ok(())
}
