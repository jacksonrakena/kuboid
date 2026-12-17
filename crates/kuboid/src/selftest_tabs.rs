//! The self-test's tab and window steps: tabs sharing one session, per-tab state, opening in a
//! new tab, closing and reopening, moving a live tab between windows (by command and by
//! dragging, with synthetic mouse events through `Window::dispatch_event`), a reconnect seen
//! from two windows, a second cluster, and the saved layout.
//!
//! Starts and ends with one window holding one tab: the script's first workspace.

use std::collections::HashSet;
use std::sync::Arc;

use gpui::{
    AnyWindowHandle, App, AsyncApp, Bounds, Entity, EntityId, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, PlatformInput, Point, point, px,
};
use kuboid_core::types::{ResourceType, Scope};

use crate::actions::{CloseWindow, MoveTabToNewWindow, NewClusterTab};
use crate::nav::{ObjectTab, Route, TabId};
use crate::persist::{Persist, SavedWindow};
use crate::selftest::{
    PaneFocus, Report, TableSelfTest as _, detail_snapshot, eventually, in_window, press, say, settle, table_agrees,
    table_focus, table_snapshot, type_text, wait_for, welcome_of, workspace_of,
};
use crate::session_state::{ClusterSession, ConnectStage, ConnectTarget, ReconnectState, SessionEvent};
use crate::sessions::{AttemptState, Connecting, Join, Sessions};
use crate::tab::Tab;
use crate::window_shell::WindowShell;
use crate::windows::Windows;
use crate::workspace::Workspace;

fn tab_at(shell: &Entity<WindowShell>, index: usize, cx: &App) -> Option<Entity<Tab>> {
    shell.read(cx).tabs().nth(index).cloned()
}

pub(crate) fn ws_at(shell: &Entity<WindowShell>, index: usize, cx: &App) -> Option<Entity<Workspace>> {
    tab_at(shell, index, cx).and_then(|tab| tab.read(cx).workspace().cloned())
}

/// How many tabs the window has and which is active.
pub(crate) fn tabs_of(shell: &Entity<WindowShell>, cx: &App) -> (usize, usize) {
    let shell = shell.read(cx);
    (shell.tab_count(), shell.active_index())
}

/// Where in its window's strip the tab holding `workspace` is.
fn index_of(shell: &Entity<WindowShell>, workspace: &Entity<Workspace>, cx: &App) -> Option<usize> {
    shell.read(cx).tabs().position(|tab| tab.read(cx).workspace() == Some(workspace))
}

/// The entity of whatever pane the workspace shows: a rebuilt pane is a new entity.
fn pane_id(workspace: &Entity<Workspace>, cx: &App) -> Option<EntityId> {
    let ws = workspace.read(cx);
    let table = ws.table_pane().map(|pane| pane.entity_id());
    let detail = ws.detail_pane().map(|pane| pane.entity_id());
    table.or(detail).or(ws.overview_pane().map(|pane| pane.entity_id()))
}

/// The middle of the tab at `index`, in its window.
fn tab_center(shell: &Entity<WindowShell>, index: usize, cx: &App) -> Point<Pixels> {
    let strip = shell.read(cx).strip_geometry();
    point(
        strip.bounds.left() + strip.scroll_x + strip.tab_width * (index as f32 + 0.5),
        strip.bounds.bottom() - px(14.),
    )
}

/// Sends a mouse event to the window, after drawing it as the frame before a real event would.
fn mouse(window: AnyWindowHandle, cx: &mut AsyncApp, event: PlatformInput) -> Result<(), String> {
    in_window(window, cx, move |window, cx| {
        window.draw(cx).clear(cx);
        window.dispatch_event(event, cx);
    })
}

fn mouse_move(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    position: Point<Pixels>,
    pressed_button: Option<MouseButton>,
    modifiers: Modifiers,
) -> Result<(), String> {
    mouse(window, cx, PlatformInput::MouseMove(MouseMoveEvent { position, pressed_button, modifiers }))
}

fn mouse_down(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    position: Point<Pixels>,
    button: MouseButton,
) -> Result<(), String> {
    let modifiers = Modifiers::default();
    let event = MouseDownEvent { button, position, modifiers, click_count: 1, first_mouse: false };
    mouse(window, cx, PlatformInput::MouseDown(event))
}

fn mouse_up(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    position: Point<Pixels>,
    button: MouseButton,
) -> Result<(), String> {
    let event = MouseUpEvent { button, position, modifiers: Modifiers::default(), click_count: 1 };
    mouse(window, cx, PlatformInput::MouseUp(event))
}

/// A drag with the left button from `from` to `to` (both in the window's coordinates, `to`
/// possibly outside it): press, a first small move that starts the drag, the move, the release.
fn drag(window: AnyWindowHandle, cx: &mut AsyncApp, from: Point<Pixels>, to: Point<Pixels>) -> Result<(), String> {
    let none = Modifiers::default();
    mouse_move(window, cx, from, None, none)?;
    mouse_down(window, cx, from, MouseButton::Left)?;
    mouse_move(window, cx, from + point(px(6.), px(0.)), Some(MouseButton::Left), none)?;
    mouse_move(window, cx, to - point(px(3.), px(0.)), Some(MouseButton::Left), none)?;
    mouse_move(window, cx, to, Some(MouseButton::Left), none)?;
    mouse_up(window, cx, to, MouseButton::Left)?;
    in_window(window, cx, |window, cx| window.draw(cx).clear(cx)).or(Ok(()))
}

/// Every window but `window`, with its shell.
fn other_windows(window: AnyWindowHandle, cx: &App) -> Vec<(AnyWindowHandle, Entity<WindowShell>)> {
    Windows::shells(cx).into_iter().filter(|(handle, _)| *handle != window).collect()
}

fn frame_of(window: AnyWindowHandle, cx: &mut AsyncApp) -> Result<Bounds<Pixels>, String> {
    in_window(window, cx, |window, _| window.bounds())
}

/// A middle button pressed and released at `at`, with `modifiers` held.
fn middle_click(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    at: Point<Pixels>,
    modifiers: Modifiers,
) -> Result<(), String> {
    let button = MouseButton::Middle;
    mouse_move(window, cx, at, None, modifiers)?;
    let down = MouseDownEvent { button, position: at, modifiers, click_count: 1, first_mouse: false };
    mouse(window, cx, PlatformInput::MouseDown(down))?;
    mouse(window, cx, PlatformInput::MouseUp(MouseUpEvent { button, position: at, modifiers, click_count: 1 }))?;
    settle(window, cx)
}

/// Cluster identity and middle-clicked links, in a window whose four tabs are two on the first
/// cluster then two on a second one. Leaves the window with those four tabs, in that order.
async fn clusters_and_links(
    window: AnyWindowHandle,
    shell: &Entity<WindowShell>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    use crate::cluster_identity::{ClusterIdentity, Hue, OpenTabs, grouped_order};

    let keys = cx.update(|cx| shell.read(cx).cluster_keys(cx));
    let [Some(first), Some(_), Some(second), Some(_)] = keys.as_slice() else {
        return Err(format!("the identity steps start with four connected tabs, found {keys:?}"));
    };
    let (first, second) = (first.clone(), second.clone());
    report.check("the two clusters' tabs carry different cluster keys", first != second);
    let mixed = cx.update(|cx| {
        let titles: Vec<_> = shell.read(cx).tabs().map(|tab| tab.read(cx).title().clone()).collect();
        let listed = OpenTabs::all(cx).len() >= titles.len();
        listed && titles.iter().all(|title| title.identity(cx).is_some())
    });
    report.check("every open tab is listed for the tab switcher, with its cluster's identity", mixed);

    // A tab on a cluster that is connected attaches to its session: nothing connects again.
    let target = cx
        .update(|cx| tab_at(shell, 0, cx).and_then(|tab| tab.read(cx).to_saved(cx).target))
        .ok_or("the first tab has no cluster to open another tab on")?;
    let (live, epoch) = cx.update(|cx| (Sessions::live_count(cx), session.read(cx).epoch()));
    in_window(window, cx, |window, cx| {
        shell.update(cx, |shell, cx| shell.open_cluster_tab(Some(target), window, cx));
    })?;
    let ok = eventually(window, cx, |_, cx| {
        let attached = ws_at(shell, 4, cx).is_some_and(|ws| ws.read(cx).session().entity_id() == session.entity_id());
        tabs_of(shell, cx) == (5, 4) && attached
    })
    .await?;
    let quiet = cx.update(|cx| Sessions::live_count(cx) == live && session.read(cx).epoch() == epoch);
    report.check("a new tab on a connected cluster joins its session without connecting again", ok && quiet);
    let added = cx.update(|cx| ws_at(shell, 4, cx)).ok_or("the tab on the first cluster has no workspace")?;

    // Grouping gathers each cluster's tabs; the tab being shown stays shown.
    let before = cx.update(|cx| shell.read(cx).cluster_keys(cx));
    cx.update(|cx| shell.update(cx, |shell, cx| shell.group_by_cluster(cx)));
    settle(window, cx)?;
    let (after, at) = cx.update(|cx| (shell.read(cx).cluster_keys(cx), index_of(shell, &added, cx)));
    let expected: Vec<_> = grouped_order(&before).into_iter().map(|index| before[index].clone()).collect();
    let together = after == expected && after[..3].iter().all(|key| key.as_ref() == Some(&first));
    report.check(
        "grouping by cluster gathers each cluster's tabs and keeps the shown tab shown",
        together && at == Some(2) && cx.update(|cx| tabs_of(shell, cx)) == (5, 2),
    );

    // The cluster's settings: an alias, a colour and the caution mark, saved per cluster.
    let id = cx.update(|cx| shell.read(cx).tab_ids()[2]);
    in_window(window, cx, |window, cx| shell.update(cx, |shell, cx| shell.open_cluster_settings(id, window, cx)))?;
    let form = cx.update(|cx| shell.read(cx).cluster_settings().cloned()).ok_or("the cluster settings did not open")?;
    report.check(
        "the cluster settings are about the tab's cluster",
        cx.update(|cx| *form.read(cx).cluster_key() == first),
    );
    in_window(window, cx, |window, cx| {
        form.update(cx, |form, cx| {
            form.fill("  selftest alias  ", Some(Hue::Pink), true, window, cx);
            form.save(cx);
        });
    })?;
    let ok = eventually(window, cx, |window, cx| {
        let identity = added.read(cx).cluster_identity(cx);
        let named = identity.alias.as_deref() == Some("selftest alias");
        let other = ClusterIdentity::of(&second, "other", cx);
        named
            && identity.hue == Hue::Pink
            && identity.caution
            && other.alias.is_none()
            && !other.caution
            && shell.read(cx).cluster_settings().is_none()
            && window.window_title().contains("selftest alias")
    })
    .await?;
    report.check("an alias, a colour and the caution mark are saved for that cluster only and name the window", ok);
    let saved = cx.update(|cx| {
        let prefs = Persist::get(cx).prefs(&first);
        prefs.alias.as_deref() == Some("selftest alias") && prefs.color.as_deref() == Some(Hue::Pink.name())
    });
    report.check("the cluster's identity is in the saved state", saved);

    // The palette lists the other open tabs and the clusters a tab can be opened on.
    press(window, cx, "cmd-k")?;
    let open = eventually(window, cx, |_, cx| added.read(cx).palette().is_some()).await?;
    type_text(window, cx, "selftest alias")?;
    let listed = eventually(window, cx, |_, cx| {
        let labels = added.read(cx).palette().map(|palette| palette.read(cx).extra_labels()).unwrap_or_default();
        !labels.is_empty()
    })
    .await?;
    report.check("the palette finds tabs and clusters by the cluster's alias", open && listed);
    if cx.update(|cx| added.read(cx).palette().is_some()) {
        press(window, cx, "escape")?;
    }
    // Back to the identity derived from the cluster's key.
    in_window(window, cx, |window, cx| {
        shell.update(cx, |shell, cx| shell.open_cluster_settings(id, window, cx));
        if let Some(form) = shell.read(cx).cluster_settings().cloned() {
            form.update(cx, |form, cx| {
                form.fill("", None, false, window, cx);
                form.save(cx);
            });
        }
    })?;
    let ok = eventually(window, cx, |_, cx| {
        let identity = added.read(cx).cluster_identity(cx);
        identity.alias.is_none() && !identity.caution && identity.hue == Hue::of_key(&first)
    })
    .await?;
    report.check("clearing the settings returns the cluster to its derived colour and its own name", ok);

    // A middle-click on a link opens it in a background tab; with shift, in a foreground one.
    let pods_route = Route::Table(pods.key.clone());
    let nav = cx.update(|cx| added.read(cx).navigator().clone());
    cx.update(|cx| nav.navigate(pods_route.clone(), cx));
    let rows = eventually(window, cx, |_, cx| table_snapshot(&added, cx).is_some_and(|s| s.visible_rows > 0)).await?;
    let size = in_window(window, cx, |window, _| window.viewport_size())?;
    let strip = cx.update(|cx| shell.read(cx).strip_geometry());
    // Not a link: the workspace's toolbar, away from its buttons' labels.
    let toolbar = point(size.width * 0.5, strip.bounds.bottom() + px(6.));
    middle_click(window, cx, toolbar, Modifiers::default())?;
    let nothing = cx.update(|cx| tabs_of(shell, cx) == (5, 2) && *added.read(cx).route() == pods_route);
    report.check("a middle-click on something that is no link does nothing", rows && nothing);
    // The first table row from the top, found by trying.
    let x = size.width * 0.6;
    let mut hit = None;
    let mut y = strip.bounds.bottom() + px(60.);
    while hit.is_none() && y < size.height - px(40.) {
        middle_click(window, cx, point(x, y), Modifiers::default())?;
        if cx.update(|cx| shell.read(cx).tab_count()) > 5 {
            hit = Some(point(x, y));
        }
        y += px(9.);
    }
    let opened = cx.update(|cx| {
        let object = ws_at(shell, 3, cx)
            .is_some_and(|ws| matches!(ws.read(cx).route(), Route::Object { r, .. } if r.ty == pods.key));
        let same = ws_at(shell, 3, cx).is_some_and(|ws| ws.read(cx).session().entity_id() == session.entity_id());
        let untouched = table_snapshot(&added, cx).is_some_and(|s| s.selected.is_none());
        tabs_of(shell, cx) == (6, 2) && object && same && untouched && *added.read(cx).route() == pods_route
    });
    report.check(
        "a middle-click on a table row opens it once, in a background tab on the same session, selecting nothing",
        hit.is_some() && opened,
    );
    if !opened {
        say(format!("  middle-click at {hit:?}: tabs {:?}", cx.update(|cx| tabs_of(shell, cx))));
    }
    if let Some(at) = hit {
        middle_click(window, cx, at, Modifiers { shift: true, ..Modifiers::default() })?;
        let ok = eventually(window, cx, |_, cx| {
            let object = ws_at(shell, 3, cx)
                .is_some_and(|ws| matches!(ws.read(cx).route(), Route::Object { r, .. } if r.ty == pods.key));
            tabs_of(shell, cx) == (7, 3) && object
        })
        .await?;
        report.check("shift with a middle-click opens the link in a foreground tab", ok);
    }
    // Back to the four tabs the steps after this one expect: everything opened here is closed.
    drop((added, nav, form));
    loop {
        let keys = cx.update(|cx| shell.read(cx).cluster_keys(cx));
        let extra = keys.len().saturating_sub(4);
        if extra == 0 {
            break;
        }
        // The tabs opened here are the first cluster's, after its first two.
        in_window(window, cx, |window, cx| shell.update(cx, |shell, cx| shell.close_tab(2, window, cx)))?;
        settle(window, cx)?;
        if cx.update(|cx| shell.read(cx).tab_count()) != keys.len() - 1 {
            return Err("a tab opened by the identity steps did not close".into());
        }
    }
    let keys = cx.update(|cx| shell.read(cx).cluster_keys(cx));
    let restored = keys.len() == 4 && keys[..2].iter().all(|key| key.as_ref() == Some(&first));
    report.check("the tabs opened by these steps close, leaving both clusters' tabs", restored);
    press(window, cx, "cmd-1")?;
    settle(window, cx)
}

/// Waits for a window that is none of `known`.
pub(crate) async fn new_window(
    known: &[AnyWindowHandle],
    cx: &mut AsyncApp,
) -> Result<(AnyWindowHandle, Entity<WindowShell>), String> {
    wait_for(cx, "a new window", |cx| Windows::shells(cx).into_iter().find(|(handle, _)| !known.contains(handle))).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn tabs(
    demo: &str,
    window: AnyWindowHandle,
    shell: &Entity<WindowShell>,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    needle: &str,
    namespace: &Arc<str>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let pods_route = Route::Table(pods.key.clone());
    // Whether the demo cluster only changes when asked to.
    let quiet = demo != "demo-churn";
    settle(window, cx)?;
    let first_tab = cx.update(|cx| tabs_of(shell, cx));
    if first_tab != (1, 0) {
        return Err(format!("the tab steps start with one tab, found {first_tab:?}"));
    }

    // 1. cmd-t: a second tab on the same cluster, sharing its session.
    press(window, cx, "cmd-t")?;
    let ok = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 1) && ws_at(shell, 1, cx).is_some()).await?;
    report.check("cmd-t opens a second tab and shows it", ok);
    let second = cx.update(|cx| ws_at(shell, 1, cx)).ok_or("the new tab has no workspace")?;
    let shared = cx.update(|cx| {
        let same = second.read(cx).session().entity_id() == session.entity_id();
        same && Sessions::live_count(cx) == 1 && *second.read(cx).route() == Route::Overview
    });
    report.check("the new tab shares the cluster's one session and starts on the overview", shared);

    // 2. Each tab keeps its own route, search, selection and layout.
    let nav2 = cx.update(|cx| second.read(cx).navigator().clone());
    cx.update(|cx| nav2.navigate(pods_route.clone(), cx));
    let shown = eventually(window, cx, |_, cx| table_snapshot(&second, cx).is_some_and(|s| s.visible_rows > 0)).await?;
    if !shown {
        return Err("the second tab did not show the pods table".into());
    }
    let stores = cx.update(|cx| session.read(cx).registry().read(cx).store_count());
    let table2 = cx.update(|cx| second.read(cx).table_pane().cloned()).ok_or("the second tab has no table")?;
    in_window(window, cx, |window, cx| table2.update(cx, |table, cx| table.selftest_set_search(needle, window, cx)))?;
    in_window(window, cx, |window, cx| second.update(cx, |ws, cx| ws.focus_pane(window, cx)))?;
    settle(window, cx)?;
    press(window, cx, "j")?;
    press(window, cx, "j")?;
    let ok = eventually(window, cx, |_, cx| {
        table_snapshot(&second, cx).is_some_and(|s| s.search == needle && s.visible_rows > 0 && s.selected.is_some())
    })
    .await?;
    report.check("the second tab searches the pods table and selects a row", ok);
    let before2 = cx.update(|cx| table_snapshot(&second, cx)).ok_or("the second tab lost its table")?;
    let chrome2 = cx.update(|cx| second.read(cx).chrome(cx));
    let before1 = cx.update(|cx| table_snapshot(workspace, cx)).ok_or("the first tab is not on a table")?;
    // On a cluster that changes by itself the rows come and go: the search and the selected
    // object are what a tab must keep.
    let same_view = |workspace: &Entity<Workspace>, before: &crate::selftest::TableSnapshot, cx: &App| {
        let name = |selected: &Option<(usize, Arc<str>)>| selected.as_ref().map(|(_, name)| name.clone());
        table_snapshot(workspace, cx).is_some_and(|s| {
            s.search == before.search
                && name(&s.selected) == name(&before.selected)
                && (!quiet || (s.selected == before.selected && s.visible_rows == before.visible_rows))
        })
    };

    press(window, cx, "ctrl-tab")?;
    let ok = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 0)).await?;
    report.check("ctrl-tab goes to the next tab, wrapping", ok);
    let ok =
        eventually(window, cx, |_, cx| *workspace.read(cx).route() == pods_route && same_view(workspace, &before1, cx))
            .await?;
    report.check("the first tab is as it was: its own route, search and selection", ok);
    press(window, cx, "ctrl-tab")?;
    let ok = eventually(window, cx, |_, cx| {
        tabs_of(shell, cx) == (2, 1)
            && *second.read(cx).route() == pods_route
            && same_view(&second, &before2, cx)
            && second.read(cx).chrome(cx) == chrome2
    })
    .await?;
    report.check("back in the second tab: route, search, selection and sidebar width are intact", ok);
    let stores_now = cx.update(|cx| session.read(cx).registry().read(cx).store_count());
    report.check("two tabs on the pods table share one store", stores_now <= stores);
    let mut keys_ok = true;
    for (key, expected) in [("ctrl-shift-tab", 0), ("cmd-2", 1), ("cmd-1", 0), ("cmd-9", 1), ("cmd-shift-[", 0)] {
        press(window, cx, key)?;
        let ok = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, expected)).await?;
        if !ok {
            say(format!("  {key} did not select tab {expected}: {:?}", cx.update(|cx| tabs_of(shell, cx))));
        }
        keys_ok &= ok;
    }
    report.check("ctrl-shift-tab, cmd-1, cmd-2, cmd-9 and cmd-shift-[ select the right tab", keys_ok);
    // A bare digit still belongs to the object pane.
    press(window, cx, "cmd-2")?;
    eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 1)).await?;
    in_window(window, cx, |window, cx| table2.update(cx, |table, cx| table.selftest_open_first_row(window, cx)))?;
    let opened = eventually(window, cx, |_, cx| detail_snapshot(&second, cx).is_some_and(|s| s.loaded)).await?;
    press(window, cx, "2")?;
    let ok = eventually(window, cx, |_, cx| {
        tabs_of(shell, cx) == (2, 1) && detail_snapshot(&second, cx).is_some_and(|s| s.tab == ObjectTab::Yaml)
    })
    .await?;
    report.check("a bare 2 still switches the object tab, not the window's tab", opened && ok);
    cx.update(|cx| nav2.back(cx));
    let ok = eventually(window, cx, |_, cx| same_view(&second, &before2, cx)).await?;
    report.check("going back finds the second tab's table as it was left", ok);

    // 3. The namespace selection is the cluster's: made once, it filters every tab.
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(pods, Scope::All, cx)));
    let selection = HashSet::from([namespace.clone()]);
    cx.update(|cx| session.update(cx, |s, cx| s.set_selected_namespaces(Some(selection), cx)));
    let shown = table_agrees(window, &second, session, pods, handle.store(), cx).await?;
    let filtered = shown.is_some_and(|s| s.search == needle && s.visible_rows > 0 && s.visible_rows < s.total_rows);
    report.check("a namespace selection filters the active tab", filtered);
    press(window, cx, "cmd-1")?;
    let shown = table_agrees(window, workspace, session, pods, handle.store(), cx).await?;
    let filtered = shown.is_some_and(|s| s.visible_rows > 0 && s.visible_rows < s.total_rows);
    report.check("and a background tab, brought up to date when it is shown", filtered);
    cx.update(|cx| session.update(cx, |s, cx| s.set_selected_namespaces(None, cx)));
    let shown = table_agrees(window, workspace, session, pods, handle.store(), cx).await?;
    report.check("clearing it shows every pod again", shown.is_some_and(|s| s.visible_rows == s.total_rows));
    drop(handle);

    // 4. cmd-click and cmd-enter open a background tab next to the tab they were used in.
    let deployments =
        cx.update(|cx| session.read(cx).find_type("deploy").cloned()).ok_or("discovery did not report deployments")?;
    let nav1 = cx.update(|cx| workspace.read(cx).navigator().clone());
    let aside = point(px(5.), px(300.));
    let command = Modifiers { platform: true, ..Modifiers::default() };
    mouse_move(window, cx, aside, None, command)?;
    cx.update(|cx| nav1.navigate(Route::Table(deployments.key.clone()), cx));
    mouse_move(window, cx, aside, None, Modifiers::default())?;
    let ok = eventually(window, cx, |_, cx| {
        let opened =
            ws_at(shell, 1, cx).is_some_and(|ws| *ws.read(cx).route() == Route::Table(deployments.key.clone()));
        tabs_of(shell, cx) == (3, 0) && opened && *workspace.read(cx).route() == pods_route
    })
    .await?;
    report.check("a navigation with cmd held opens a background tab right after its opener", ok);
    in_window(window, cx, |window, cx| workspace.update(cx, |ws, cx| ws.focus_pane(window, cx)))?;
    settle(window, cx)?;
    press(window, cx, "j")?;
    let selected = wait_for(cx, "a selected pod", |cx| table_snapshot(workspace, cx).and_then(|s| s.selected)).await?;
    settle(window, cx)?;
    press(window, cx, "cmd-enter")?;
    let ok = eventually(window, cx, |_, cx| {
        let opened = ws_at(shell, 2, cx).is_some_and(
            |ws| matches!(ws.read(cx).route(), Route::Object { r, .. } if r.name == selected.1 && r.ty == pods.key),
        );
        tabs_of(shell, cx) == (4, 0) && opened && *workspace.read(cx).route() == pods_route
    })
    .await?;
    report.check("cmd-enter opens the selected row in a background tab, after the one opened before", ok);
    if !ok {
        let routes: Vec<String> = cx.update(|cx| {
            (0..shell.read(cx).tab_count())
                .map(|index| ws_at(shell, index, cx).map(|ws| format!("{:?}", ws.read(cx).route())).unwrap_or_default())
                .collect()
        });
        say(format!("  tabs: {routes:?}"));
    }
    // The palette's choice is run by the workspace once the key has been dealt with: cmd-enter
    // must still decide where it opens.
    let deployments_route = Route::Table(deployments.key.clone());
    press(window, cx, "cmd-k")?;
    let open = eventually(window, cx, |_, cx| workspace.read(cx).palette().is_some()).await?;
    type_text(window, cx, "deploy")?;
    let ranked = eventually(window, cx, |_, cx| {
        let top = workspace.read(cx).palette().and_then(|palette| palette.read(cx).top_label());
        top.as_deref() == Some(&*deployments.kind)
    })
    .await?;
    press(window, cx, "cmd-enter")?;
    let ok = eventually(window, cx, |_, cx| {
        let opened = ws_at(shell, 3, cx).is_some_and(|ws| *ws.read(cx).route() == deployments_route);
        let here = workspace.read(cx);
        tabs_of(shell, cx) == (5, 0) && opened && *here.route() == pods_route && here.palette().is_none()
    })
    .await?;
    report.check(
        "cmd-enter in the palette opens its choice in a background tab and leaves this tab where it was",
        open && ranked && ok,
    );
    if cx.update(|cx| workspace.read(cx).palette().is_some()) {
        press(window, cx, "escape")?;
    }
    // The steps below count on four tabs.
    if cx.update(|cx| {
        tabs_of(shell, cx).0 == 5 && ws_at(shell, 3, cx).is_some_and(|ws| *ws.read(cx).route() == deployments_route)
    }) {
        in_window(window, cx, |window, cx| shell.update(cx, |shell, cx| shell.close_tab(3, window, cx)))?;
    }
    let four =
        eventually(window, cx, |_, cx| tabs_of(shell, cx) == (4, 0) && *workspace.read(cx).route() == pods_route)
            .await?;
    if !four {
        return Err(format!(
            "expected four tabs after the open-in-new-tab steps, found {:?}",
            cx.update(|cx| tabs_of(shell, cx))
        ));
    }
    in_window(window, cx, |window, cx| workspace.update(cx, |ws, cx| ws.focus_pane(window, cx)))?;

    // 5. Middle-click closes a tab; cmd-w closes one and cmd-shift-t brings it back.
    let ids: Vec<TabId> = cx.update(|cx| shell.read(cx).tab_ids());
    let strip = cx.update(|cx| shell.read(cx).strip_geometry());
    say(format!(
        "strip: {} tabs of {:.0} px from x {:.0}, y {:.0}..{:.0}",
        strip.tabs,
        f32::from(strip.tab_width),
        f32::from(strip.bounds.left() + strip.scroll_x),
        f32::from(strip.bounds.top()),
        f32::from(strip.bounds.bottom())
    ));
    if let Some(victim) = ids.get(2).copied().filter(|_| ids.len() == 4) {
        let at = cx.update(|cx| tab_center(shell, 2, cx));
        mouse_move(window, cx, at, None, Modifiers::default())?;
        mouse_down(window, cx, at, MouseButton::Middle)?;
        mouse_up(window, cx, at, MouseButton::Middle)?;
        let ok = eventually(window, cx, |_, cx| {
            let shell = shell.read(cx);
            shell.tab_count() == 3 && shell.index_of(victim).is_none()
        })
        .await?;
        report.check("a middle-click on a tab closes it", ok);
    }
    let index = cx.update(|cx| index_of(shell, &second, cx)).ok_or("the second tab is gone")?;
    in_window(window, cx, |window, cx| shell.update(cx, |shell, cx| shell.activate(index, window, cx)))?;
    settle(window, cx)?;
    let history = cx.update(|cx| second.read(cx).history().entries().len());
    let (count, closed) = cx.update(|cx| (shell.read(cx).tab_count(), Windows::closed_count(cx)));
    // Nothing of the closed tab may be kept alive from here.
    drop((second, nav2, table2));
    press(window, cx, "cmd-w")?;
    let ok = eventually(window, cx, |_, cx| {
        shell.read(cx).tab_count() == count - 1 && Windows::closed_count(cx) == closed + 1
    })
    .await?;
    report.check("cmd-w closes the active tab", ok);
    press(window, cx, "cmd-shift-t")?;
    let ok = eventually(window, cx, |_, cx| {
        let back = ws_at(shell, index, cx);
        tabs_of(shell, cx) == (count, index)
            && back.is_some_and(|ws| {
                *ws.read(cx).route() == pods_route
                    && ws.read(cx).history().entries().len() == history
                    && table_snapshot(&ws, cx).is_some_and(|s| s.search == needle && s.visible_rows > 0)
            })
    })
    .await?;
    report.check("cmd-shift-t reopens it where it was: route, history and search", ok);
    report.check("reopening a tab on a live cluster connects nothing", cx.update(|cx| Sessions::live_count(cx) == 1));

    // 6. Move the tab to a window of its own: the same live views, in another window.
    let moved = cx.update(|cx| workspace_of(shell, cx)).ok_or("the reopened tab has no workspace")?;
    settle(window, cx)?;
    let before = cx.update(|cx| table_snapshot(&moved, cx)).ok_or("the reopened tab has no table")?;
    let pane = cx.update(|cx| pane_id(&moved, cx));
    let (stores, requests) = cx.update(|cx| {
        let session = session.read(cx);
        (session.registry().read(cx).store_count(), session.session().stats().requests)
    });
    let count = cx.update(|cx| shell.read(cx).tab_count());
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(MoveTabToNewWindow), cx))?;
    let (window_b, shell_b) = new_window(&[window], cx).await?;
    let ok = eventually(window_b, cx, |_, cx| {
        tabs_of(&shell_b, cx) == (1, 0)
            && ws_at(&shell_b, 0, cx).as_ref() == Some(&moved)
            && shell.read(cx).tab_count() == count - 1
    })
    .await?;
    report.check("moving a tab to a new window takes it out of the old one, the same workspace", ok);
    let after = cx.update(|cx| table_snapshot(&moved, cx));
    let same = cx.update(|cx| same_view(&moved, &before, cx))
        && (!quiet || after.is_some_and(|s| s.first_names == before.first_names));
    report.check(
        "the moved tab shows the same pane with the same rows, search and selection",
        same && cx.update(|cx| pane_id(&moved, cx)) == pane,
    );
    let (stores_now, requests_now) = cx.update(|cx| {
        let session = session.read(cx);
        (session.registry().read(cx).store_count(), session.session().stats().requests)
    });
    say(format!("moved a tab: {stores} -> {stores_now} stores, {} requests meanwhile", requests_now - requests));
    report.check("moving a tab opens no store", stores_now <= stores);
    // The search field was made anew for the new window: it must still drive the table.
    press(window_b, cx, "/")?;
    let focused = eventually(window_b, cx, |window, cx| table_focus(&moved, window, cx) == PaneFocus::Search).await?;
    type_text(window_b, cx, "q")?;
    let ok = eventually(window_b, cx, |_, cx| {
        table_snapshot(&moved, cx).is_some_and(|s| s.search.len() == needle.len() + 1 && s.search != needle)
    })
    .await?;
    report.check("typing in the moved tab's search field filters its table", focused && ok);
    press(window_b, cx, "escape")?;
    let cleared = eventually(window_b, cx, |_, cx| {
        table_snapshot(&moved, cx).is_some_and(|s| s.search.is_empty() && s.visible_rows > 0)
    })
    .await?;
    report.check("escape in the moved tab's search field clears the search", cleared);
    // An object opened there loads and renders: its tasks find the tab's new window.
    let table = cx.update(|cx| moved.read(cx).table_pane().cloned()).ok_or("the moved tab has no table")?;
    let opened =
        in_window(window_b, cx, |window, cx| table.update(cx, |table, cx| table.selftest_open_first_row(window, cx)))?;
    drop(table);
    let loaded = eventually(window_b, cx, |_, cx| detail_snapshot(&moved, cx).is_some_and(|s| s.loaded)).await?;
    report.check("an object opened in the moved tab loads (its watch finds the tab's new window)", opened && loaded);
    press(window_b, cx, "2")?;
    let yaml = eventually(window_b, cx, |_, cx| {
        detail_snapshot(&moved, cx).is_some_and(|s| s.tab == ObjectTab::Yaml && s.yaml_bytes.is_some())
    })
    .await?;
    report.check("and shows its YAML there", yaml);
    if !(opened && loaded && yaml) {
        let state =
            cx.update(|cx| format!("route {:?}, detail {:?}", moved.read(cx).route(), detail_snapshot(&moved, cx)));
        say(format!("  state: opened {opened}, {state}"));
    }
    let nav = cx.update(|cx| moved.read(cx).navigator().clone());
    cx.update(|cx| nav.back(cx));
    eventually(window_b, cx, |_, cx| *moved.read(cx).route() == pods_route).await?;
    drop(nav);

    // 7. Dragging: reorder within the strip, tear off into a window, drop onto another strip.
    settle(window, cx)?;
    let ids: Vec<TabId> = cx.update(|cx| shell.read(cx).tab_ids());
    if ids.len() != 2 {
        return Err(format!("the drag steps need two tabs in the first window, found {}", ids.len()));
    }
    let (from, to) = cx.update(|cx| (tab_center(shell, 0, cx), tab_center(shell, 1, cx)));
    drag(window, cx, from, to)?;
    let ok = eventually(window, cx, |_, cx| shell.read(cx).tab_ids() == [ids[1], ids[0]]).await?;
    report.check("dragging a tab along the strip reorders it", ok);
    report.check("a drag that ended leaves no drag state behind", cx.update(|cx| !crate::tab_drag::dragging(cx)));

    // Drifting over the window's top edge on the way is still a reorder, not a tear-off.
    let ids: Vec<TabId> = cx.update(|cx| shell.read(cx).tab_ids());
    let (from, to) = cx.update(|cx| (tab_center(shell, 0, cx), tab_center(shell, 1, cx)));
    let windows = cx.update(|cx| Windows::shells(cx).len());
    drag(window, cx, from, point(to.x, px(-9.)))?;
    let ok = eventually(window, cx, |_, cx| {
        shell.read(cx).tab_ids() == [ids[1], ids[0]]
            && Windows::shells(cx).len() == windows
            && !crate::tab_drag::dragging(cx)
    })
    .await?;
    report.check("a tab released just above the window's top edge is reordered, not torn off", ok);
    if !ok {
        // A window torn off by mistake must not confuse the steps below.
        for (extra, extra_shell) in cx.update(|cx| Windows::shells(cx)) {
            if extra != window && extra != window_b {
                in_window(extra, cx, |window, cx| extra_shell.update(cx, |shell, cx| shell.close_window(window, cx)))?;
            }
        }
        return Err("the drag steps cannot go on after a tear-off that should have been a reorder".into());
    }

    // Escape during a drag puts the tab back where it was.
    let ids: Vec<TabId> = cx.update(|cx| shell.read(cx).tab_ids());
    let (from, to) = cx.update(|cx| (tab_center(shell, 0, cx), tab_center(shell, 1, cx)));
    let held = Some(MouseButton::Left);
    mouse_move(window, cx, from, None, Modifiers::default())?;
    mouse_down(window, cx, from, MouseButton::Left)?;
    mouse_move(window, cx, from + point(px(6.), px(0.)), held, Modifiers::default())?;
    mouse_move(window, cx, to, held, Modifiers::default())?;
    let moved_live = cx.update(|cx| shell.read(cx).tab_ids() == [ids[1], ids[0]] && crate::tab_drag::dragging(cx));
    press(window, cx, "escape")?;
    let put_back = cx.update(|cx| shell.read(cx).tab_ids() == ids && !crate::tab_drag::dragging(cx));
    mouse_up(window, cx, to, MouseButton::Left)?;
    let ok = eventually(window, cx, |_, cx| shell.read(cx).tab_ids() == ids && !crate::tab_drag::dragging(cx)).await?;
    report.check("a dragged tab moves along live, and escape puts it back", moved_live && put_back && ok);
    if !(moved_live && put_back) {
        say(format!("  moved live {moved_live}, put back {put_back}"));
    }

    let ids: Vec<TabId> = cx.update(|cx| shell.read(cx).tab_ids());
    let torn = cx.update(|cx| ws_at(shell, 0, cx)).ok_or("the first tab has no workspace")?;
    let from = cx.update(|cx| tab_center(shell, 0, cx));
    let frame_a = frame_of(window, cx)?;
    drag(window, cx, from, point(px(300.), px(500.)))?;
    let (window_c, shell_c) = new_window(&[window, window_b], cx).await?;
    let ok = eventually(window_c, cx, |_, cx| {
        shell_c.read(cx).tab_ids() == [ids[0]]
            && ws_at(&shell_c, 0, cx).as_ref() == Some(&torn)
            && shell.read(cx).tab_ids() == [ids[1]]
    })
    .await?;
    report.check("releasing a tab outside the strip tears it off into a window of its own", ok);
    let frame_c = frame_of(window_c, cx)?;
    let tab_c = cx.update(|cx| tab_center(&shell_c, 0, cx));
    let offset = (frame_c.origin + tab_c) - (frame_a.origin + point(px(300.), px(500.)));
    say(format!(
        "torn off: the tab's middle is {:.0}, {:.0} px from where it was released",
        f32::from(offset.x),
        f32::from(offset.y)
    ));
    report.check(
        "the new window appears with the tab under the cursor",
        offset.x.abs() <= px(130.) && offset.y.abs() <= px(20.),
    );

    // The torn-off tab opens an object and its YAML in its new window; both must survive the
    // next move, after which that window is gone.
    let opened = match cx.update(|cx| torn.read(cx).table_pane().cloned()) {
        Some(table) => {
            eventually(window_c, cx, |_, cx| table_snapshot(&torn, cx).is_some_and(|s| s.visible_rows > 0)).await?;
            in_window(window_c, cx, |window, cx| {
                table.update(cx, |table, cx| table.selftest_open_first_row(window, cx))
            })?
        }
        None => false,
    };
    eventually(window_c, cx, |_, cx| detail_snapshot(&torn, cx).is_some_and(|s| s.loaded)).await?;
    press(window_c, cx, "2")?;
    let shown = eventually(window_c, cx, |_, cx| {
        detail_snapshot(&torn, cx).is_some_and(|s| s.tab == ObjectTab::Yaml && s.yaml_bytes.is_some())
    })
    .await?;
    let yaml = cx.update(|cx| detail_snapshot(&torn, cx).map(|s| (s.hide_managed, s.yaml_bytes)));

    // Onto the first window's strip, before its only tab. The release happens outside the
    // window the drag started in, as it does for a real one.
    let strip_a = cx.update(|cx| shell.read(cx).strip_geometry());
    let target = frame_a.origin
        + point(strip_a.bounds.left() + strip_a.scroll_x + strip_a.tab_width * 0.25, strip_a.bounds.top() + px(10.));
    // What the windows report about being on screen (the self-test's drags reach hidden
    // windows too: it runs behind whatever else is on the screen), and how many of the
    // displays are placed among the others (what a drag to another display goes by).
    let on_screen = cx.update(|cx| (shell_c.read(cx).on_screen(), shell.read(cx).on_screen()));
    let displays = cx.update(|cx| (crate::tab_drag::Displays::read(cx).known(), cx.displays().len()));
    say(format!(
        "merge: source window on screen {}, target window on screen {}; {} of {} displays placed",
        on_screen.0, on_screen.1, displays.0, displays.1
    ));
    drag(window_c, cx, tab_c, target - frame_c.origin)?;
    let ok = eventually(window, cx, |_, cx| {
        shell.read(cx).tab_ids() == [ids[0], ids[1]]
            && ws_at(shell, 0, cx).as_ref() == Some(&torn)
            && Windows::shells(cx).len() == 2
    })
    .await?;
    report.check("dropping it on another window's strip moves it there, at the place it was dropped", ok);
    report.check(
        "the window it left closed, and the tab is the active one where it landed",
        cx.update(|cx| {
            !Windows::shells(cx).iter().any(|(handle, _)| *handle == window_c) && tabs_of(shell, cx) == (2, 0)
        }),
    );
    // The object pane came along: its YAML is shown again in this window, and still reacts.
    let same = eventually(window, cx, |_, cx| {
        let now = detail_snapshot(&torn, cx).filter(|s| s.tab == ObjectTab::Yaml);
        now.map(|s| (s.hide_managed, s.yaml_bytes)) == yaml && yaml.is_some_and(|(_, bytes)| bytes.is_some())
    })
    .await?;
    press(window, cx, "m")?;
    let toggled = eventually(window, cx, |_, cx| {
        let now = detail_snapshot(&torn, cx).filter(|s| s.yaml_bytes.is_some());
        now.is_some_and(|s| Some(s.hide_managed) != yaml.map(|(hidden, _)| hidden))
    })
    .await?;
    report.check(
        "an object pane moved between windows shows its YAML again and reacts to keys there",
        opened && shown && same && toggled,
    );
    if !(opened && shown && same && toggled) {
        let state = cx.update(|cx| format!("{:?}, {:?}", torn.read(cx).route(), detail_snapshot(&torn, cx)));
        say(format!("  opened {opened}, shown {shown}, same {same}, toggled {toggled}; before {yaml:?}; now {state}"));
    }
    let nav = cx.update(|cx| torn.read(cx).navigator().clone());
    cx.update(|cx| nav.back(cx));
    eventually(window, cx, |_, cx| torn.read(cx).table_pane().is_some()).await?;
    drop((shell_c, torn, nav));

    // 8. A reconnect reaches every tab of the cluster, in every window.
    let active_a = cx.update(|cx| workspace_of(shell, cx)).ok_or("the first window's tab has no workspace")?;
    let background = cx.update(|cx| ws_at(shell, 1, cx)).ok_or("the first window's second tab has no workspace")?;
    let panes = cx.update(|cx| [pane_id(&active_a, cx), pane_id(&moved, cx), pane_id(&background, cx)]);
    let replaced = std::rc::Rc::new(std::cell::Cell::new(false));
    let subscription = cx.update(|cx| {
        let replaced = replaced.clone();
        cx.subscribe(session, move |_, event: &SessionEvent, _| {
            if matches!(event, SessionEvent::Replaced) {
                replaced.set(true);
            }
        })
    });
    cx.update(|cx| session.update(cx, |s, cx| s.reconnect(cx)));
    wait_for(cx, "the reconnect to replace the session", |cx| match session.read(cx).reconnect_state() {
        ReconnectState::Failed(error) => Some(Err(format!("the reconnect failed: {error}"))),
        _ => replaced.get().then_some(Ok(())),
    })
    .await??;
    drop(subscription);
    let rebuilt_a = eventually(window, cx, |_, cx| pane_id(&active_a, cx) != panes[0]).await?;
    let rebuilt_b = eventually(window_b, cx, |_, cx| pane_id(&moved, cx) != panes[1]).await?;
    report.check("after a reconnect the active tab of each window is rebuilt", rebuilt_a && rebuilt_b);
    let waiting = cx.update(|cx| pane_id(&background, cx) == panes[2] && Sessions::live_count(cx) == 1);
    report.check("a background tab waits, and there is still one session", waiting);
    press(window, cx, "ctrl-tab")?;
    let ok =
        eventually(window, cx, |_, cx| tabs_of(shell, cx) == (2, 1) && pane_id(&background, cx) != panes[2]).await?;
    report.check("the background tab is rebuilt when it is shown", ok);
    drop((active_a, background));

    // 8b. A picker re-targets the cluster (other options) while a reconnect is still
    // connecting: the reconnect is started when the re-target has only its discovery left, so
    // that it arrives second. The picker's choice must stand: a reconnect that was overtaken
    // must not put the old connection back (and rebuild every tab once more).
    let retarget: Vec<(Arc<str>, Arc<str>)> = vec![("selftest".into(), "retarget".into())];
    let before = cx.update(|cx| session.read(cx).epoch());
    let reconnecting = std::rc::Rc::new(std::cell::Cell::new(false));
    let (attempt, watching) = cx.update(|cx| {
        let target = ConnectTarget { choices: retarget.clone(), ..session.read(cx).target().clone() };
        let Connecting::Pending(attempt) = Sessions::connect(target, Join::Chosen, cx) else {
            return Err("a connect with other options did not start an attempt".to_string());
        };
        let (session, reconnecting) = (session.clone(), reconnecting.clone());
        let watching = cx.observe(&attempt, move |attempt, cx| {
            let discovering = matches!(attempt.read(cx).state(), AttemptState::Running(ConnectStage::Discovering));
            if discovering && !reconnecting.replace(true) {
                session.update(cx, |session, cx| session.reconnect(cx));
            }
        });
        Ok((attempt, watching))
    })?;
    wait_for(cx, "the re-target to connect", |cx| match attempt.read(cx).state() {
        AttemptState::Running(_) => None,
        AttemptState::Connected => Some(Ok(())),
        other => Some(Err(format!("the re-target ended as {other:?}"))),
    })
    .await??;
    drop((attempt, watching));
    // Every connect flow has ended, the overtaken reconnect included.
    let pending = cx.update(|cx| cx.global::<Sessions>().pending().clone());
    pending.settled(true).await;
    settle(window, cx)?;
    let (installs, stands) = cx.update(|cx| {
        let live = session.read(cx);
        let stands = live.target().choices == retarget
            && matches!(live.reconnect_state(), ReconnectState::Idle)
            && live.lost().is_none()
            && !live.session().is_closed();
        (live.epoch() - before, stands)
    });
    say(format!(
        "re-target during a reconnect: the session was replaced {installs} time(s); the reconnect was started \
         while the re-target was discovering: {}",
        reconnecting.get()
    ));
    report.check("a reconnect overtaken by a re-target does not put the old connection back", stands);
    let ok = eventually(window, cx, |_, cx| {
        let shown = workspace_of(shell, cx);
        Sessions::live_count(cx) == 1
            && shown.is_some_and(|ws| table_snapshot(&ws, cx).is_none_or(|s| s.visible_rows > 0))
    })
    .await?;
    report.check("the cluster's tabs show the re-targeted session", ok);

    // 9. Tabs on a second cluster: two sessions, and closing its last tab closes that cluster's.
    let other = if demo == "demo-small" { "demo-churn" } else { "demo-small" };
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(NewClusterTab), cx))?;
    let ok = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (3, 2) && welcome_of(shell, cx).is_some()).await?;
    report.check("a new cluster tab shows the cluster picker", ok);
    let first_picker = cx.update(|cx| welcome_of(shell, cx)).ok_or("the new tab shows no cluster picker")?;
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(NewClusterTab), cx))?;
    eventually(window, cx, |_, cx| tabs_of(shell, cx) == (4, 3) && welcome_of(shell, cx).is_some()).await?;
    let welcome = cx.update(|cx| welcome_of(shell, cx)).ok_or("the second new tab shows no cluster picker")?;
    // Both pickers ask for the same cluster before either is connected, the second with other
    // options: its connect supersedes the first one's, whose tab must not be left waiting.
    let chosen: Vec<(Arc<str>, Arc<str>)> = vec![("selftest".into(), "superseding".into())];
    cx.update(|cx| {
        first_picker.update(cx, |welcome, cx| welcome.connect_to(ConnectTarget::by_id("demo", other), cx));
        let target = ConnectTarget { choices: chosen.clone(), ..ConnectTarget::by_id("demo", other) };
        welcome.update(cx, |welcome, cx| welcome.connect_to(target, cx));
    });
    let elsewhere = wait_for(cx, "the second demo cluster to connect", |cx| {
        match welcome_of(shell, cx).and_then(|welcome| welcome.read(cx).connect_error()) {
            Some(error) => Some(Err(format!("could not connect to {other}: {error}"))),
            None => workspace_of(shell, cx).map(Ok),
        }
    })
    .await??;
    drop(welcome);
    let followed = eventually(window, cx, |_, cx| {
        let theirs = elsewhere.read(cx).session().entity_id();
        ws_at(shell, 2, cx).is_some_and(|ws| ws.read(cx).session().entity_id() == theirs)
    })
    .await?;
    let as_chosen = cx.update(|cx| elsewhere.read(cx).session().read(cx).target().choices == chosen);
    report.check(
        "a connect superseded by another picker's choice hands its tab over: both share the session as last chosen",
        followed && as_chosen,
    );
    if !followed {
        let state = cx.update(|cx| first_picker.read(cx).connecting_to().map(|title| title.to_string()));
        say(format!("  the first picker is still connecting to {state:?}"));
    }
    drop(first_picker);
    let (two, name) = cx.update(|cx| {
        let theirs = elsewhere.read(cx).session().clone();
        let two = theirs.entity_id() != session.entity_id() && Sessions::live_count(cx) == 2;
        (two, theirs.read(cx).session().display_name().clone())
    });
    report.check("a tab connected to another cluster has a session of its own", two);
    let first_name = cx.update(|cx| session.read(cx).session().display_name().clone());
    let titled = eventually(window, cx, |window, _| window.window_title().contains(&*name)).await?;
    press(window, cx, "cmd-1")?;
    let retitled = eventually(window, cx, |window, _| window.window_title().contains(&*first_name)).await?;
    report.check("the window is titled after its active tab's cluster", titled && retitled && name != first_name);
    let labelled = cx.update(|cx| {
        let keys = shell.read(cx).cluster_keys(cx);
        crate::cluster_identity::distinct_clusters(keys.iter().map(|key| key.as_deref())) > 1
    });
    report.check("tabs name their cluster once the window mixes clusters", labelled);
    clusters_and_links(window, shell, session, pods, cx, report).await?;
    let engine = cx.update(|cx| elsewhere.read(cx).session().read(cx).session().clone());
    drop(elsewhere);
    press(window, cx, "cmd-9")?;
    eventually(window, cx, |_, cx| tabs_of(shell, cx) == (4, 3)).await?;
    press(window, cx, "cmd-w")?;
    let held = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (3, 2)).await?
        && cx.update(|cx| Sessions::live_count(cx) == 2 && !engine.is_closed());
    report.check("closing one of a cluster's two tabs keeps its session", held);
    press(window, cx, "cmd-w")?;
    let ok = eventually(window, cx, |_, cx| {
        shell.read(cx).tab_count() == 2 && Sessions::live_count(cx) == 1 && engine.is_closed()
    })
    .await?;
    report.check("closing a cluster's last tab closes its session after the grace period", ok);
    report.check("the other cluster's session is untouched", cx.update(|cx| !session.read(cx).session().is_closed()));

    // 10. The layout survives being saved and restored; restored tabs connect when shown.
    settle(window, cx)?;
    let ok = eventually(window, cx, |_, cx| Persist::get(cx).windows == Windows::snapshot(cx)).await?;
    report.check("the layout is saved shortly after it changes", ok);
    let snapshot = cx.update(|cx| Windows::snapshot(cx));
    let json = serde_json::to_string(&snapshot).map_err(|error| format!("the layout does not serialize: {error}"))?;
    let read: Vec<SavedWindow> =
        serde_json::from_str(&json).map_err(|error| format!("the layout does not read back: {error}"))?;
    report.check("the layout of two windows reads back from JSON as it was saved", read == snapshot && read.len() == 2);
    let saved = read.into_iter().next().ok_or("the layout is empty")?;
    // Restored twice over, for a window with several tabs that stay unconnected, and with
    // option choices nobody is connected with (any more): a tab that comes back must join the
    // cluster's session as it is, not re-target it for every other tab.
    let mut saved = SavedWindow { tabs: [saved.tabs.clone(), saved.tabs.clone()].concat(), ..saved };
    let live_targets: Vec<_> = saved.tabs.iter().map(|tab| tab.target.clone()).collect();
    for target in saved.tabs.iter_mut().filter_map(|tab| tab.target.as_mut()) {
        target.choices = vec![("selftest".into(), "stale".into())];
    }
    let (epoch, choices) = cx.update(|cx| (session.read(cx).epoch(), session.read(cx).target().choices.clone()));
    cx.update(|cx| Windows::restore(vec![saved.clone()], cx));
    let (window_d, shell_d) = new_window(&[window, window_b], cx).await?;
    let ok = eventually(window_d, cx, |_, cx| {
        let shell = shell_d.read(cx);
        let woken = shell.tabs().filter(|tab| !tab.read(cx).is_dormant()).count();
        (shell.tab_count(), shell.active_index()) == (saved.tabs.len(), saved.active)
            && woken == 1
            && workspace_of(&shell_d, cx).is_some()
    })
    .await?;
    report.check("a restored window has its tabs in order; only the active one connects", ok);
    let same = cx.update(|cx| {
        let restored: Vec<_> = shell_d.read(cx).tabs().map(|tab| tab.read(cx).to_saved(cx)).collect();
        restored.len() == saved.tabs.len()
            && restored.iter().zip(&saved.tabs).zip(&live_targets).all(|((restored, saved), live)| {
                // A tab that has connected reports the session's target, not its stale one.
                let same_target = restored.target == saved.target || restored.target == *live;
                restored.routes() == saved.routes() && restored.views == saved.views && same_target
            })
    });
    report.check("every restored tab has the routes, history position and searches it was saved with", same);
    report.check("restoring onto a live cluster connects nothing", cx.update(|cx| Sessions::live_count(cx) == 1));
    let joined = cx.update(|cx| {
        let live = session.read(cx);
        let shown = workspace_of(&shell_d, cx);
        live.epoch() == epoch
            && live.target().choices == choices
            && shown.is_some_and(|ws| ws.read(cx).session().entity_id() == session.entity_id())
    });
    report.check("a tab restored with other option choices joins the live session and leaves it as it is", joined);
    in_window(window_d, cx, |window, cx| window.dispatch_action(Box::new(CloseWindow), cx))?;
    drop(shell_d);
    let ok = eventually(window, cx, |_, cx| Windows::shells(cx).len() == 2).await?;
    report.check("closing a window leaves the others open", ok);
    // A closed window can be reopened like a closed tab.
    settle(window, cx)?;
    press(window, cx, "cmd-shift-t")?;
    let (window_e, shell_e) = new_window(&[window, window_b], cx).await?;
    let ok = eventually(window_e, cx, |_, cx| {
        tabs_of(&shell_e, cx) == (saved.tabs.len(), saved.active) && workspace_of(&shell_e, cx).is_some()
    })
    .await?;
    report.check("cmd-shift-t reopens a closed window with its tabs", ok);
    // "Close Others" on a background tab, with unconnected tabs between it and the active one:
    // the tab that is kept is shown, and none of the tabs on the way is woken only to be closed.
    let count = cx.update(|cx| shell_e.read(cx).tab_count());
    if count >= 4 {
        in_window(window_e, cx, |window, cx| shell_e.update(cx, |shell, cx| shell.activate(count - 1, window, cx)))?;
        eventually(window_e, cx, |_, cx| {
            tabs_of(&shell_e, cx) == (count, count - 1) && workspace_of(&shell_e, cx).is_some()
        })
        .await?;
        let bystander = cx.update(|cx| tab_at(&shell_e, count - 2, cx)).ok_or("the reopened window lost a tab")?;
        let keep = cx.update(|cx| shell_e.read(cx).tab_ids()[0]);
        let asleep = cx.update(|cx| bystander.read(cx).is_dormant());
        in_window(window_e, cx, |window, cx| shell_e.update(cx, |shell, cx| shell.close_others_of(keep, window, cx)))?;
        let kept = eventually(window_e, cx, |_, cx| {
            shell_e.read(cx).tab_ids() == [keep]
                && tabs_of(&shell_e, cx) == (1, 0)
                && workspace_of(&shell_e, cx).is_some()
        })
        .await?;
        let untouched = cx.update(|cx| bystander.read(cx).is_dormant());
        report.check(
            "\"close others\" on a background tab shows that tab and connects none of the tabs it closes",
            asleep && kept && untouched,
        );
        if !(asleep && kept && untouched) {
            say(format!("  asleep before {asleep}, kept {kept}, still asleep {untouched}"));
        }
        drop(bystander);
    } else {
        report.check(format!("the reopened window has four tabs for the close-others step (found {count})"), false);
    }
    in_window(window_e, cx, |window, cx| shell_e.update(cx, |shell, cx| shell.close_window(window, cx)))?;
    drop(shell_e);
    eventually(window, cx, |_, cx| Windows::shells(cx).len() == 2).await?;

    // cmd-n: a new window on the same cluster, sharing its session.
    settle(window, cx)?;
    press(window, cx, "cmd-n")?;
    let (window_f, shell_f) = new_window(&[window, window_b], cx).await?;
    let ok = eventually(window_f, cx, |_, cx| {
        let shown = workspace_of(&shell_f, cx);
        tabs_of(&shell_f, cx) == (1, 0)
            && shown.is_some_and(|ws| {
                ws.read(cx).session().entity_id() == session.entity_id() && *ws.read(cx).route() == Route::Overview
            })
            && Sessions::live_count(cx) == 1
    })
    .await?;
    report.check("cmd-n opens a window on the same cluster, sharing its session", ok);
    // That window closes while its tab is being dragged: the drag must end with it, not stay
    // behind to swallow the next escape.
    let at = cx.update(|cx| tab_center(&shell_f, 0, cx));
    let held = Some(MouseButton::Left);
    mouse_move(window_f, cx, at, None, Modifiers::default())?;
    mouse_down(window_f, cx, at, MouseButton::Left)?;
    mouse_move(window_f, cx, at + point(px(6.), px(0.)), held, Modifiers::default())?;
    mouse_move(window_f, cx, at + point(px(30.), px(0.)), held, Modifiers::default())?;
    let dragged = cx.update(|cx| crate::tab_drag::dragging(cx) && cx.has_active_drag());
    in_window(window_f, cx, |window, cx| shell_f.update(cx, |shell, cx| shell.close_window(window, cx)))?;
    drop(shell_f);
    let ok = eventually(window, cx, |_, cx| {
        Windows::shells(cx).len() == 2 && !crate::tab_drag::dragging(cx) && !cx.has_active_drag()
    })
    .await?;
    report.check("a window closed in the middle of a drag takes the drag with it", dragged && ok);
    if !(dragged && ok) {
        say(format!("  dragging before {dragged}, cleared {ok}"));
    }

    // 11. More tabs than fit: they narrow to their least width, then the strip scrolls and
    // keeps the active tab in view.
    settle(window, cx)?;
    let had = cx.update(|cx| shell.read(cx).tab_count());
    for _ in had..16 {
        press(window, cx, "cmd-t")?;
    }
    let opened = eventually(window, cx, |_, cx| tabs_of(shell, cx) == (16, 15)).await?;
    let fits = |window: &gpui::Window, cx: &App| {
        let strip = shell.read(cx).strip_geometry();
        let (width, tabs) = (f32::from(strip.tab_width), strip.tabs as f32);
        let (start, room) = (f32::from(strip.scroll_x), f32::from(strip.bounds.size.width));
        // The strip leaves room to grab the window by.
        let confined = strip.bounds.right() + px(60.) <= window.viewport_size().width + px(1.);
        (width, confined, tabs * width > room + 1., start, start + tabs * width <= room + 1.)
    };
    let ok = eventually(window, cx, |window, cx| {
        let (width, confined, overflows, start, last_in_view) = fits(window, cx);
        (95. ..=220.5).contains(&width) && confined && overflows && start < -1. && last_in_view
    })
    .await?;
    report.check(
        "with sixteen tabs the strip stays inside the window, scrolls, and keeps the active tab in view",
        opened && ok,
    );
    press(window, cx, "cmd-1")?;
    let back =
        eventually(window, cx, |window, cx| tabs_of(shell, cx) == (16, 0) && fits(window, cx).3.abs() < 1.).await?;
    report.check("selecting the first tab scrolls it back into view", back);
    let (width, confined, overflows, start, last_in_view) = in_window(window, cx, |window, cx| fits(window, cx))?;
    say(format!(
        "sixteen tabs: {width:.1} px each, strip inside the window {confined}, overflows {overflows}, first tab at \
         {start:.1}, last in view {last_in_view}"
    ));
    // Dragged to the end of a strip that overflows: held near the strip's right end, the strip
    // scrolls under the tab, which so reaches the last slot (not just the last one in view).
    let ids: Vec<TabId> = cx.update(|cx| shell.read(cx).tab_ids());
    let (from, strip) = cx.update(|cx| (tab_center(shell, 0, cx), shell.read(cx).strip_geometry()));
    let hold = point(strip.bounds.right() - px(8.), from.y);
    let held = Some(MouseButton::Left);
    mouse_move(window, cx, from, None, Modifiers::default())?;
    mouse_down(window, cx, from, MouseButton::Left)?;
    mouse_move(window, cx, from + point(px(6.), px(0.)), held, Modifiers::default())?;
    // The platform repeats the last drag event sixty times a second while the button is held.
    for _ in 0..90 {
        mouse_move(window, cx, hold, held, Modifiers::default())?;
    }
    mouse_up(window, cx, hold, MouseButton::Left)?;
    let ok = eventually(window, cx, |window, cx| {
        let now = shell.read(cx).tab_ids();
        let (_, _, _, _, last_in_view) = fits(window, cx);
        let moved = now.len() == ids.len() && now.last() == ids.first() && now[..now.len() - 1] == ids[1..];
        moved && tabs_of(shell, cx) == (16, 15) && last_in_view
    })
    .await?;
    report.check("a tab dragged to the end of an overflowing strip scrolls it and lands in the last slot", ok);
    if !ok {
        let at = cx.update(|cx| shell.read(cx).index_of(ids[0]));
        say(format!(
            "  the dragged tab is at {at:?}, the strip at {:.1}",
            in_window(window, cx, |w, cx| fits(w, cx))?.3
        ));
    }
    report.check("that drag leaves no drag state behind either", cx.update(|cx| !crate::tab_drag::dragging(cx)));
    drop((moved, shell_b));
    Ok(())
}

/// Back to one window with one tab, the one showing `workspace`, whatever the steps above
/// left behind.
pub(crate) async fn tidy_up(
    window: AnyWindowHandle,
    shell: &Entity<WindowShell>,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    for (other, other_shell) in cx.update(|cx| other_windows(window, cx)) {
        in_window(other, cx, |window, cx| other_shell.update(cx, |shell, cx| shell.close_window(window, cx)))?;
    }
    wait_for(cx, "the other windows to close", |cx| (Windows::shells(cx).len() == 1).then_some(())).await?;
    let index = cx.update(|cx| index_of(shell, workspace, cx)).ok_or("the first tab is gone")?;
    in_window(window, cx, |window, cx| {
        shell.update(cx, |shell, cx| {
            shell.activate(index, window, cx);
            shell.close_others(window, cx);
        });
    })?;
    let ok = eventually(window, cx, |_, cx| {
        tabs_of(shell, cx) == (1, 0) && workspace_of(shell, cx).as_ref() == Some(workspace)
    })
    .await?;
    report.check("closing the other windows and tabs leaves the first tab, still connected", ok);
    let ok = eventually(window, cx, |_, cx| Sessions::live_count(cx) == 1 && !crate::tab_drag::dragging(cx)).await?;
    report.check("one session is left for the one tab", ok);
    Ok(())
}
