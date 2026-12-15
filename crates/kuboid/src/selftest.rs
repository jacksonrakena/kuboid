//! Headless self-test: `KUBOID_SELFTEST=1 KUBOID_DEMO=demo-large kuboid` drives the app through
//! a scripted flow and reports on stderr with the prefix `[selftest]`. It ends with
//! `[selftest] PASS` and exit code 0, or `[selftest] FAIL: <reason>` and exit code 1 (any step
//! taking longer than 10 s, or a panic).
//!
//! # Self-test hooks
//!
//! The script drives panes only through the three traits below. Every method has a default
//! that means "not implemented", so a placeholder pane needs just `impl TableSelfTest for
//! TableView {}` and its steps are reported as `SKIP`. Pane engineers override the methods:
//!
//! * [`TableSelfTest`] (table_view.rs)
//!   * `selftest_snapshot` — return `Some(TableSnapshot)`: totals as currently rendered and
//!     the duration of the last view recompute.
//!   * `selftest_set_search` — apply a search exactly as typing in the search field does.
//!   * `selftest_set_sort` — apply a sort exactly as clicking a column header does.
//!   * `selftest_open_first_row` — open the first visible row as `enter` does (through the
//!     `Navigator`); return false when there is no row.
//! * [`DetailSelfTest`] (detail.rs) — `selftest_snapshot`: the tab shown and what has loaded.
//! * [`OverviewSelfTest`] (overview.rs) — `selftest_snapshot`: cards shown / loaded.
//!
//! Everything else (navigation, namespace filter, palette, namespace picker, stores) is driven
//! through the same public code paths the UI uses and needs no hooks.
//!
//! The keyboard section sends real keystrokes through `Window::dispatch_keystroke`, i.e. through
//! the keymap, the key contexts of the focused element and the focused input's text handler,
//! exactly as a key press does. Each expectation is a `check`: a failed one is reported and the
//! script carries on, so one run reports every broken shortcut; the run fails at the end.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Context, Entity, Keystroke, Modifiers, Window, WindowHandle,
};
use gpui_component::Root;
use kuboid_core::mock::MockProvider;
use kuboid_core::model::{SortKey, ViewSpec, natural_cmp};
use kuboid_core::types::{ResourceType, Scope, WatchStatus};

use crate::actions::{Cancel, Disconnect, OpenPalette};
use crate::app::KuboidApp;
use crate::nav::{ObjectTab, Route};
use crate::session_state::ClusterSession;
use crate::stores::{ResourceStore, ui_stats};
use crate::workspace::{OverlayKind, Workspace};

const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a `check` waits for the UI to get there.
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(20);

/// What the table pane currently shows.
#[derive(Clone, Debug)]
pub(crate) struct TableSnapshot {
    /// Rows in the store.
    pub total_rows: usize,
    /// Rows after search and namespace filter.
    pub visible_rows: usize,
    /// The search text in effect.
    pub search: String,
    /// The search matches every column, not only name and namespace.
    pub search_cells: bool,
    /// How long the last `compute_view` took.
    pub last_recompute: Option<Duration>,
    /// How many times this pane recomputed its view, and why the last time.
    pub recomputes: (u32, &'static str),
    /// Names of the first visible rows (at most 20), in display order.
    pub first_names: Vec<Arc<str>>,
    /// `(view index, name)` of the selected row.
    pub selected: Option<(usize, Arc<str>)>,
}

/// Where keyboard focus is within the table pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaneFocus {
    Search,
    Rows,
    Elsewhere,
}

pub(crate) trait TableSelfTest: Sized + 'static {
    fn selftest_snapshot(&self, _cx: &App) -> Option<TableSnapshot> {
        None
    }
    fn selftest_focus(&self, _window: &Window, _cx: &App) -> PaneFocus {
        PaneFocus::Elsewhere
    }
    fn selftest_set_search(&mut self, _text: &str, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn selftest_set_sort(&mut self, _key: SortKey, _descending: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn selftest_open_first_row(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        false
    }
}

/// What the object pane currently shows.
#[derive(Clone, Debug)]
pub(crate) struct DetailSnapshot {
    pub tab: ObjectTab,
    /// The object has been fetched.
    pub loaded: bool,
    /// Size of the YAML document, once rendered.
    pub yaml_bytes: Option<usize>,
    /// Number of events, once fetched.
    pub events: Option<usize>,
    /// The YAML tab's "Hide managed fields" switch.
    pub hide_managed: bool,
}

pub(crate) trait DetailSelfTest: Sized + 'static {
    fn selftest_snapshot(&self, _cx: &App) -> Option<DetailSnapshot> {
        None
    }
}

/// What the overview pane currently shows.
#[derive(Clone, Debug)]
pub(crate) struct OverviewSnapshot {
    pub cards: usize,
    /// Cards whose store has finished its initial list.
    pub loaded_cards: usize,
}

pub(crate) trait OverviewSelfTest: Sized + 'static {
    fn selftest_snapshot(&self, _cx: &App) -> Option<OverviewSnapshot> {
        None
    }
}

pub fn enabled() -> bool {
    std::env::var("KUBOID_SELFTEST").is_ok_and(|v| !v.is_empty() && v != "0")
}

fn say(line: impl AsRef<str>) {
    eprintln!("[selftest] {}", line.as_ref());
}

/// Makes a panic anywhere fail the run instead of hanging it.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        say(format!("FAIL: panic: {info}"));
        std::process::exit(1);
    }));
}

/// Runs the script against `window`, then quits the app (PASS) or exits with code 1 (FAIL).
pub fn run(window: WindowHandle<Root>, cx: &mut App) {
    cx.spawn(async move |cx| {
        let mut report = Report::default();
        let outcome = script(window, cx, &mut report).await;
        say(format!("{} checks, {} failed", report.checks, report.failures.len()));
        let outcome = outcome.and_then(|()| match report.failures.as_slice() {
            [] => Ok(()),
            failures => Err(format!("{} failed: {}", failures.len(), failures.join("; "))),
        });
        match outcome {
            Ok(()) => {
                say("PASS");
                cx.update(crate::app::quit);
            }
            Err(reason) => {
                say(format!("FAIL: {reason}"));
                cx.update(crate::app::shutdown).await;
                std::process::exit(1);
            }
        }
    })
    .detach();
}

/// Expectations that do not stop the script.
#[derive(Default)]
struct Report {
    checks: usize,
    failures: Vec<String>,
}

impl Report {
    fn check(&mut self, what: impl Into<String>, ok: bool) -> bool {
        let what = what.into();
        self.checks += 1;
        if ok {
            say(format!("ok: {what}"));
        } else {
            say(format!("CHECK FAILED: {what}"));
            self.failures.push(what);
        }
        ok
    }
}

async fn sleep(cx: &mut AsyncApp, duration: Duration) {
    cx.background_executor().timer(duration).await;
}

/// Polls `probe` on the UI thread until it yields a value or the step times out.
async fn wait_for<T>(cx: &mut AsyncApp, what: &str, mut probe: impl FnMut(&mut App) -> Option<T>) -> Result<T, String> {
    let deadline = Instant::now() + STEP_TIMEOUT;
    loop {
        if let Some(value) = cx.update(|cx| probe(cx)) {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out after {STEP_TIMEOUT:?} waiting for {what}"));
        }
        sleep(cx, POLL).await;
    }
}

/// Runs `f` with the window, as an event handler would (the root view is not leased, so `f`
/// may dispatch keystrokes, which draw).
fn in_window<R>(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    f: impl FnOnce(&mut Window, &mut App) -> R,
) -> Result<R, String> {
    cx.update_window(window, |_, window, cx| f(window, cx)).map_err(|error| format!("window is gone: {error}"))
}

/// Polls `probe` (with the window drawn up to date) until it holds or [`CHECK_TIMEOUT`] passes.
async fn eventually(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    mut probe: impl FnMut(&mut Window, &mut App) -> bool,
) -> Result<bool, String> {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    loop {
        settle(window, cx)?;
        if in_window(window, cx, &mut probe)? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        sleep(cx, POLL).await;
    }
}

/// Presses a key, e.g. `"cmd-k"`, `"escape"`, `"j"`.
fn press(window: AnyWindowHandle, cx: &mut AsyncApp, keys: &'static str) -> Result<(), String> {
    let stroke = Keystroke::parse(keys).map_err(|error| format!("bad keystroke {keys:?}: {error}"))?;
    in_window(window, cx, move |window, cx| {
        window.dispatch_keystroke(stroke, cx);
    })
}

/// Types `text` one key at a time.
fn type_text(window: AnyWindowHandle, cx: &mut AsyncApp, text: &str) -> Result<(), String> {
    for ch in text.chars() {
        let stroke = Keystroke {
            modifiers: Modifiers::default(),
            key: if ch == ' ' { "space".into() } else { ch.to_string() },
            key_char: Some(ch.to_string()),
        };
        in_window(window, cx, move |window, cx| {
            window.dispatch_keystroke(stroke, cx);
        })?;
    }
    Ok(())
}

/// Brings the rendered frame (and with it focus and the key dispatch tree) up to date, as the
/// next real key press would: a key nothing is bound to.
fn settle(window: AnyWindowHandle, cx: &mut AsyncApp) -> Result<(), String> {
    press(window, cx, "f19")
}

fn ms(duration: Duration) -> String {
    format!("{:.2} ms", duration.as_secs_f64() * 1000.)
}

fn table_snapshot(workspace: &Entity<Workspace>, cx: &App) -> Option<TableSnapshot> {
    workspace.read(cx).table_pane().and_then(|table| table.read(cx).selftest_snapshot(cx))
}

fn table_focus(workspace: &Entity<Workspace>, window: &Window, cx: &App) -> PaneFocus {
    workspace.read(cx).table_pane().map_or(PaneFocus::Elsewhere, |table| table.read(cx).selftest_focus(window, cx))
}

/// How many rows the engine itself shows for a name search within `namespaces`.
fn engine_count(
    store: &Entity<ResourceStore>,
    text: &str,
    namespaces: Option<Arc<HashSet<Arc<str>>>>,
    cx: &App,
) -> usize {
    let spec = ViewSpec { text: text.to_string(), search_cells: false, namespaces, sort: None };
    store.read(cx).model().compute_view(&spec).len()
}

fn detail_snapshot(workspace: &Entity<Workspace>, cx: &App) -> Option<DetailSnapshot> {
    workspace.read(cx).detail_pane().and_then(|detail| detail.read(cx).selftest_snapshot(cx))
}

async fn script(window: WindowHandle<Root>, cx: &mut AsyncApp, report: &mut Report) -> Result<(), String> {
    let started = Instant::now();
    let demo = std::env::var("KUBOID_DEMO").unwrap_or_default();
    if demo.is_empty() {
        return Err("KUBOID_SELFTEST requires KUBOID_DEMO=<demo cluster id>".into());
    }
    // Operations per second the demo cluster performs on its own.
    let churn = MockProvider::config_for(&demo).map_or(0., |config| config.churn_per_second);
    let app: Entity<KuboidApp> = window
        .update(cx, |root, _, _| root.view().clone().downcast::<KuboidApp>().ok())
        .map_err(|error| format!("window is gone: {error}"))?
        .ok_or("the window's root view is not KuboidApp")?;
    let window: AnyWindowHandle = window.into();

    // 1. Connect and discover.
    let workspace: Entity<Workspace> = wait_for(cx, "the demo cluster to connect", |cx| {
        let app = app.read(cx);
        match app.welcome().and_then(|welcome| welcome.read(cx).connect_error()) {
            Some(error) => Some(Err(format!("could not connect: {error}"))),
            None => app.workspace().cloned().map(Ok),
        }
    })
    .await??;
    let session = cx.update(|cx| workspace.read(cx).session().clone());
    let (cluster, types, listable) = cx.update(|cx| {
        let s = session.read(cx);
        (s.session().display_name().clone(), s.types().len(), s.types().iter().filter(|ty| ty.listable()).count())
    });
    say(format!("connected to {cluster} in {}: {types} types ({listable} listable)", ms(started.elapsed())));

    // 2. Navigate to pods.
    let pods = cx
        .update(|cx| session.read(cx).find_type("po").cloned())
        .ok_or("discovery did not report pods (short name po)")?;
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let navigated = Instant::now();
    cx.update(|cx| nav.navigate(Route::Table(pods.key.clone()), cx));
    wait_for(cx, "the pods table pane", |cx| {
        let ws = workspace.read(cx);
        (*ws.route() == Route::Table(pods.key.clone()) && ws.table_pane().is_some()).then_some(())
    })
    .await?;
    say(format!("navigated to {} in {}", pods.key, ms(navigated.elapsed())));

    // 3. Wait for the store (shared with the pane) to go live.
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(&pods, Scope::All, cx)));
    let store = handle.store().clone();
    wait_for(cx, "the pods store to become live", |cx| {
        let store = store.read(cx);
        match store.status() {
            WatchStatus::Live => Some(Ok(())),
            WatchStatus::Failed(error) => Some(Err(format!("pods watch failed: {error}"))),
            _ => None,
        }
    })
    .await??;
    let (rows, timings) = cx.update(|cx| {
        let store = store.read(cx);
        (store.model().len(), store.timings())
    });
    say(format!(
        "pods live: {rows} rows, first rows after {}, live after {}, {} applies",
        timings.first_rows.map_or_else(|| "-".into(), ms),
        timings.live.map_or_else(|| "-".into(), ms),
        timings.applies
    ));
    if rows == 0 {
        return Err("the pods store is live but empty".into());
    }
    report.check(
        "first pod rows arrive within 1.5 s of opening the table",
        timings.first_rows.is_some_and(|after| after < Duration::from_millis(1500)),
    );

    // 4. Search, sort and namespace filter, each compared with the engine's own answer.
    let table = cx.update(|cx| workspace.read(cx).table_pane().cloned()).ok_or("the table pane disappeared")?;
    if cx.update(|cx| table.read(cx).selftest_snapshot(cx)).is_none() {
        return Err("the table pane does not implement the self-test hooks".into());
    }
    // A pod from the middle of the store: its namespace is the one filtered to, and the first
    // word of its name the text searched for, so the two filters together still match rows.
    let (needle, namespace): (String, Arc<str>) = cx
        .update(|cx| {
            let rows = store.read(cx).model().rows();
            let row = rows.get(rows.len() / 2)?;
            Some((row.name.split('-').next().unwrap_or(&row.name).to_string(), row.namespace.clone()?))
        })
        .ok_or("the pods store has no namespaced pod")?;
    let agrees = |snapshot: &TableSnapshot, text: &str, namespaces: bool, cx: &App| {
        let namespaces = if namespaces { session.read(cx).selected_namespaces().cloned() } else { None };
        snapshot.visible_rows == engine_count(&store, text, namespaces, cx)
    };

    in_window(window, cx, |window, cx| table.update(cx, |table, cx| table.selftest_set_search(&needle, window, cx)))?;
    let snapshot = wait_for(cx, "the table search to apply", |cx| {
        table.read(cx).selftest_snapshot(cx).filter(|s| s.search == needle && agrees(s, &needle, false, cx))
    })
    .await?;
    say(format!(
        "table search {needle:?}: {} of {} rows visible (as the engine computes), recompute {}",
        snapshot.visible_rows,
        snapshot.total_rows,
        snapshot.last_recompute.map_or_else(|| "-".into(), ms)
    ));
    report.check(
        "the search narrows the table",
        snapshot.visible_rows > 0 && snapshot.visible_rows < snapshot.total_rows,
    );

    in_window(window, cx, |window, cx| table.update(cx, |table, cx| table.selftest_set_search("", window, cx)))?;
    in_window(window, cx, |window, cx| {
        table.update(cx, |table, cx| table.selftest_set_sort(SortKey::Name, true, window, cx))
    })?;
    let snapshot = wait_for(cx, "the table search to clear", |cx| {
        table.read(cx).selftest_snapshot(cx).filter(|s| s.search.is_empty() && s.visible_rows == s.total_rows)
    })
    .await?;
    say(format!(
        "table sort Name desc: {} rows visible, first {:?}, recompute {}",
        snapshot.visible_rows,
        snapshot.first_names.first().map(|name| &**name).unwrap_or_default(),
        snapshot.last_recompute.map_or_else(|| "-".into(), ms)
    ));
    report.check(
        "sorting by name descending orders the rows",
        snapshot.first_names.len() > 1
            && snapshot.first_names.windows(2).all(|pair| natural_cmp(&pair[0], &pair[1]).is_ge()),
    );
    report.check(
        "a full-table recompute stays under 50 ms",
        snapshot.last_recompute.is_some_and(|took| took < Duration::from_millis(50)),
    );

    // The namespace filter goes through the session, exactly as the picker applies it.
    let relists_before = cx.update(|cx| session.read(cx).session().stats().relists);
    let filtered = Instant::now();
    cx.update(|cx| session.update(cx, |s, cx| s.set_selected_namespaces(Some(HashSet::from([namespace.clone()])), cx)));
    let snapshot = wait_for(cx, "the namespace filter to apply to the table", |cx| {
        table.read(cx).selftest_snapshot(cx).filter(|s| s.visible_rows < s.total_rows && agrees(s, "", true, cx))
    })
    .await?;
    say(format!(
        "namespace filter {namespace}: {} of {} rows visible (as the engine computes), applied in {}, recompute {}",
        snapshot.visible_rows,
        snapshot.total_rows,
        ms(filtered.elapsed()),
        snapshot.last_recompute.map_or_else(|| "-".into(), ms)
    ));
    let relists = cx.update(|cx| session.read(cx).session().stats().relists);
    report.check(
        format!("filtering by namespace re-lists nothing ({relists} re-lists so far)"),
        relists == relists_before,
    );

    // 5. Object detail and tabs.
    let first = snapshot.first_names.first().cloned().ok_or("the filtered table shows no row")?;
    if !in_window(window, cx, |window, cx| table.update(cx, |table, cx| table.selftest_open_first_row(window, cx)))? {
        return Err("the table could not open its first row".into());
    }
    let object = wait_for(cx, "the object pane", |cx| {
        let ws = workspace.read(cx);
        match ws.route() {
            Route::Object { r, .. } if ws.detail_pane().is_some() => Some(r.clone()),
            _ => None,
        }
    })
    .await?;
    say(format!("opened {}", object.url_path()));
    report.check(
        "opening the first row opens that row's object",
        object.name == first && object.namespace.as_ref() == Some(&namespace) && object.ty == pods.key,
    );
    let detail = cx.update(|cx| workspace.read(cx).detail_pane().cloned()).ok_or("the object pane disappeared")?;
    if cx.update(|cx| detail.read(cx).selftest_snapshot(cx)).is_none() {
        return Err("the object pane does not implement the self-test hooks".into());
    }
    for tab in [ObjectTab::Yaml, ObjectTab::Events, ObjectTab::Overview] {
        let switched = Instant::now();
        cx.update(|cx| nav.replace(Route::Object { r: object.clone(), tab }, cx));
        let snapshot = wait_for(cx, "the object pane to load the tab", |cx| {
            detail.read(cx).selftest_snapshot(cx).filter(|s| {
                s.tab == tab
                    && s.loaded
                    && match tab {
                        ObjectTab::Yaml => s.yaml_bytes.is_some(),
                        ObjectTab::Events => s.events.is_some(),
                        ObjectTab::Overview => true,
                    }
            })
        })
        .await?;
        say(format!(
            "tab {}: loaded in {}, yaml {} bytes, events {}",
            tab.label(),
            ms(switched.elapsed()),
            snapshot.yaml_bytes.map_or_else(|| "-".into(), |n| n.to_string()),
            snapshot.events.map_or_else(|| "-".into(), |n| n.to_string())
        ));
        if tab == ObjectTab::Yaml {
            report.check("the YAML tab holds a document", snapshot.yaml_bytes.is_some_and(|bytes| bytes > 50));
        }
    }
    report.check(
        "the object pane is the same entity across tab switches",
        cx.update(|cx| workspace.read(cx).detail_pane() == Some(&detail)),
    );
    cx.update(|cx| nav.back(cx));
    wait_for(cx, "back to return to the table", |cx| {
        (*workspace.read(cx).route() == Route::Table(pods.key.clone())).then_some(())
    })
    .await?;
    say("back: returned to the table");

    // The panes are the workspace's from here on: a pane kept alive by the script would keep
    // recomputing next to its successor.
    drop((table, detail));

    // 6. The menu-bar path: actions dispatched to the window rather than typed.
    settle(window, cx)?;
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(OpenPalette), cx))?;
    let palette =
        wait_for(cx, "the palette to open from a dispatched action", |cx| workspace.read(cx).palette().cloned())
            .await?;
    let all = cx.update(|cx| palette.read(cx).result_count());
    in_window(window, cx, |window, cx| palette.update(cx, |palette, cx| palette.set_query("po", window, cx)))?;
    let (hits, top) = cx.update(|cx| {
        let palette = palette.read(cx);
        (palette.result_count(), palette.top_label())
    });
    say(format!("palette: {all} items; query \"po\" → {hits} results, top {:?}", top.clone().unwrap_or_default()));
    report.check("the palette ranks Pod first for \"po\"", top.as_deref() == Some("Pod"));
    settle(window, cx)?;
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(Cancel), cx))?;
    wait_for(cx, "the palette to close", |cx| workspace.read(cx).overlay_kind().is_none().then_some(())).await?;

    // 7. Everything again, from the keyboard.
    keyboard(window, &workspace, &session, &store, &pods, &needle, &namespace, cx, report).await?;

    // 8. Overview.
    wait_for(cx, "the overview route", |cx| (*workspace.read(cx).route() == Route::Overview).then_some(())).await?;
    let overview = cx.update(|cx| workspace.read(cx).overview_pane().cloned()).ok_or("no overview pane")?;
    if cx.update(|cx| overview.read(cx).selftest_snapshot(cx)).is_none() {
        return Err("the overview pane does not implement the self-test hooks".into());
    }
    let loading = Instant::now();
    let snapshot = wait_for(cx, "the overview cards to load", |cx| {
        overview.read(cx).selftest_snapshot(cx).filter(|s| s.cards > 0 && s.loaded_cards == s.cards)
    })
    .await?;
    say(format!(
        "overview: {} of {} cards loaded after {}",
        snapshot.loaded_cards,
        snapshot.cards,
        ms(loading.elapsed())
    ));

    // 9. Steady-state UI cost: on the overview (every card's store live), then on the pods table.
    drop(overview);
    steady_state("overview", churn, window, &workspace, &session, cx, report).await?;
    cx.update(|cx| nav.navigate(Route::Table(pods.key.clone()), cx));
    wait_for(cx, "the pods table again", |cx| table_snapshot(&workspace, cx).filter(|s| s.visible_rows > 0)).await?;
    settle(window, cx)?;
    steady_state("pods table", churn, window, &workspace, &session, cx, report).await?;

    drop(handle);

    // 10. Back on the welcome screen: what `enter` connects to is what is on screen.
    drop((store, session, workspace));
    welcome_screen(window, &app, cx, report).await?;

    say(format!("finished in {}", ms(started.elapsed())));
    Ok(())
}

/// Disconnects and checks the cluster picker: a search that matches nothing leaves nothing
/// selected, so `enter` cannot connect to a cluster that is not listed.
async fn welcome_screen(
    window: AnyWindowHandle,
    app: &Entity<KuboidApp>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    settle(window, cx)?;
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(Disconnect), cx))?;
    let welcome = wait_for(cx, "the welcome screen after disconnecting", |cx| {
        app.read(cx).welcome().filter(|welcome| welcome.read(cx).selftest_selected().is_some()).cloned()
    })
    .await?;
    let restored = cx.update(|cx| welcome.read(cx).selftest_selected());
    say(format!("welcome: back on the cluster picker, {:?} selected", restored.as_deref().unwrap_or_default()));
    report.check("disconnecting returns to the cluster picker with the last cluster selected", restored.is_some());

    settle(window, cx)?;
    type_text(window, cx, "zzqqxx")?;
    let ok = eventually(window, cx, |_, cx| {
        let welcome = welcome.read(cx);
        welcome.selftest_rows() == 0 && welcome.selftest_selected().is_none()
    })
    .await?;
    report.check("a search that matches no cluster leaves none selected", ok);
    press(window, cx, "enter")?;
    sleep(cx, Duration::from_millis(300)).await;
    settle(window, cx)?;
    let ok = cx.update(|cx| {
        app.read(cx).workspace().is_none() && app.read(cx).welcome().is_some_and(|w| w.read(cx).selftest_idle())
    });
    report.check("enter with nothing listed does not connect to a hidden cluster", ok);
    press(window, cx, "escape")?;
    let ok = eventually(window, cx, |_, cx| {
        let welcome = welcome.read(cx);
        welcome.selftest_rows() > 0 && welcome.selftest_selected().is_some()
    })
    .await?;
    report.check("clearing the search lists and selects a cluster again", ok);
    Ok(())
}

/// Samples the UI counters once a second for three seconds and checks that the UI does no
/// more work than the cluster's own activity (`churn` operations per second) calls for, and
/// never more than one round per frame.
async fn steady_state(
    what: &str,
    churn: f64,
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    // Let the navigation that brought us here finish painting.
    sleep(cx, Duration::from_millis(500)).await;
    let mut previous = ui_stats::snapshot();
    let started = previous;
    let mut worst = ui_stats::Snapshot::default();
    let mut stores = 0;
    let mut pointer = in_window(window, cx, |window, _| window.mouse_position())?;
    for second in 1..=3 {
        sleep(cx, Duration::from_secs(1)).await;
        let now = ui_stats::snapshot();
        let delta = now.since(&previous);
        previous = now;
        let (live, engine) = cx.update(|cx| {
            let s = session.read(cx);
            (s.registry().read(cx).store_count(), s.session().stats())
        });
        stores = live.max(1) as u64;
        // Frames are also painted for hover effects when the user's pointer crosses the window.
        let (position, inside) = in_window(window, cx, |window, _| {
            let (at, size) = (window.mouse_position(), window.viewport_size());
            (at, at.x >= gpui::px(0.) && at.y >= gpui::px(0.) && at.x <= size.width && at.y <= size.height)
        })?;
        let hover = match (position != pointer, inside) {
            (true, true) => "; the pointer moved over the window",
            (false, true) => "; the pointer rests over the window",
            _ => "",
        };
        pointer = position;
        let pane = cx
            .update(|cx| table_snapshot(workspace, cx))
            .map(|s| format!("; the pane has recomputed {} times, last for {}", s.recomputes.0, s.recomputes.1))
            .unwrap_or_default();
        say(format!(
            "{what} t+{second}s: {} store applies, {} notifies, {} events, {} view recomputes, {} renders; {live} stores, {} watches, {} watch events total{pane}{hover}",
            delta.store_applies,
            delta.store_notifies,
            delta.store_events,
            delta.view_recomputes,
            delta.renders,
            engine.active_table_watches + engine.active_object_watches,
            engine.watch_events
        ));
        worst = ui_stats::Snapshot {
            store_applies: worst.store_applies.max(delta.store_applies),
            store_notifies: worst.store_notifies.max(delta.store_notifies),
            store_events: worst.store_events.max(delta.store_events),
            renders: worst.renders.max(delta.renders),
            view_recomputes: worst.view_recomputes.max(delta.view_recomputes),
        };
    }
    // Two views count their renders (workspace and pane), and timers may land a frame or two
    // either side of a one-second sample.
    report.check(
        format!("{what}: at most one frame per 16 ms ({} renders/s at worst)", worst.renders),
        worst.renders <= 2 * 66,
    );
    report.check(
        format!(
            "{what}: stores apply at most once per frame ({} applies/s over {stores} stores at worst)",
            worst.store_applies
        ),
        worst.store_applies <= stores * 64,
    );
    // One cluster operation can touch a pod, its event and its owner: a handful of stores.
    let budget = (churn * 4.).ceil() as u64 + 4;
    report.check(
        format!(
            "{what}: store work follows the cluster's activity ({} applies/s at worst, {churn}/s churn allows {budget})",
            worst.store_applies
        ),
        worst.store_applies <= budget,
    );
    let (panes, shown) =
        (ui_stats::table_panes(), u64::from(cx.update(|cx| workspace.read(cx).table_pane().is_some())));
    report.check(format!("{what}: panes navigated away from are released ({panes} table panes alive)"), panes == shown);
    // Each store has one consumer on screen. A change notified just before the first sample is
    // recomputed just after it, hence the slack.
    let total = previous.since(&started);
    report.check(
        format!(
            "{what}: views recompute only when a store changed ({} recomputes for {} notifies in 3 s)",
            total.view_recomputes, total.store_notifies
        ),
        total.view_recomputes <= total.store_notifies + 2,
    );
    Ok(())
}

/// Drives the app with real keystrokes. Starts on the pods table with `namespace` selected and
/// ends on the overview with all namespaces.
#[allow(clippy::too_many_arguments)]
async fn keyboard(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    store: &Entity<ResourceStore>,
    pods: &ResourceType,
    needle: &str,
    namespace: &Arc<str>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let ws = workspace.clone();
    let pods_route = Route::Table(pods.key.clone());
    let selected = |cx: &App| table_snapshot(&ws, cx).and_then(|s| s.selected);
    let selected_ix = |cx: &App| selected(cx).map(|(row_ix, _)| row_ix);
    // The table shows `needle` within the selected namespaces, and exactly the rows the engine
    // computes for that.
    let filtered = |cx: &App| {
        table_snapshot(&ws, cx).is_some_and(|s| {
            let expected = engine_count(store, needle, session.read(cx).selected_namespaces().cloned(), cx);
            s.search == needle && !s.search_cells && s.visible_rows == expected && expected > 0
        })
    };

    // --- rows: j/k, arrows ---
    settle(window, cx)?;
    let ok = eventually(window, cx, |window, cx| table_focus(&ws, window, cx) == PaneFocus::Rows).await?;
    note(report, &ws, window, cx, "the table rows have keyboard focus after navigating back", ok);
    press(window, cx, "j")?;
    let ok = eventually(window, cx, |_, cx| selected_ix(cx) == Some(0)).await?;
    note(report, &ws, window, cx, "j selects the first row", ok);
    press(window, cx, "j")?;
    let ok = eventually(window, cx, |_, cx| selected_ix(cx) == Some(1)).await?;
    note(report, &ws, window, cx, "j moves the selection down", ok);
    press(window, cx, "down")?;
    let ok = eventually(window, cx, |_, cx| selected_ix(cx) == Some(2)).await?;
    note(report, &ws, window, cx, "down moves the selection down", ok);
    press(window, cx, "k")?;
    press(window, cx, "up")?;
    let ok = eventually(window, cx, |_, cx| selected_ix(cx) == Some(0)).await?;
    note(report, &ws, window, cx, "k and up move the selection up", ok);
    let top = cx.update(|cx| selected(cx)).map(|(_, name)| name);

    // --- search field: typing never triggers single-key shortcuts ---
    press(window, cx, "/")?;
    let ok = eventually(window, cx, |window, cx| table_focus(&ws, window, cx) == PaneFocus::Search).await?;
    note(report, &ws, window, cx, "/ focuses the table search", ok);
    type_text(window, cx, "jky12:/")?;
    let ok = eventually(window, cx, |window, cx| {
        table_snapshot(&ws, cx).is_some_and(|s| s.search == "jky12:/")
            && table_focus(&ws, window, cx) == PaneFocus::Search
            && *ws.read(cx).route() == pods_route
            && ws.read(cx).overlay_kind().is_none()
    })
    .await?;
    note(report, &ws, window, cx, "j k y 1 2 : / typed into the search are text, not shortcuts", ok);
    press(window, cx, "escape")?;
    let ok = eventually(window, cx, |window, cx| {
        table_snapshot(&ws, cx).is_some_and(|s| s.search.is_empty())
            && table_focus(&ws, window, cx) == PaneFocus::Search
    })
    .await?;
    note(report, &ws, window, cx, "escape clears the search and stays in the field", ok);
    let ok = eventually(window, cx, |_, cx| selected(cx).map(|(_, name)| name) == top).await?;
    note(report, &ws, window, cx, "the selection survives being filtered out (kept by uid)", ok);
    type_text(window, cx, needle)?;
    let ok = eventually(window, cx, |_, cx| filtered(cx)).await?;
    note(report, &ws, window, cx, "typing in the search filters the table", ok);
    press(window, cx, "down")?;
    let ok = eventually(window, cx, |window, cx| {
        selected(cx).is_some() && table_focus(&ws, window, cx) == PaneFocus::Search
    })
    .await?;
    note(report, &ws, window, cx, "down in the search moves the row selection without leaving the field", ok);
    press(window, cx, "enter")?;
    let ok = eventually(window, cx, |window, cx| table_focus(&ws, window, cx) == PaneFocus::Rows).await?;
    note(report, &ws, window, cx, "enter in the search moves focus to the rows", ok);

    // --- open, object tabs, YAML toggles ---
    let chosen = cx.update(|cx| selected(cx)).map(|(_, name)| name);
    press(window, cx, "enter")?;
    let ok = eventually(window, cx, |_, cx| {
        matches!(ws.read(cx).route(), Route::Object { r, tab: ObjectTab::Overview } if Some(&r.name) == chosen.as_ref())
    })
    .await?;
    note(report, &ws, window, cx, "enter opens the selected row", ok);
    let on_tab = |tab: ObjectTab, cx: &App| {
        matches!(ws.read(cx).route(), Route::Object { tab: current, .. } if *current == tab)
            && detail_snapshot(&ws, cx).is_some_and(|s| s.tab == tab)
    };
    press(window, cx, "y")?;
    let ok = eventually(window, cx, |_, cx| {
        on_tab(ObjectTab::Yaml, cx) && detail_snapshot(&ws, cx).is_some_and(|s| s.yaml_bytes.is_some())
    })
    .await?;
    note(report, &ws, window, cx, "y jumps to the YAML tab", ok);
    let hidden = cx.update(|cx| detail_snapshot(&ws, cx)).and_then(|s| s.yaml_bytes);
    press(window, cx, "m")?;
    let ok = eventually(window, cx, |_, cx| {
        detail_snapshot(&ws, cx).is_some_and(|s| !s.hide_managed && s.yaml_bytes >= hidden)
    })
    .await?;
    note(report, &ws, window, cx, "m shows managed fields", ok);
    press(window, cx, "m")?;
    let ok = eventually(window, cx, |_, cx| {
        detail_snapshot(&ws, cx).is_some_and(|s| s.hide_managed && s.yaml_bytes == hidden)
    })
    .await?;
    note(report, &ws, window, cx, "m hides managed fields again", ok);
    for (key, tab) in [("1", ObjectTab::Overview), ("3", ObjectTab::Events), ("2", ObjectTab::Yaml)] {
        press(window, cx, key)?;
        let ok = eventually(window, cx, |_, cx| on_tab(tab, cx)).await?;
        note(report, &ws, window, cx, format!("{key} switches to the {} tab", tab.label()), ok);
    }
    press(window, cx, "m")?;
    press(window, cx, "1")?;
    press(window, cx, "m")?;
    let ok = eventually(window, cx, |_, cx| detail_snapshot(&ws, cx).is_some_and(|s| !s.hide_managed)).await?;
    note(report, &ws, window, cx, "m does nothing outside the YAML tab", ok);

    // --- back: the table comes back as it was left ---
    press(window, cx, "escape")?;
    let ok = eventually(window, cx, |window, cx| {
        *ws.read(cx).route() == pods_route
            && filtered(cx)
            && selected(cx).map(|(_, name)| name) == chosen
            && table_focus(&ws, window, cx) == PaneFocus::Rows
    })
    .await?;
    note(report, &ws, window, cx, "escape goes back; the table returns with its search, selection and focus", ok);
    press(window, cx, "escape")?;
    let ok = eventually(window, cx, |_, cx| {
        *ws.read(cx).route() == pods_route && table_snapshot(&ws, cx).is_some_and(|s| s.search.is_empty())
    })
    .await?;
    note(report, &ws, window, cx, "escape on the rows clears the search before going back", ok);

    // --- palette ---
    let deployments = cx.update(|cx| session.read(cx).find_type("deploy").cloned());
    press(window, cx, "cmd-k")?;
    let ok = eventually(window, cx, |window, cx| {
        ws.read(cx).overlay_kind() == Some(OverlayKind::Palette) && !ws.read(cx).pane_has_focus(window, cx)
    })
    .await?;
    note(report, &ws, window, cx, "cmd-k opens the palette and focuses it", ok);
    match &deployments {
        Some(deployments) => {
            type_text(window, cx, "deploy")?;
            let kind = deployments.kind.clone();
            let ok = eventually(window, cx, |_, cx| {
                ws.read(cx).palette().is_some_and(|p| p.read(cx).top_label().as_deref() == Some(&*kind))
            })
            .await?;
            note(report, &ws, window, cx, "typing in the palette ranks the results", ok);
            press(window, cx, "enter")?;
            let route = Route::Table(deployments.key.clone());
            let ok = eventually(window, cx, |window, cx| {
                *ws.read(cx).route() == route
                    && ws.read(cx).overlay_kind().is_none()
                    && ws.read(cx).pane_has_focus(window, cx)
            })
            .await?;
            note(report, &ws, window, cx, "enter opens the top result and focus returns to the pane", ok);
        }
        None => {
            say("palette → deployments: SKIP (the cluster has no deployments type)");
            press(window, cx, "escape")?;
        }
    }
    // The table may be showing a store that has only just been asked for.
    eventually(window, cx, |_, cx| table_snapshot(&ws, cx).is_some_and(|s| s.visible_rows > 0)).await?;
    press(window, cx, "j")?;
    let ok = eventually(window, cx, |_, cx| selected_ix(cx) == Some(0)).await?;
    note(report, &ws, window, cx, "single-key shortcuts work again after the palette closed", ok);

    press(window, cx, ":")?;
    let ok = eventually(window, cx, |_, cx| ws.read(cx).overlay_kind() == Some(OverlayKind::Palette)).await?;
    note(report, &ws, window, cx, ": opens the palette", ok);
    type_text(window, cx, &format!("po {needle}"))?;
    let ok = eventually(window, cx, |_, cx| {
        ws.read(cx)
            .palette()
            .and_then(|p| p.read(cx).top_label())
            .is_some_and(|label| label.starts_with("Pod matching") && label.contains(needle))
    })
    .await?;
    note(report, &ws, window, cx, "\"po <name>\" offers the filtered pods table first", ok);
    press(window, cx, "enter")?;
    let ok = eventually(window, cx, |window, cx| {
        *ws.read(cx).route() == pods_route && filtered(cx) && ws.read(cx).pane_has_focus(window, cx)
    })
    .await?;
    note(report, &ws, window, cx, "enter opens pods with the name filter applied", ok);
    press(window, cx, "escape")?;
    press(window, cx, "escape")?;
    let ok = eventually(window, cx, |_, cx| match &deployments {
        Some(deployments) => *ws.read(cx).route() == Route::Table(deployments.key.clone()),
        None => *ws.read(cx).route() == pods_route,
    })
    .await?;
    note(report, &ws, window, cx, "escape twice clears the search, then goes back", ok);

    press(window, cx, "cmd-k")?;
    eventually(window, cx, |_, cx| ws.read(cx).overlay_kind() == Some(OverlayKind::Palette)).await?;
    press(window, cx, "escape")?;
    let ok = eventually(window, cx, |window, cx| {
        ws.read(cx).overlay_kind().is_none() && ws.read(cx).pane_has_focus(window, cx)
    })
    .await?;
    note(report, &ws, window, cx, "escape closes the palette and focus returns to the pane", ok);

    // --- namespace picker ---
    let other = cx
        .update(|cx| session.read(cx).namespace_names(cx))
        .into_iter()
        .filter(|name| {
            name != namespace && name.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
        })
        .max_by_key(|name| name.len());
    press(window, cx, "cmd-shift-n")?;
    let ok = eventually(window, cx, |_, cx| ws.read(cx).overlay_kind() == Some(OverlayKind::Namespaces)).await?;
    note(report, &ws, window, cx, "cmd-shift-n opens the namespace picker", ok);
    let listed = cx.update(|cx| ws.read(cx).namespace_picker().map(|picker| picker.read(cx).namespace_count()));
    say(format!("namespace picker: {} namespaces", listed.unwrap_or_default()));
    match other {
        Some(other) => {
            type_text(window, cx, &other)?;
            press(window, cx, "enter")?;
            let ok = eventually(window, cx, |window, cx| {
                ws.read(cx).overlay_kind().is_none()
                    && session.read(cx).single_selected_namespace().as_ref() == Some(&other)
                    && ws.read(cx).pane_has_focus(window, cx)
            })
            .await?;
            note(report, &ws, window, cx, format!("typing a namespace and enter selects it alone ({other})"), ok);
        }
        None => {
            say("namespace picker selection: SKIP (no second namespace)");
            press(window, cx, "escape")?;
        }
    }
    press(window, cx, "cmd-0")?;
    let ok = eventually(window, cx, |_, cx| session.read(cx).selected_namespaces().is_none()).await?;
    note(report, &ws, window, cx, "cmd-0 selects all namespaces", ok);

    // A namespace the list does not contain (a user who may not list namespaces has no other
    // way to pick theirs) can be typed in full.
    let unlisted: Arc<str> = "selftest-unlisted-ns".into();
    press(window, cx, "cmd-shift-n")?;
    eventually(window, cx, |_, cx| ws.read(cx).overlay_kind() == Some(OverlayKind::Namespaces)).await?;
    type_text(window, cx, &unlisted)?;
    press(window, cx, "enter")?;
    let ok = eventually(window, cx, |_, cx| {
        ws.read(cx).overlay_kind().is_none() && session.read(cx).single_selected_namespace().as_ref() == Some(&unlisted)
    })
    .await?;
    note(report, &ws, window, cx, "a namespace that is not listed can be typed and selected", ok);
    press(window, cx, "cmd-0")?;
    let ok = eventually(window, cx, |_, cx| session.read(cx).selected_namespaces().is_none()).await?;
    note(report, &ws, window, cx, "cmd-0 selects all namespaces again", ok);

    // --- history ---
    let before = cx.update(|cx| ws.read(cx).route().clone());
    press(window, cx, "cmd-shift-o")?;
    let ok = eventually(window, cx, |_, cx| *ws.read(cx).route() == Route::Overview).await?;
    note(report, &ws, window, cx, "cmd-shift-o goes to the overview", ok);
    press(window, cx, "cmd-[")?;
    let ok = eventually(window, cx, |_, cx| *ws.read(cx).route() == before).await?;
    note(report, &ws, window, cx, "cmd-[ goes back", ok);
    press(window, cx, "cmd-]")?;
    let ok = eventually(window, cx, |_, cx| *ws.read(cx).route() == Route::Overview).await?;
    note(report, &ws, window, cx, "cmd-] goes forward", ok);

    // --- sidebar: the overview has no search of its own, so `/` goes to the type list ---
    let sidebar_focused = |window: &Window, cx: &App| ws.read(cx).sidebar().read(cx).search_focused(window, cx);
    press(window, cx, "/")?;
    let ok = eventually(window, cx, |window, cx| sidebar_focused(window, cx)).await?;
    note(report, &ws, window, cx, "/ on the overview focuses the sidebar search", ok);
    press(window, cx, "escape")?;
    let ok = eventually(window, cx, |window, cx| {
        !sidebar_focused(window, cx)
            && ws.read(cx).pane_has_focus(window, cx)
            && *ws.read(cx).route() == Route::Overview
    })
    .await?;
    note(report, &ws, window, cx, "escape in the sidebar returns focus to the pane", ok);
    if let Some(nodes) = cx.update(|cx| session.read(cx).find_type("nodes").cloned()) {
        press(window, cx, "/")?;
        type_text(window, cx, "nodes")?;
        press(window, cx, "enter")?;
        let route = Route::Table(nodes.key.clone());
        let ok = eventually(window, cx, |window, cx| {
            *ws.read(cx).route() == route && ws.read(cx).pane_has_focus(window, cx)
        })
        .await?;
        note(report, &ws, window, cx, "typing a type in the sidebar and enter opens its table", ok);
        press(window, cx, "cmd-shift-o")?;
        eventually(window, cx, |_, cx| *ws.read(cx).route() == Route::Overview).await?;
    }
    Ok(())
}

/// Records a check and, when it failed, what the UI looked like instead.
fn note(
    report: &mut Report,
    workspace: &Entity<Workspace>,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    what: impl Into<String>,
    ok: bool,
) {
    if report.check(what, ok) {
        return;
    }
    let state = in_window(window, cx, |window, cx| {
        let ws = workspace.read(cx);
        let table = table_snapshot(workspace, cx).map(|s| {
            format!(
                "table {{ search {:?}, all columns {}, {} of {} rows, selected {:?}, first {:?}, focus {:?} }}",
                s.search,
                s.search_cells,
                s.visible_rows,
                s.total_rows,
                s.selected,
                s.first_names.first(),
                table_focus(workspace, window, cx)
            )
        });
        format!(
            "route {:?}, overlay {:?}, focus in pane {}, {}{}",
            ws.route(),
            ws.overlay_kind(),
            ws.pane_has_focus(window, cx),
            table.unwrap_or_default(),
            detail_snapshot(workspace, cx).map(|s| format!("{s:?}")).unwrap_or_default()
        )
    });
    say(format!("  state: {}", state.unwrap_or_else(|error| error)));
}
