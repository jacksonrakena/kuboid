//! The self-test's steps for a pod's Logs tab: the tab by itself (containers, selection,
//! filter, highlight, level, pretty JSON, following, the reading position, the detail panel,
//! pause, the previous instance, leaving), then together with tabs and windows (a tab closed
//! and reopened on Logs, a Logs tab in the background, a Logs tab moved to another window, and
//! a cluster whose last tab was showing logs).
//!
//! The pod is a data node of the demo cluster's first OpenSearch cluster, which every demo
//! cluster has: eight containers, one of them an init container that has finished and one
//! that writes a couple of thousand lines a second.
//!
//! What the mock serves is counted for the whole process by `kuboid_core::mock::log_activity`
//! (streams open now, requests so far): that is how a stream left open, or opened again, is
//! seen from here.
//!
//! Starts with one window holding one tab, the script's first workspace, and leaves that tab
//! on the route it was on. Whatever else is left behind is for `selftest_tabs::tidy_up`.

use std::time::Duration;

use gpui::{AnyWindowHandle, App, AsyncApp, Context, Entity, EntityId, Window};
use kuboid_core::logs::Level;
use kuboid_core::mock::{MockProvider, log_activity};
use kuboid_core::types::{ObjectRef, ResourceType};

use crate::actions::{MoveTabToNewWindow, NewClusterTab};
use crate::logs_view::{LogsSelfTest as _, LogsSnapshot, LogsView, ShownRow, live_sessions};
use crate::nav::{ObjectTab, Route};
use crate::selftest::{
    Report, detail_snapshot, eventually, eventually_within, in_window, press, say, settle, sleep, type_text, wait_for,
    welcome_of, workspace_of,
};
use crate::selftest_tabs::{new_window, tabs_of, ws_at};
use crate::session_state::{ClusterSession, ConnectTarget};
use crate::sessions::Sessions;
use crate::window_shell::WindowShell;
use crate::windows::Windows;
use crate::workspace::Workspace;

/// For what a check's usual three seconds are too short: a log's history, a grace period.
const LONG: Duration = Duration::from_secs(10);
/// The containers of a demo OpenSearch pod.
const CONTAINERS: usize = 8;

/// A data node of the demo cluster's first OpenSearch cluster (a healthy one, in a namespace
/// whose logs may be read), named the way the mock names its pods.
fn demo_pod(demo: &str, pods: &ResourceType) -> Option<ObjectRef> {
    let (namespace, cluster) = MockProvider::config_for(demo)?.opensearch_cluster(0)?;
    Some(ObjectRef {
        ty: pods.key.clone(),
        namespace: Some(namespace.as_str().into()),
        name: format!("{cluster}-nodes-green-0").into(),
    })
}

/// The Logs tab's view of the workspace, while it shows one. Never kept: the view holds the
/// pod's log session, and a step that counts sessions must not hold one itself.
fn logs_of(workspace: &Entity<Workspace>, cx: &App) -> Option<Entity<LogsView>> {
    workspace.read(cx).detail_pane().and_then(|detail| detail.read(cx).logs_view().cloned())
}

fn logs_id(workspace: &Entity<Workspace>, cx: &App) -> Option<EntityId> {
    logs_of(workspace, cx).map(|logs| logs.entity_id())
}

fn shot(workspace: &Entity<Workspace>, window: &Window, cx: &App) -> Option<LogsSnapshot> {
    logs_of(workspace, cx).map(|logs| logs.read(cx).selftest_snapshot(window, cx))
}

/// What the Logs tab shows right now, with the window drawn up to date.
fn snap(window: AnyWindowHandle, workspace: &Entity<Workspace>, cx: &mut AsyncApp) -> Result<LogsSnapshot, String> {
    settle(window, cx)?;
    in_window(window, cx, |window, cx| shot(workspace, window, cx))?.ok_or_else(|| "the Logs tab is not shown".into())
}

/// Polls the Logs tab until `probe` holds or `timeout` passes.
async fn until(
    timeout: Duration,
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
    mut probe: impl FnMut(&LogsSnapshot) -> bool,
) -> Result<bool, String> {
    eventually_within(timeout, window, cx, |window, cx| shot(workspace, window, cx).is_some_and(|s| probe(&s))).await
}

/// Runs `f` on the Logs tab's view, as a click on its toolbar would.
fn with_logs<R>(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
    f: impl FnOnce(&mut LogsView, &mut Window, &mut Context<LogsView>) -> R,
) -> Result<R, String> {
    in_window(window, cx, |window, cx| {
        logs_of(workspace, cx).map(|logs| logs.update(cx, |logs, cx| f(logs, window, cx)))
    })?
    .ok_or_else(|| "the Logs tab is not shown".into())
}

fn click(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
    control: &'static str,
) -> Result<(), String> {
    match with_logs(window, workspace, cx, |logs, _, cx| logs.selftest_press(control, cx))? {
        true => Ok(()),
        false => Err(format!("the Logs tab has no control {control:?}")),
    }
}

fn set_filter(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
    text: &'static str,
    highlight: bool,
) -> Result<(), String> {
    with_logs(window, workspace, cx, |logs, window, cx| logs.selftest_set_filter(text, highlight, window, cx))
}

fn rows(workspace: &Entity<Workspace>, range: std::ops::Range<usize>, cx: &mut AsyncApp) -> Vec<ShownRow> {
    cx.update(|cx| logs_of(workspace, cx).map(|logs| logs.read(cx).selftest_rows(range)).unwrap_or_default())
}

/// Every container is known and selected, and none is still being connected to.
fn steady(s: &LogsSnapshot) -> bool {
    s.containers.len() == CONTAINERS
        && s.blocker.is_none()
        && s.containers.iter().all(|(_, selected, _, stream)| *selected && stream != "Connecting")
}

fn focus_pane(window: AnyWindowHandle, workspace: &Entity<Workspace>, cx: &mut AsyncApp) -> Result<(), String> {
    in_window(window, cx, |window, cx| workspace.update(cx, |ws, cx| ws.focus_pane(window, cx)))?;
    settle(window, cx)
}

fn on_logs_of(workspace: &Entity<Workspace>, pod: &ObjectRef, cx: &App) -> bool {
    matches!(workspace.read(cx).route(), Route::Object { r, tab: ObjectTab::Logs } if r == pod)
        && logs_of(workspace, cx).is_some()
}

/// The line at the top of the list. Where the list is, is that line and not its index: lines
/// of other containers that arrive late (history still being fetched) are put in above it by
/// their time, and the list stays on the line.
fn top_line(s: &LogsSnapshot) -> Option<&str> {
    s.top.as_ref().map(|(_, line)| line.as_str())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn logs(
    demo: &str,
    window: AnyWindowHandle,
    shell: &Entity<WindowShell>,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let Some(pod) = demo_pod(demo, pods) else {
        say("SKIP: logs (this demo cluster has no OpenSearch pod)");
        return Ok(());
    };
    let origin = cx.update(|cx| workspace.read(cx).route().clone());
    // Streams open before any Logs tab was shown (none, unless something leaked earlier).
    let idle = log_activity().0;
    report.check(format!("no log stream is open before a Logs tab is shown ({idle} open)"), idle == 0);

    let mut outcome = toolbar(window, workspace, &pod, idle, cx, report).await;
    if outcome.is_ok() {
        outcome = with_tabs(demo, window, shell, workspace, session, &pod, idle, cx, report).await;
    }

    // The first tab goes back to where it was, whatever happened above.
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    if cx.update(|cx| matches!(workspace.read(cx).route(), Route::Object { r, .. } if *r == pod)) {
        cx.update(|cx| nav.back(cx));
    }
    let back = wait_for(cx, "the first tab to return to its route", |cx| {
        (*workspace.read(cx).route() == origin).then_some(())
    })
    .await;
    outcome.and(back)
}

/// The fourteen steps of the Logs tab by itself, in the script's first tab. Ends on the pod's
/// Overview tab with no log session left.
async fn toolbar(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    pod: &ObjectRef,
    idle: usize,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let ws = workspace;
    let nav = cx.update(|cx| ws.read(cx).navigator().clone());

    // 1. Open: the pod, then `4`.
    cx.update(|cx| nav.navigate(Route::Object { r: pod.clone(), tab: ObjectTab::Overview }, cx));
    wait_for(cx, "the page of the OpenSearch pod", |cx| {
        matches!(ws.read(cx).route(), Route::Object { r, .. } if r == pod).then_some(())?;
        detail_snapshot(ws, cx).filter(|s| s.loaded).map(|_| ())
    })
    .await?;
    drop(nav);
    focus_pane(window, ws, cx)?;
    let opened = std::time::Instant::now();
    press(window, cx, "4")?;
    let ok = eventually(window, cx, |_, cx| on_logs_of(ws, pod, cx)).await?;
    report.check("4 on a pod opens its Logs tab", ok);
    if !ok {
        return Err(format!("the Logs tab of {} did not open", pod.url_path()));
    }
    report.check("the Logs tab holds one log session", live_sessions() == 1);

    // 2. Containers.
    let ok = until(LONG, window, ws, cx, |s| s.containers.len() == CONTAINERS && s.blocker.is_none()).await?;
    let s = snap(window, ws, cx)?;
    let names: Vec<&str> = s.containers.iter().map(|(name, ..)| name.as_str()).collect();
    report.check(
        format!("the pod's eight containers are listed, the init container included ({names:?})"),
        ok && ["audit-forwarder", "opensearch", "init-sysctl"].iter().all(|name| names.contains(name)),
    );
    report.check("every container is selected to begin with", s.containers.iter().all(|(_, selected, ..)| *selected));
    if !ok {
        return Err(format!("the containers of {} did not show: blocker {:?}", pod.url_path(), s.blocker));
    }

    // 3. Streaming.
    // Painted, too: what is held formatted is only known once the list has drawn its rows.
    let ok = until(LONG, window, ws, cx, |s| s.rows > 1000 && steady(s) && s.rows_cached > 0).await?;
    let s = snap(window, ws, cx)?;
    let (streams, requests) = log_activity();
    say(format!(
        "logs of {}: {} rows of {} lines after {:.0} ms; {} received, {} skipped, {} rows formatted, {} held \
         formatted; {} streams open, {requests} requests",
        pod.url_path(),
        s.rows,
        s.total,
        opened.elapsed().as_secs_f64() * 1000.,
        s.stats.lines_received,
        s.stats.lines_skipped,
        s.rows_formatted,
        s.rows_cached,
        streams - idle.min(streams),
    ));
    report.check("more than a thousand lines arrive, and they are followed", ok && s.following && !s.paused);
    report.check("no line was skipped", s.stats.lines_skipped == 0);
    report.check(
        format!("only the rows on screen are held formatted ({} of {})", s.rows_cached, s.rows),
        s.rows_cached > 0 && s.rows_cached < 200,
    );
    report.check(format!("the mock has streams open for the tab ({} open)", streams), streams > idle);

    // 4. Container selection.
    let before = snap(window, ws, cx)?;
    with_logs(window, ws, cx, |logs, _, cx| logs.selftest_select(Some(&["opensearch"]), cx))?;
    let ok = until(LONG, window, ws, cx, |s| !s.filter_pending && s.rows > 0 && s.rows < before.rows).await?;
    let s = snap(window, ws, cx)?;
    let shown = rows(ws, 0..50, cx);
    report.check(
        format!("selecting one container shows only its lines ({} of {} rows)", s.rows, before.rows),
        ok && !shown.is_empty() && shown.iter().all(|row| row.marker || row.container == "opensearch"),
    );
    report.check("the other containers' lines are kept, not dropped", s.total >= before.total);
    with_logs(window, ws, cx, |logs, _, cx| logs.selftest_select(None, cx))?;
    let ok = until(LONG, window, ws, cx, |s| !s.filter_pending && s.rows >= before.rows && steady(s)).await?;
    report.check("selecting every container again brings their lines back", ok);

    // 5. Filter.
    let unfiltered = snap(window, ws, cx)?;
    set_filter(window, ws, cx, "error", false)?;
    let ok =
        until(LONG, window, ws, cx, |s| !s.filter_pending && s.prefs.text == "error" && s.rows > 0 && s.rows < s.total)
            .await?;
    let filtered = snap(window, ws, cx)?;
    let shown = rows(ws, 0..201, cx);
    // A record is shown whole: a line that does not match itself is the head of a record whose
    // further lines follow, or one of those further lines.
    let stray = shown.iter().enumerate().take(200).find(|(at, row)| {
        let heads_a_record = shown.get(at + 1).is_some_and(|next| next.continuation && next.container == row.container);
        !(row.marker || row.continuation || heads_a_record || row.raw.to_lowercase().contains("error"))
    });
    report.check(
        format!("a filter shows only the lines that match ({} of {} lines)", filtered.rows, filtered.total),
        ok && stray.is_none(),
    );
    if let Some((at, row)) = stray {
        say(format!("  row {at} does not match: {:?}", row.raw));
    }

    // 6. Highlight.
    set_filter(window, ws, cx, "error", true)?;
    let ok = until(LONG, window, ws, cx, |s| !s.filter_pending && s.hits > 0 && s.rows >= unfiltered.rows).await?;
    let s = snap(window, ws, cx)?;
    report.check(
        format!("highlighting shows every line again and counts the matches ({} in {} rows)", s.hits, s.rows),
        ok && s.hits < s.rows,
    );
    set_filter(window, ws, cx, "", false)?;
    let ok = until(LONG, window, ws, cx, |s| !s.filter_pending && s.hits == 0 && s.rows >= unfiltered.rows).await?;
    report.check("clearing the text clears the highlight", ok);

    // 7. Level.
    with_logs(window, ws, cx, |logs, _, cx| logs.selftest_set_min_level(Some(Level::Warn), cx))?;
    let ok = until(LONG, window, ws, cx, |s| {
        !s.filter_pending && s.prefs.min_level == Some(Level::Warn) && s.rows > 0 && s.rows < s.total
    })
    .await?;
    let below = rows(ws, 0..100, cx)
        .into_iter()
        .find(|row| !row.marker && row.level != Level::Unknown && row.level < Level::Warn);
    report.check("a least level of Warn hides the lines known to be below it", ok && below.is_none());
    if let Some(row) = below {
        say(format!("  a {:?} line is shown: {:?}", row.level, row.raw));
    }
    with_logs(window, ws, cx, |logs, _, cx| logs.selftest_set_min_level(None, cx))?;
    let ok = until(LONG, window, ws, cx, |s| !s.filter_pending && s.rows >= unfiltered.rows).await?;
    report.check("without a least level every line is shown again", ok);

    // 8. Pretty JSON.
    if !snap(window, ws, cx)?.prefs.pretty {
        click(window, ws, cx, "pretty")?;
    }
    // The oldest lines held are those of the quietest containers, which need not write JSON:
    // the first JSON line may be a few thousand rows down.
    let json_row = rows(ws, 0..20_000, cx).iter().position(|row| row.json && !row.marker && !row.continuation);
    match json_row {
        Some(at) => {
            let pretty = rows(ws, at..at + 1, cx).pop().ok_or("the JSON row is gone")?;
            click(window, ws, cx, "pretty")?;
            let raw = rows(ws, at..at + 1, cx).pop().ok_or("the JSON row is gone")?;
            click(window, ws, cx, "pretty")?;
            report.check("a JSON line is shown taken apart", pretty.json && pretty.text != pretty.raw);
            report.check(
                "with pretty off it is shown as the container wrote it",
                raw.raw == pretty.raw && raw.raw.starts_with(raw.text.trim_end_matches(" …")),
            );
            if raw.raw != pretty.raw || !raw.raw.starts_with(raw.text.trim_end_matches(" …")) {
                say(format!("  shown {:?}, written {:?}", raw.text, raw.raw));
            }
            report.check("pretty is on again", snap(window, ws, cx)?.prefs.pretty);
        }
        None => {
            report.check("one of the lines held is JSON", false);
        }
    }

    // 9. Following resumes and stays resumed (`logs-ui-follow-resume-noop`).
    click(window, ws, cx, "oldest")?;
    let stopped = until(LONG, window, ws, cx, |s| !s.following).await?;
    let counted = until(LONG, window, ws, cx, |s| !s.following && s.new_lines > 0).await?;
    report.check("going to the oldest line stops following, and new lines are counted", stopped && counted);
    click(window, ws, cx, "latest")?;
    let resumed = until(LONG, window, ws, cx, |s| s.following && s.new_lines == 0).await?;
    sleep(cx, Duration::from_millis(400)).await;
    let s = snap(window, ws, cx)?;
    report.check("going to the latest line resumes following, and it stays resumed", resumed && s.following);

    // 10. The reading position survives a list without rows (`logs-ui-anchor-lost-after-empty`).
    click(window, ws, cx, "oldest")?;
    until(LONG, window, ws, cx, |s| !s.following && s.top.is_some()).await?;
    let at = snap(window, ws, cx)?;
    set_filter(window, ws, cx, "zz-no-such-text-zz", false)?;
    let emptied = until(LONG, window, ws, cx, |s| !s.filter_pending && s.rows == 0).await?;
    set_filter(window, ws, cx, "", false)?;
    let back = until(LONG, window, ws, cx, |s| !s.filter_pending && s.rows > 0 && s.top.is_some()).await?;
    let s = snap(window, ws, cx)?;
    report.check(
        "after a filter that matches nothing the list is where it was, still not following",
        emptied && back && !s.following && top_line(&s).is_some() && top_line(&s) == top_line(&at),
    );
    if top_line(&s) != top_line(&at) {
        say(format!("  the top was {:?}, it is {:?}", at.top, s.top));
    }
    click(window, ws, cx, "latest")?;
    let ok = until(LONG, window, ws, cx, |s| s.following).await?;
    report.check("and the latest line can be gone back to", ok);

    // 11. The detail panel.
    if let Some(at) = json_row {
        let text = with_logs(window, ws, cx, |logs, window, cx| logs.selftest_open_row(at, window, cx))?;
        let s = snap(window, ws, cx)?;
        let document = text.as_deref().is_some_and(|text| {
            serde_json::from_str::<serde_json::Value>(text).is_ok()
                && text.contains('\n')
                && !text.contains("record is longer")
        });
        report.check("clicking a JSON line opens it as an indented document", document);
        report.check("the detail panel shows that document", text.is_some() && s.detail == text);
        if !document {
            say(format!("  the panel holds {text:?}"));
        }
        click(window, ws, cx, "latest")?;
        until(LONG, window, ws, cx, |s| s.following).await?;
    }

    // 12. Pause.
    click(window, ws, cx, "pause")?;
    let paused = until(LONG, window, ws, cx, |s| s.paused && s.status.contains("Paused")).await?;
    let held = snap(window, ws, cx)?.total;
    sleep(cx, Duration::from_millis(400)).await;
    let s = snap(window, ws, cx)?;
    report.check(
        format!("pause holds the list still and says so ({:?})", s.status),
        paused && s.paused && s.total == held,
    );
    click(window, ws, cx, "pause")?;
    let ok = until(LONG, window, ws, cx, |s| !s.paused && s.total > held).await?;
    report.check("resuming shows the lines that arrived meanwhile", ok);

    // 13. The previous instance: this pod's containers have never restarted.
    click(window, ws, cx, "previous")?;
    let settled = until(LONG, window, ws, cx, |s| {
        s.prefs.previous
            && s.containers.len() == CONTAINERS
            && s.containers.iter().all(|(_, _, _, stream)| stream != "Connecting")
            && (s.rows > 0
                || s.containers
                    .iter()
                    .any(|(_, _, chip, stream)| chip == "no previous" || stream.contains("no previous instance")))
    })
    .await?;
    let s = snap(window, ws, cx)?;
    say(format!(
        "previous instance: {} rows; {:?}",
        s.rows,
        s.containers.iter().map(|(name, _, chip, _)| format!("{name} {chip}")).collect::<Vec<_>>()
    ));
    report.check("asking for the previous instance says there is none, or shows it", settled);
    report.check("that replaced the log session, it did not add one", live_sessions() == 1);
    click(window, ws, cx, "previous")?;
    let ok = until(LONG, window, ws, cx, |s| !s.prefs.previous && s.rows > 0 && steady(s)).await?;
    report.check("back on the current instance the lines are there again", ok);

    // 14. Close: leaving the tab ends the session and its streams.
    focus_pane(window, ws, cx)?;
    press(window, cx, "1")?;
    let ok = eventually(window, cx, |_, cx| {
        detail_snapshot(ws, cx).is_some_and(|s| s.tab == ObjectTab::Overview)
            && logs_of(ws, cx).is_none()
            && live_sessions() == 0
    })
    .await?;
    report.check("1 leaves the Logs tab and ends its log session", ok);
    let ok = eventually_within(LONG, window, cx, |_, _| log_activity().0 == idle).await?;
    report.check(format!("and every stream it had open is closed ({} open)", log_activity().0), ok);
    Ok(())
}

/// The Logs tab together with tabs and windows. Starts with the first tab on the pod's
/// Overview tab and no log session.
#[allow(clippy::too_many_arguments)]
async fn with_tabs(
    demo: &str,
    window: AnyWindowHandle,
    shell: &Entity<WindowShell>,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pod: &ObjectRef,
    idle: usize,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let logs_route = Route::Object { r: pod.clone(), tab: ObjectTab::Logs };
    focus_pane(window, workspace, cx)?;
    if cx.update(|cx| tabs_of(shell, cx)) != (1, 0) {
        return Err("the Logs steps with tabs start with one tab".into());
    }

    // A second tab, opened straight on the pod's logs.
    press(window, cx, "cmd-t")?;
    let ok = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 1) && ws_at(shell, 1, cx).is_some()).await?;
    if !ok {
        return Err("cmd-t did not open a second tab".into());
    }
    let second = cx.update(|cx| ws_at(shell, 1, cx)).ok_or("the second tab has no workspace")?;
    cx.update(|cx| {
        let nav = second.read(cx).navigator().clone();
        nav.navigate(logs_route.clone(), cx);
    });
    let ok = until(LONG, window, &second, cx, |s| s.rows > 1000 && steady(s)).await?;
    report.check("a tab navigated straight to a pod's logs streams them", ok && live_sessions() == 1);
    if !ok {
        return Err("the second tab's Logs tab did not start streaming".into());
    }
    // What the mock has open for one Logs tab on this pod.
    let open = log_activity().0;

    // (d) Closed and reopened: the tab comes back on Logs, on the cluster's live session.
    drop(second);
    press(window, cx, "cmd-w")?;
    let ok = eventually(window, cx, |_, cx| shell.read(cx).tab_count() == 1 && live_sessions() == 0).await?;
    report.check("closing an app tab that shows logs ends its log session", ok);
    let closed = eventually_within(LONG, window, cx, |_, _| log_activity().0 == idle).await?;
    let kept = cx.update(|cx| Sessions::live_count(cx) == 1 && !session.read(cx).session().is_closed());
    report.check(
        format!(
            "its streams are closed while the cluster's session, held by the other tab, stays ({} open)",
            log_activity().0
        ),
        closed && kept,
    );
    press(window, cx, "cmd-shift-t")?;
    let ok = eventually(window, cx, |_, cx| {
        tabs_of(shell, cx) == (2, 1) && ws_at(shell, 1, cx).is_some_and(|ws| on_logs_of(&ws, pod, cx))
    })
    .await?;
    report.check("cmd-shift-t reopens the tab on the pod's Logs tab", ok);
    if !ok {
        let route = cx.update(|cx| ws_at(shell, 1, cx).map(|ws| format!("{:?}", ws.read(cx).route())));
        return Err(format!("the reopened tab is not on Logs: {:?}, {route:?}", cx.update(|cx| tabs_of(shell, cx))));
    }
    let second = cx.update(|cx| ws_at(shell, 1, cx)).ok_or("the reopened tab has no workspace")?;
    let ok = until(LONG, window, &second, cx, |s| s.rows > 1000 && steady(s)).await?;
    let streams = eventually_within(LONG, window, cx, |_, _| log_activity().0 == open).await?;
    report.check(
        "the reopened Logs tab streams again: one log session, and no cluster was connected to",
        ok && live_sessions() == 1 && cx.update(|cx| Sessions::live_count(cx) == 1),
    );
    report.check(format!("with as many streams as before ({} open, {open} before)", log_activity().0), streams);

    // (b) In the background: nothing is read, and the tab comes back where it was. The list
    // is put in the middle of what is held, with the detail panel open.
    let middle = snap(window, &second, cx)?.rows / 2;
    let detail = with_logs(window, &second, cx, |logs, window, cx| logs.selftest_open_row(middle, window, cx))?;
    let placed = until(LONG, window, &second, cx, |s| !s.following && s.top.is_some() && s.detail.is_some()).await?;
    let before = snap(window, &second, cx)?;
    let view = cx.update(|cx| logs_id(&second, cx));
    if !placed || detail.is_none() {
        return Err(format!("row {middle} of the Logs tab could not be opened"));
    }
    press(window, cx, "cmd-1")?;
    let switched = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 0)).await?;
    let unread = until(LONG, window, &second, cx, |s| {
        s.containers.len() == CONTAINERS && s.containers.iter().all(|(_, selected, ..)| !selected)
    })
    .await?;
    let s = snap(window, &second, cx)?;
    report.check(
        "in a background tab no container of the Logs tab is read; its view, session and own selection stay",
        switched
            && unread
            && cx.update(|cx| logs_id(&second, cx)) == view
            && live_sessions() == 1
            && s.prefs.selection == before.prefs.selection
            && s.total >= before.total,
    );
    let closed = eventually_within(LONG, window, cx, |_, _| log_activity().0 == idle).await?;
    report.check(
        format!("after the grace period the background tab's streams are closed ({} open)", log_activity().0),
        closed,
    );
    // What had been received when the streams closed is still shown (the view takes lines in
    // every 40 ms); after that, nothing may arrive.
    let mut parked = snap(window, &second, cx)?;
    let mut quiet = false;
    for _ in 0..6 {
        sleep(cx, Duration::from_millis(500)).await;
        let later = snap(window, &second, cx)?;
        quiet = later.stats.lines_received == parked.stats.lines_received && later.total == parked.total;
        parked = later;
        if quiet {
            break;
        }
    }
    report.check(
        format!(
            "and it receives nothing more ({} lines received, {} held, unchanged for half a second)",
            parked.stats.lines_received, parked.total
        ),
        quiet && log_activity().0 == idle,
    );
    press(window, cx, "cmd-2")?;
    let switched = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 1)).await?;
    let resumed = until(LONG, window, &second, cx, |s| {
        steady(s) && s.rows > 0 && s.stats.lines_received > parked.stats.lines_received && s.top.is_some()
    })
    .await?;
    let streams = eventually_within(LONG, window, cx, |_, _| log_activity().0 == open).await?;
    let s = snap(window, &second, cx)?;
    report.check(
        format!(
            "shown again, it reads on from where it stopped ({} lines received, {} before; {} open)",
            s.stats.lines_received,
            parked.stats.lines_received,
            log_activity().0
        ),
        switched && resumed && streams && s.stats.lines_skipped == 0 && s.total > parked.total,
    );
    report.check(
        "with the same view and session, at the same line, not following, the detail panel as it was",
        cx.update(|cx| logs_id(&second, cx)) == view
            && live_sessions() == 1
            && !s.following
            && top_line(&s).is_some()
            && top_line(&s) == top_line(&before)
            && s.detail == before.detail,
    );
    say(format!(
        "back in the Logs tab: the top line was row {:?} of {}, it is row {:?} of {}",
        before.top.as_ref().map(|(at, _)| *at),
        before.rows,
        s.top.as_ref().map(|(at, _)| *at),
        s.rows
    ));
    if top_line(&s) != top_line(&before) {
        say(format!("  the top was {:?}, it is {:?}", before.top, s.top));
    }

    // (a) Moved to a window of its own: the same view on the same session, nothing asked for
    // again, and the filter field (made anew for the new window) works there.
    let before = snap(window, &second, cx)?;
    let (streams, requests) = log_activity();
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(MoveTabToNewWindow), cx))?;
    let (window_b, shell_b) = new_window(&[window], cx).await?;
    let ok = eventually(window_b, cx, |_, cx| {
        tabs_of(&shell_b, cx) == (1, 0)
            && ws_at(&shell_b, 0, cx).as_ref() == Some(&second)
            && shell.read(cx).tab_count() == 1
    })
    .await?;
    report.check("a tab showing logs moves to a window of its own", ok);
    sleep(cx, Duration::from_millis(400)).await;
    let after = snap(window_b, &second, cx)?;
    report.check(
        "the moved tab has the same Logs view on the same log session, and no cluster was connected to",
        cx.update(|cx| logs_id(&second, cx)) == view
            && live_sessions() == 1
            && cx.update(|cx| Sessions::live_count(cx) == 1 && on_logs_of(&second, pod, cx)),
    );
    let (streams_now, requests_now) = log_activity();
    say(format!(
        "moved a Logs tab: {streams} -> {streams_now} streams open, {} log requests meanwhile; {} -> {} lines \
         received, {} -> {} held",
        requests_now - requests,
        before.stats.lines_received,
        after.stats.lines_received,
        before.total,
        after.total
    ));
    report.check(
        "moving it opened no stream again and lost no line",
        streams_now == streams
            && requests_now == requests
            && after.stats.lines_received >= before.stats.lines_received
            && after.total >= before.total
            && after.stats.lines_skipped == 0
            && steady(&after),
    );
    let arriving = until(LONG, window_b, &second, cx, |s| s.stats.lines_received > after.stats.lines_received).await?;
    report.check("lines keep arriving in the new window", arriving);
    report.check(
        "the list is at the same line, not following, and the detail panel shows the same record",
        !after.following
            && top_line(&after).is_some()
            && top_line(&after) == top_line(&before)
            && after.detail == before.detail,
    );
    if top_line(&after) != top_line(&before) {
        say(format!("  the top was {:?}, it is {:?}", before.top, after.top));
    }
    // Typed, as a person would: `/` goes to the filter field of this window.
    focus_pane(window_b, &second, cx)?;
    press(window_b, cx, "/")?;
    let focused = until(LONG, window_b, &second, cx, |s| s.filter_focused).await?;
    type_text(window_b, cx, "error")?;
    let ok = until(LONG, window_b, &second, cx, |s| {
        !s.filter_pending && s.prefs.text == "error" && s.rows > 0 && s.rows < s.total
    })
    .await?;
    report.check("/ and typing in the moved tab's filter field filter its lines", focused && ok);
    if !(focused && ok) {
        let s = snap(window_b, &second, cx)?;
        say(format!("  focused {focused}, text {:?}, {} of {} rows", s.prefs.text, s.rows, s.total));
    }
    set_filter(window_b, &second, cx, "", false)?;
    let ok = until(LONG, window_b, &second, cx, |s| !s.filter_pending && s.rows >= after.rows).await?;
    report.check("and clearing it shows every line again", ok);

    // The window is closed with its Logs tab: nothing of it is left on the cluster's session.
    drop(second);
    in_window(window_b, cx, |window, cx| shell_b.update(cx, |shell, cx| shell.close_window(window, cx)))?;
    drop(shell_b);
    let ok = eventually_within(LONG, window, cx, |_, cx| {
        Windows::shells(cx).len() == 1 && live_sessions() == 0 && log_activity().0 == idle
    })
    .await?;
    report.check(
        format!(
            "closing the window of a Logs tab ends its log session and streams ({} sessions, {} open)",
            live_sessions(),
            log_activity().0
        ),
        ok && cx.update(|cx| Sessions::live_count(cx) == 1 && !session.read(cx).session().is_closed()),
    );

    // (c) A cluster whose only tab shows logs: closing that tab ends the log session, and the
    // cluster's session closes after its grace period with no stream left.
    let other = if demo == "demo-small" { "demo-churn" } else { "demo-small" };
    focus_pane(window, workspace, cx)?;
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(NewClusterTab), cx))?;
    let ok = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 1) && welcome_of(shell, cx).is_some()).await?;
    if !ok {
        return Err("a new cluster tab did not show the cluster picker".into());
    }
    let welcome = cx.update(|cx| welcome_of(shell, cx)).ok_or("the new tab shows no cluster picker")?;
    cx.update(|cx| welcome.update(cx, |welcome, cx| welcome.connect_to(ConnectTarget::by_id("demo", other), cx)));
    let elsewhere = wait_for(cx, "the second demo cluster to connect", |cx| {
        match welcome_of(shell, cx).and_then(|welcome| welcome.read(cx).connect_error()) {
            Some(error) => Some(Err(format!("could not connect to {other}: {error}"))),
            None => {
                workspace_of(shell, cx).filter(|ws| ws.read(cx).session().entity_id() != session.entity_id()).map(Ok)
            }
        }
    })
    .await??;
    drop(welcome);
    let theirs = cx.update(|cx| elsewhere.read(cx).session().clone());
    let their_pods = cx.update(|cx| theirs.read(cx).find_type("po").cloned());
    let Some(their_pod) = their_pods.as_ref().and_then(|pods| demo_pod(other, pods)) else {
        return Err(format!("{other} has no OpenSearch pod to read the logs of"));
    };
    let engine = cx.update(|cx| theirs.read(cx).session().clone());
    drop(theirs);
    cx.update(|cx| {
        let nav = elsewhere.read(cx).navigator().clone();
        nav.navigate(Route::Object { r: their_pod.clone(), tab: ObjectTab::Logs }, cx);
    });
    let ok = until(LONG, window, &elsewhere, cx, |s| s.rows > 0 && steady(s)).await?;
    let s = snap(window, &elsewhere, cx)?;
    say(format!("logs of {} on {other}: {} rows, {} streams open", their_pod.url_path(), s.rows, log_activity().0));
    report.check(
        "a pod of a second cluster streams its logs on that cluster's own session",
        ok && live_sessions() == 1 && log_activity().0 > idle && cx.update(|cx| Sessions::live_count(cx) == 2),
    );
    drop(elsewhere);
    press(window, cx, "cmd-w")?;
    let ok = eventually(window, cx, |_, cx| shell.read(cx).tab_count() == 1 && live_sessions() == 0).await?;
    report.check("closing that cluster's only tab, which shows logs, ends its log session", ok);
    let ok = eventually_within(LONG, window, cx, |_, cx| Sessions::live_count(cx) == 1 && engine.is_closed()).await?;
    report.check("the cluster's session is closed after its grace period", ok);
    let ok = eventually_within(LONG, window, cx, |_, _| log_activity().0 == idle).await?;
    report.check(format!("and no log stream is left open ({} open)", log_activity().0), ok);
    report.check("the first cluster's session is untouched", cx.update(|cx| !session.read(cx).session().is_closed()));
    Ok(())
}
