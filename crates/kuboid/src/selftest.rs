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
//!   * `selftest_resize_column` / `selftest_fit_column` — what dragging and double-clicking a
//!     column's resize handle do.
//! * [`DetailSelfTest`] (detail.rs) — `selftest_snapshot`: the tab shown and what has loaded,
//!   including the Overview tab's page; `selftest_open_related` and `selftest_page_key` follow
//!   a related row and move the page's cursor as a click and a key press do.
//! * [`OverviewSelfTest`] (overview.rs) — `selftest_snapshot`: cards shown / loaded.
//! * `LogsSelfTest` (logs_view.rs) — what a pod's Logs tab shows, and its toolbar; used by
//!   the steps in selftest_logs.rs.
//!
//! The metrics steps (selftest_metrics.rs) read the `metric_*` fields of [`TableSnapshot`] and
//! [`PageSnapshot::metrics`], and need `KUBOID_METRICS_INTERVAL_MS=1000` (they are skipped
//! without it).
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

use gpui::{AnyWindowHandle, App, AppContext as _, AsyncApp, Context, Entity, Keystroke, Modifiers, Window};
use kuboid_core::mock::MockProvider;
use kuboid_core::model::{SortKey, ViewSpec, natural_cmp};
use kuboid_core::types::{ObjectRef, ResourceType, Scope, WatchStatus};

use crate::actions::{Cancel, Disconnect, OpenPalette};
use crate::nav::{ObjectTab, Route};
use crate::selftest_logs;
use crate::selftest_metrics;
use crate::selftest_tabs;
use crate::session_state::{ClusterSession, ReconnectState, SessionEvent};
use crate::sessions::Sessions;
use crate::stores::{ResourceStore, ui_stats};
use crate::table_view::{MAX_COLUMN_WIDTH, MIN_COLUMN_WIDTH, TableViews};
use crate::welcome::Welcome;
use crate::window_shell::WindowShell;
use crate::windows::Windows;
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
    /// How many of those had no cause but new metrics (the view is sorted by usage).
    pub metric_recomputes: u32,
    /// `(name, CPU, Memory)` as shown in the first visible rows (at most 20); empty while the
    /// table has no metric columns. A row without a sample has empty texts.
    pub metric_cells: Vec<(Arc<str>, String, String)>,
    /// Names of the first visible rows (at most 20), in display order.
    pub first_names: Vec<Arc<str>>,
    /// `(view index, name)` of the selected row.
    pub selected: Option<(usize, Arc<str>)>,
    /// The columns as shown, left to right.
    pub columns: Vec<ColumnWidth>,
}

/// One column of the table pane.
#[derive(Clone, Debug)]
pub(crate) struct ColumnWidth {
    pub name: String,
    pub width: f32,
    /// The user set this width (by dragging); it is not fitted to the content.
    pub user: bool,
    /// The least width that shows the header's name and its sort arrow.
    pub header: f32,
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
    /// Sorts by the column with this header, as clicking it does; false when there is none.
    fn selftest_sort_by_column(&mut self, _name: &str, _descending: bool, _cx: &mut Context<Self>) -> bool {
        false
    }
    /// Selects the row at this index of the view, as a click on it does.
    fn selftest_select_row(&mut self, _row_ix: usize, _cx: &mut Context<Self>) -> bool {
        false
    }
    fn selftest_open_first_row(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        false
    }
    /// Gives the column a width as dragging its resize handle does; false when there is no
    /// such column.
    fn selftest_resize_column(&mut self, _name: &str, _width: f32, _cx: &mut Context<Self>) -> bool {
        false
    }
    /// Double-click on the column's resize handle: back to fitting itself.
    fn selftest_fit_column(&mut self, _name: &str, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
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
    /// The Overview tab's page, once built.
    pub page: Option<PageSnapshot>,
}

/// What the object pane's page holds.
#[derive(Clone, Debug)]
pub(crate) struct PageSnapshot {
    /// "builtin:opensearch/opensearchcluster.yaml", "user:mycrd.yaml" or "generic".
    pub source: String,
    /// Badges then stats, as text.
    pub header: Vec<String>,
    /// Section id, kind of body, rows.
    pub sections: Vec<(String, &'static str, usize)>,
    /// Related section id, state, total, ready.
    pub related: Vec<(String, &'static str, usize, Option<usize>)>,
    pub diagnostics: usize,
    /// The page's metrics sections, in page order.
    pub metrics: Vec<MetricsSnapshot>,
    /// Stores held for the page's related resources.
    pub stores: usize,
}

/// A metrics section of a page, as drawn.
#[derive(Clone, Debug)]
pub(crate) struct MetricsSnapshot {
    /// The section's id.
    pub section: String,
    /// `ready`, `stale`, `loading`, `empty`, `forbidden`, `unsupported`, `error` or `problem`.
    pub phase: &'static str,
    /// The muted line the section shows, if it shows one.
    pub note: Option<String>,
    /// What the section asks the engine to poll, as `MetricsDemand::label` prints it.
    pub demands: Vec<String>,
    /// The pane holds an unpaused lease for the section.
    pub polled: bool,
    pub total: MetricsLineSnapshot,
    pub lines: Vec<MetricsLineSnapshot>,
}

#[derive(Clone, Debug)]
pub(crate) struct MetricsLineSnapshot {
    pub label: String,
    /// `(CPU nanocores, memory bytes)`; `None` while nothing reports.
    pub usage: Option<(u64, u64)>,
    /// `(members with a sample, members)`.
    pub reporting: (usize, usize),
    /// Samples in the line's history.
    pub history: usize,
}

pub(crate) trait DetailSelfTest: Sized + 'static {
    fn selftest_snapshot(&self, _cx: &App) -> Option<DetailSnapshot> {
        None
    }

    /// Follows the `index`-th item of the related section `section`, as a click would.
    fn selftest_open_related(&mut self, _section: &str, _index: usize, _cx: &mut Context<Self>) -> bool {
        false
    }

    /// `j`, `k` or `enter` on the Overview tab; true when the key did something.
    fn selftest_page_key(&mut self, _key: &str, _cx: &mut Context<Self>) -> bool {
        false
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

pub(crate) fn say(line: impl AsRef<str>) {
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
pub fn run(window: AnyWindowHandle, cx: &mut App) {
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
pub(crate) struct Report {
    checks: usize,
    failures: Vec<String>,
}

impl Report {
    pub(crate) fn check(&mut self, what: impl Into<String>, ok: bool) -> bool {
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

pub(crate) async fn sleep(cx: &mut AsyncApp, duration: Duration) {
    cx.background_executor().timer(duration).await;
}

/// Polls `probe` on the UI thread until it yields a value or the step times out.
pub(crate) async fn wait_for<T>(
    cx: &mut AsyncApp,
    what: &str,
    mut probe: impl FnMut(&mut App) -> Option<T>,
) -> Result<T, String> {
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
pub(crate) fn in_window<R>(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    f: impl FnOnce(&mut Window, &mut App) -> R,
) -> Result<R, String> {
    cx.update_window(window, |_, window, cx| f(window, cx)).map_err(|error| format!("window is gone: {error}"))
}

/// Polls `probe` (with the window drawn up to date) until it holds or [`CHECK_TIMEOUT`] passes.
pub(crate) async fn eventually(
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    probe: impl FnMut(&mut Window, &mut App) -> bool,
) -> Result<bool, String> {
    eventually_within(CHECK_TIMEOUT, window, cx, probe).await
}

/// [`eventually`] for what takes longer than a check usually may: a stream's grace period, a
/// log's history.
pub(crate) async fn eventually_within(
    timeout: Duration,
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
    mut probe: impl FnMut(&mut Window, &mut App) -> bool,
) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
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
pub(crate) fn press(window: AnyWindowHandle, cx: &mut AsyncApp, keys: &'static str) -> Result<(), String> {
    let stroke = Keystroke::parse(keys).map_err(|error| format!("bad keystroke {keys:?}: {error}"))?;
    in_window(window, cx, move |window, cx| {
        window.dispatch_keystroke(stroke, cx);
    })
}

/// Types `text` one key at a time.
pub(crate) fn type_text(window: AnyWindowHandle, cx: &mut AsyncApp, text: &str) -> Result<(), String> {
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
pub(crate) fn settle(window: AnyWindowHandle, cx: &mut AsyncApp) -> Result<(), String> {
    press(window, cx, "f19")
}

fn ms(duration: Duration) -> String {
    format!("{:.2} ms", duration.as_secs_f64() * 1000.)
}

pub(crate) fn table_snapshot(workspace: &Entity<Workspace>, cx: &App) -> Option<TableSnapshot> {
    workspace.read(cx).table_pane().and_then(|table| table.read(cx).selftest_snapshot(cx))
}

pub(crate) fn table_focus(workspace: &Entity<Workspace>, window: &Window, cx: &App) -> PaneFocus {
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

pub(crate) fn detail_snapshot(workspace: &Entity<Workspace>, cx: &App) -> Option<DetailSnapshot> {
    workspace.read(cx).detail_pane().and_then(|detail| detail.read(cx).selftest_snapshot(cx))
}

/// The shell of `window`.
fn shell_of(window: AnyWindowHandle, cx: &App) -> Option<Entity<WindowShell>> {
    Windows::shells(cx).into_iter().find(|(handle, _)| *handle == window).map(|(_, shell)| shell)
}

/// The workspace the window's active tab shows, if it is connected.
pub(crate) fn workspace_of(shell: &Entity<WindowShell>, cx: &App) -> Option<Entity<Workspace>> {
    shell.read(cx).active_tab().and_then(|tab| tab.read(cx).workspace().cloned())
}

/// The cluster picker the window's active tab shows, if it is not connected.
pub(crate) fn welcome_of(shell: &Entity<WindowShell>, cx: &App) -> Option<Entity<Welcome>> {
    shell.read(cx).active_tab().and_then(|tab| tab.read(cx).welcome().cloned())
}

async fn script(window: AnyWindowHandle, cx: &mut AsyncApp, report: &mut Report) -> Result<(), String> {
    let started = Instant::now();
    let demo = std::env::var("KUBOID_DEMO").unwrap_or_default();
    if demo.is_empty() {
        return Err("KUBOID_SELFTEST requires KUBOID_DEMO=<demo cluster id>".into());
    }
    // Operations per second the demo cluster performs on its own.
    let churn = MockProvider::config_for(&demo).map_or(0., |config| config.churn_per_second);
    let app = cx.update(|cx| shell_of(window, cx)).ok_or("the window has no shell")?;

    // 1. Connect and discover.
    let workspace: Entity<Workspace> = wait_for(cx, "the demo cluster to connect", |cx| {
        match welcome_of(&app, cx).and_then(|welcome| welcome.read(cx).connect_error()) {
            Some(error) => Some(Err(format!("could not connect: {error}"))),
            None => workspace_of(&app, cx).map(Ok),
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
                        ObjectTab::Overview | ObjectTab::Logs => true,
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

    // 5a. The namespace selection is global, and the columns size themselves.
    namespace_follows(window, &workspace, &session, &pods, &namespace, cx, report).await?;
    column_widths(window, &workspace, &session, &pods, &needle, cx, report).await?;
    common_pages(&workspace, &session, cx, report).await?;

    // 5b. Detail pages: an object with a page of its own and the resources linked to it.
    detail_pages(&demo, &workspace, &session, cx, report).await?;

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

    // Nothing of the old session may outlive the reconnect below.
    drop((handle, store));

    // 9b. A cell wider than any column may be, and a reconnect (which replaces every store).
    long_cells_hit_the_cap(window, &workspace, &session, cx, report).await?;
    reconnect_keeps_namespaces(window, &workspace, &session, &pods, &namespace, cx, report).await?;

    // 10. Tabs and windows. A step that cannot go on fails the run, but the rest still runs.
    let outcome =
        selftest_tabs::tabs(&demo, window, &app, &workspace, &session, &pods, &needle, &namespace, cx, report).await;
    if let Err(error) = outcome {
        report.check(format!("the tab steps ran to the end ({error})"), false);
    }
    selftest_tabs::tidy_up(window, &app, &workspace, cx, report).await?;

    // 10b. A pod's Logs tab, alone and together with tabs and windows. As above: a step that
    // cannot go on fails the run, and the rest still runs.
    let outcome = selftest_logs::logs(&demo, window, &app, &workspace, &session, &pods, cx, report).await;
    if let Err(error) = outcome {
        report.check(format!("the Logs steps ran to the end ({error})"), false);
    }
    selftest_tabs::tidy_up(window, &app, &workspace, cx, report).await?;

    // 10c. Resource metrics: the table columns, the page sections, the quiet states, and no
    // polling for a tab in the background (the steps in selftest_metrics.rs). As above.
    let outcome = selftest_metrics::metrics(&demo, window, &app, &workspace, &session, &pods, cx, report).await;
    if let Err(error) = outcome {
        report.check(format!("the metrics steps ran to the end ({error})"), false);
    }
    selftest_tabs::tidy_up(window, &app, &workspace, cx, report).await?;

    // 11. Back on the welcome screen: what `enter` connects to is what is on screen. With the
    // last tab disconnected, the session closes.
    let engine = cx.update(|cx| session.read(cx).session().clone());
    drop((session, workspace));
    welcome_screen(window, &app, cx, report).await?;
    let ok = eventually(window, cx, |_, cx| Sessions::live_count(cx) == 0 && engine.is_closed()).await?;
    report.check("with its last tab disconnected the session is closed and none is left", ok);

    say(format!("finished in {}", ms(started.elapsed())));
    Ok(())
}

/// Disconnects and checks the cluster picker: a search that matches nothing leaves nothing
/// selected, so `enter` cannot connect to a cluster that is not listed.
async fn welcome_screen(
    window: AnyWindowHandle,
    app: &Entity<WindowShell>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    settle(window, cx)?;
    let tab = cx.update(|cx| app.read(cx).tab_ids().first().copied()).ok_or("the window has no tab")?;
    let remembered = cx.update(|cx| TableViews::remembers(tab, cx));
    in_window(window, cx, |window, cx| window.dispatch_action(Box::new(Disconnect), cx))?;
    let welcome = wait_for(cx, "the welcome screen after disconnecting", |cx| {
        welcome_of(app, cx).filter(|welcome| welcome.read(cx).selftest_selected().is_some())
    })
    .await?;
    // The table pane is released after the tab forgot its views, and saves once more as it
    // goes: nothing of that may be left for the next cluster this tab shows.
    settle(window, cx)?;
    let forgotten = cx.update(|cx| !TableViews::remembers(tab, cx));
    report.check("a tab that left its cluster keeps none of its tables' view state", remembered && forgotten);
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
        workspace_of(app, cx).is_none() && welcome_of(app, cx).is_some_and(|w| w.read(cx).selftest_idle())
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

/// Waits (up to [`CHECK_TIMEOUT`]) for the table of `ty` to be on screen showing exactly the
/// rows the engine computes for the session's namespace selection. `None` when it never does.
pub(crate) async fn table_agrees(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    ty: &ResourceType,
    store: &Entity<ResourceStore>,
    cx: &mut AsyncApp,
) -> Result<Option<TableSnapshot>, String> {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    loop {
        settle(window, cx)?;
        let found = cx.update(|cx| {
            if *workspace.read(cx).route() != Route::Table(ty.key.clone())
                || !matches!(store.read(cx).status(), WatchStatus::Live)
            {
                return None;
            }
            let snapshot = table_snapshot(workspace, cx)?;
            let namespaces = if ty.namespaced { session.read(cx).selected_namespaces().cloned() } else { None };
            (snapshot.visible_rows == engine_count(store, &snapshot.search, namespaces, cx)).then_some(snapshot)
        });
        if found.is_some() || Instant::now() >= deadline {
            return Ok(found);
        }
        sleep(cx, POLL).await;
    }
}

/// The namespace selection belongs to the cluster, not to a pane: it is still in effect on
/// another table, inside an object, on the overview and after going back, and it does not
/// narrow a cluster-scoped table. Starts and ends on the pods table with `namespace` selected.
async fn namespace_follows(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    namespace: &Arc<str>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let expected = HashSet::from([namespace.clone()]);
    let holds = |cx: &App| session.read(cx).selected_namespaces().is_some_and(|selected| **selected == expected);
    let find = |name: &'static str, cx: &mut AsyncApp| {
        cx.update(|cx| session.read(cx).find_type(name).cloned()).ok_or(format!("discovery did not report {name}"))
    };
    let (deployments, nodes) = (find("deploy", cx)?, find("no", cx)?);
    let acquire = |ty: &ResourceType, cx: &mut AsyncApp| {
        cx.update(|cx| session.update(cx, |s, cx| s.acquire(ty, Scope::All, cx)))
    };
    let (pod_handle, deployment_handle, node_handle) =
        (acquire(pods, cx), acquire(&deployments, cx), acquire(&nodes, cx));
    let before = table_agrees(window, workspace, session, pods, pod_handle.store(), cx).await?;
    let Some(before) = before else { return Err("the pods table does not show the namespace selection".into()) };

    // Another table.
    cx.update(|cx| nav.navigate(Route::Table(deployments.key.clone()), cx));
    let shown = table_agrees(window, workspace, session, &deployments, deployment_handle.store(), cx).await?;
    let (visible, total) = shown.as_ref().map_or((0, 0), |s| (s.visible_rows, s.total_rows));
    say(format!("namespace {namespace} on the deployments table: {visible} of {total} rows"));
    report.check(
        "the namespace selection follows to another table (as the engine computes for it)",
        shown.is_some() && visible > 0 && visible < total && cx.update(|cx| holds(cx)),
    );

    // Into an object of that table and back.
    let table = cx.update(|cx| workspace.read(cx).table_pane().cloned()).ok_or("the deployments table disappeared")?;
    let opened =
        in_window(window, cx, |window, cx| table.update(cx, |table, cx| table.selftest_open_first_row(window, cx)))?;
    drop(table);
    if report.check("a row of the filtered table opens", opened) {
        let object = wait_for(cx, "the deployment's object pane", |cx| match workspace.read(cx).route() {
            Route::Object { r, .. } => Some(r.clone()),
            _ => None,
        })
        .await?;
        report.check(
            "the namespace selection is unchanged inside an object, which is one of the selected namespace",
            cx.update(|cx| holds(cx)) && object.namespace.as_ref() == Some(namespace),
        );
        cx.update(|cx| nav.back(cx));
    }
    let again = table_agrees(window, workspace, session, &deployments, deployment_handle.store(), cx).await?;
    report.check(
        "back from the object, the table is filtered as before",
        again.is_some_and(|s| s.visible_rows > 0 && s.visible_rows < s.total_rows) && cx.update(|cx| holds(cx)),
    );

    // The overview.
    cx.update(|cx| nav.navigate(Route::Overview, cx));
    wait_for(cx, "the overview", |cx| (*workspace.read(cx).route() == Route::Overview).then_some(())).await?;
    settle(window, cx)?;
    report.check(
        "the namespace selection is in effect on the overview",
        cx.update(|cx| holds(cx) && *session.read(cx).namespace_summary() == **namespace),
    );

    // A cluster-scoped table has no namespaces to narrow.
    cx.update(|cx| nav.navigate(Route::Table(nodes.key.clone()), cx));
    let shown = table_agrees(window, workspace, session, &nodes, node_handle.store(), cx).await?;
    report.check(
        "a cluster-scoped table (nodes) shows every row whatever the selection",
        shown.is_some_and(|s| s.visible_rows == s.total_rows && s.total_rows > 0) && cx.update(|cx| holds(cx)),
    );

    // Back to where the step began: nodes, overview, deployments, pods.
    for _ in 0..3 {
        cx.update(|cx| nav.back(cx));
    }
    let after = table_agrees(window, workspace, session, pods, pod_handle.store(), cx).await?;
    report.check(
        "back on the first table the selection is still the same",
        after.is_some_and(|s| {
            s.visible_rows > 0 && s.visible_rows < s.total_rows && s.total_rows >= before.visible_rows
        }) && cx.update(|cx| holds(cx)),
    );
    wait_for(cx, "the pods table", |cx| (*workspace.read(cx).route() == Route::Table(pods.key.clone())).then_some(()))
        .await?;
    Ok(())
}

/// Columns size themselves to their widest cell, within bounds; a width the user set is kept
/// until they hand the column back. Starts and ends on the pods table.
async fn column_widths(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    needle: &str,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let pods_route = Route::Table(pods.key.clone());
    let columns = |cx: &App| table_snapshot(workspace, cx).map(|s| s.columns).unwrap_or_default();
    let width_of = |name: &str, cx: &App| columns(cx).into_iter().find(|column| column.name == name);
    // Fitted at least once: every header knows what it needs.
    let fitted = eventually(window, cx, |_, cx| {
        let columns = columns(cx);
        !columns.is_empty() && columns.iter().all(|column| column.header > 0.)
    })
    .await?;
    let shown = cx.update(|cx| columns(cx));
    say(format!(
        "pod columns: {}",
        shown.iter().map(|c| format!("{} {:.0}", c.name, c.width)).collect::<Vec<_>>().join(", ")
    ));
    report.check("the pod table's columns have been fitted", fitted);
    report.check(
        format!("every automatic width is within {MIN_COLUMN_WIDTH}..={MAX_COLUMN_WIDTH} px"),
        shown.iter().all(|c| c.user || (MIN_COLUMN_WIDTH..=MAX_COLUMN_WIDTH).contains(&c.width)),
    );
    let cramped: Vec<&str> =
        shown.iter().filter(|c| !c.user && c.width + 0.5 < c.header.min(MAX_COLUMN_WIDTH)).map(|c| &*c.name).collect();
    report.check(
        format!("every column is at least as wide as its header needs (too narrow: {cramped:?})"),
        cramped.is_empty(),
    );
    let (name, ready) = (shown.iter().find(|c| c.name == "Name"), shown.iter().find(|c| c.name == "Ready"));
    report.check(
        "the Name column is wider than the Ready column",
        matches!((name, ready), (Some(name), Some(ready)) if name.width > ready.width),
    );

    let table = cx.update(|cx| workspace.read(cx).table_pane().cloned()).ok_or("the pods table disappeared")?;
    // A search narrows the rows; the columns never get wider for it, and come back when it is cleared.
    let full = name.map_or(0., |c| c.width);
    in_window(window, cx, |window, cx| table.update(cx, |table, cx| table.selftest_set_search(needle, window, cx)))?;
    sleep(cx, Duration::from_millis(500)).await;
    settle(window, cx)?;
    let searching = cx.update(|cx| width_of("Name", cx)).map_or(0., |c| c.width);
    in_window(window, cx, |window, cx| table.update(cx, |table, cx| table.selftest_set_search("", window, cx)))?;
    let restored = eventually(window, cx, |_, cx| width_of("Name", cx).is_some_and(|c| c.width >= searching)).await?;
    let cleared = cx.update(|cx| width_of("Name", cx)).map_or(0., |c| c.width);
    say(format!("Name column: {full:.0} px, {searching:.0} px while searching {needle:?}, {cleared:.0} px after"));
    report.check(
        "a search does not widen the Name column, and clearing it fits the whole table again",
        restored && searching <= full + 0.5 && (MIN_COLUMN_WIDTH..=MAX_COLUMN_WIDTH).contains(&cleared),
    );

    // A width set by dragging is the user's: it survives a re-fit and leaving the pane.
    let dragged = (full + 37.).min(MAX_COLUMN_WIDTH + 100.);
    let resized = cx.update(|cx| table.update(cx, |table, cx| table.selftest_resize_column("Name", dragged, cx)));
    drop(table);
    report.check("a column can be resized", resized);
    let deployments = cx.update(|cx| session.read(cx).find_type("deploy").cloned()).ok_or("no deployments type")?;
    cx.update(|cx| nav.navigate(Route::Table(deployments.key.clone()), cx));
    wait_for(cx, "the deployments table", |cx| {
        (*workspace.read(cx).route() == Route::Table(deployments.key.clone())).then_some(())
    })
    .await?;
    cx.update(|cx| nav.back(cx));
    wait_for(cx, "the pods table again", |cx| {
        (*workspace.read(cx).route() == pods_route)
            .then(|| table_snapshot(workspace, cx))
            .flatten()
            .filter(|s| s.visible_rows > 0)
    })
    .await?;
    // Long enough for the fit that follows new rows.
    sleep(cx, Duration::from_millis(600)).await;
    settle(window, cx)?;
    let kept = cx.update(|cx| width_of("Name", cx));
    report.check(
        format!("a user-resized column keeps its width ({dragged:.0} px) across a re-fit and leaving the pane"),
        kept.as_ref().is_some_and(|c| c.user && (c.width - dragged).abs() < 0.5),
    );
    // Double-click on the handle: back to automatic.
    let table = cx.update(|cx| workspace.read(cx).table_pane().cloned()).ok_or("the pods table disappeared")?;
    let fit = in_window(window, cx, |window, cx| {
        table.update(cx, |table, cx| table.selftest_fit_column("Name", window, cx))
    })?;
    drop(table);
    settle(window, cx)?;
    let auto = cx.update(|cx| width_of("Name", cx));
    report.check(
        "fitting the column hands it back to automatic sizing",
        fit && auto.as_ref().is_some_and(|c| !c.user && c.width <= MAX_COLUMN_WIDTH && c.width + 0.5 >= c.header),
    );
    Ok(())
}

/// A cell far wider than a column may be (a scheduler message of a few hundred characters)
/// stops its column at the cap. Starts on any table and ends on the events table.
async fn long_cells_hit_the_cap(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let Some(events) = cx.update(|cx| session.read(cx).find_type("ev").cloned()) else {
        say("SKIP: column cap (this cluster serves no events)");
        return Ok(());
    };
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(&events, Scope::All, cx)));
    cx.update(|cx| nav.navigate(Route::Table(events.key.clone()), cx));
    let shown = table_agrees(window, workspace, session, &events, handle.store(), cx).await?;
    if shown.is_none_or(|s| s.visible_rows == 0) {
        say("SKIP: column cap (the events table shows no rows)");
        return Ok(());
    }
    // The longest text of each column, as the store holds it.
    let longest: Vec<(String, usize)> = cx.update(|cx| {
        let model = handle.store().read(cx).model();
        let columns = model.columns();
        columns
            .iter()
            .enumerate()
            .map(|(at, column)| {
                let chars = model.rows().iter().filter_map(|row| match row.cells.get(at) {
                    Some(kuboid_core::types::Cell::Text(text)) => Some(text.chars().count()),
                    _ => None,
                });
                (column.name.to_string(), chars.max().unwrap_or(0))
            })
            .collect()
    });
    // 200 characters cannot fit in the cap in any font the table uses.
    let Some((name, chars)) = longest.into_iter().filter(|(_, chars)| *chars >= 200).max_by_key(|(_, chars)| *chars)
    else {
        say("SKIP: column cap (no event of this cluster has a long message)");
        return Ok(());
    };
    let capped = eventually(window, cx, |_, cx| {
        table_snapshot(workspace, cx)
            .and_then(|s| s.columns.into_iter().find(|column| column.name == name))
            .is_some_and(|column| !column.user && (column.width - MAX_COLUMN_WIDTH).abs() < 0.5)
    })
    .await?;
    let widths = cx.update(|cx| table_snapshot(workspace, cx).map(|s| s.columns).unwrap_or_default());
    say(format!(
        "event columns: {}",
        widths.iter().map(|c| format!("{} {:.0}", c.name, c.width)).collect::<Vec<_>>().join(", ")
    ));
    report.check(
        format!("the {name} column ({chars} characters at its longest) stops at the {MAX_COLUMN_WIDTH} px cap"),
        capped,
    );
    report.check(
        "no automatic column of the events table exceeds the cap",
        widths.iter().all(|c| c.user || c.width <= MAX_COLUMN_WIDTH),
    );
    Ok(())
}

/// A reconnect replaces the session and every store. The namespace selection carries over,
/// including a namespace the user typed in that the cluster does not list, and the rebuilt
/// table is filtered by it. Ends on the pods table with all namespaces.
async fn reconnect_keeps_namespaces(
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    pods: &ResourceType,
    namespace: &Arc<str>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let typed: Arc<str> = "selftest-not-created-yet".into();
    let selection = HashSet::from([namespace.clone(), typed.clone()]);
    cx.update(|cx| session.update(cx, |s, cx| s.set_selected_namespaces(Some(selection.clone()), cx)));
    cx.update(|cx| nav.navigate(Route::Table(pods.key.clone()), cx));
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(pods, Scope::All, cx)));
    let before = table_agrees(window, workspace, session, pods, handle.store(), cx).await?;
    drop(handle);
    let before = before.map_or(0, |s| s.visible_rows);

    let replaced = std::rc::Rc::new(std::cell::Cell::new(false));
    let subscription = cx.update(|cx| {
        let replaced = replaced.clone();
        cx.subscribe(session, move |_, event: &SessionEvent, _| {
            if matches!(event, SessionEvent::Replaced) {
                replaced.set(true);
            }
        })
    });
    let started = Instant::now();
    cx.update(|cx| session.update(cx, |s, cx| s.reconnect(cx)));
    wait_for(cx, "the reconnect to replace the session", |cx| match session.read(cx).reconnect_state() {
        ReconnectState::Failed(error) => Some(Err(format!("the reconnect failed: {error}"))),
        _ => replaced.get().then_some(Ok(())),
    })
    .await??;
    drop(subscription);
    // The new session's namespace list has loaded: restored names have been checked against it.
    wait_for(cx, "the namespace list of the new session", |cx| {
        let loaded = session.read(cx).namespaces_store().is_some_and(|handle| handle.read(cx).model().has_loaded());
        loaded.then_some(())
    })
    .await?;
    settle(window, cx)?;
    say(format!("reconnected in {}", ms(started.elapsed())));
    let kept = cx.update(|cx| session.read(cx).selected_namespaces().map(|selected| (**selected).clone()));
    report.check(
        "the namespace selection survives a reconnect, a typed-in namespace included",
        kept.as_ref() == Some(&selection),
    );
    // The pane was rebuilt on the same route, on the new session's store.
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(pods, Scope::All, cx)));
    let after = table_agrees(window, workspace, session, pods, handle.store(), cx).await?;
    let (visible, total) = after.as_ref().map_or((0, 0), |s| (s.visible_rows, s.total_rows));
    say(format!("after the reconnect: {visible} of {total} pods visible ({before} before)"));
    report.check(
        "after the reconnect the rebuilt table is filtered by the same selection",
        after.is_some() && visible > 0 && visible < total,
    );
    drop(handle);
    cx.update(|cx| session.update(cx, |s, cx| s.set_selected_namespaces(None, cx)));
    Ok(())
}

/// Opens `r` and waits for its page, built from the definition `source`.
async fn open_page(
    workspace: &Entity<Workspace>,
    r: &ObjectRef,
    source: &str,
    cx: &mut AsyncApp,
) -> Result<PageSnapshot, String> {
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    cx.update(|cx| nav.navigate(Route::Object { r: r.clone(), tab: ObjectTab::Overview }, cx));
    wait_for(cx, &format!("the page of {}", r.url_path()), |cx| {
        matches!(workspace.read(cx).route(), Route::Object { r: shown, .. } if shown == r).then_some(())?;
        detail_snapshot(workspace, cx)?.page.filter(|page| page.source.ends_with(source))
    })
    .await
}

/// Polls the page on screen until `probe` holds or [`CHECK_TIMEOUT`] passes; the last page seen.
async fn page_where(
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
    mut probe: impl FnMut(&PageSnapshot, &App) -> bool,
) -> (Option<PageSnapshot>, bool) {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    loop {
        let (page, ok) = cx.update(|cx| {
            let page = detail_snapshot(workspace, cx).and_then(|snapshot| snapshot.page);
            let ok = page.as_ref().is_some_and(|page| probe(page, cx));
            (page, ok)
        });
        if ok || Instant::now() >= deadline {
            return (page, ok);
        }
        sleep(cx, POLL).await;
    }
}

/// `(state, total, ready)` of the related section `id`.
fn related_of(page: &PageSnapshot, id: &str) -> Option<(&'static str, usize, Option<usize>)> {
    page.related.iter().find(|(section, ..)| section == id).map(|(_, state, total, ready)| (*state, *total, *ready))
}

fn section_of(page: &PageSnapshot, id: &str) -> Option<(&'static str, usize)> {
    page.sections.iter().find(|(section, ..)| section == id).map(|(_, kind, rows)| (*kind, *rows))
}

/// Follows the first pod of the page's `pods` section to the Pod page and comes back.
async fn follow_first_pod(
    what: &str,
    owner: &ObjectRef,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let detail = cx.update(|cx| workspace.read(cx).detail_pane().cloned()).ok_or("the object pane disappeared")?;
    let followed = cx.update(|cx| detail.update(cx, |detail, cx| detail.selftest_open_related("pods", 0, cx)));
    drop(detail);
    if !report.check(format!("{what}: clicking a related pod is possible"), followed) {
        return Ok(());
    }
    let (pod, page) = wait_for(cx, "the page of the related pod", |cx| {
        let Route::Object { r: shown, .. } = workspace.read(cx).route() else { return None };
        let shown = (&*shown.ty.plural == "pods").then(|| shown.clone())?;
        let page = detail_snapshot(workspace, cx)?.page.filter(|page| page.source.ends_with("pod.yaml"))?;
        Some((shown, page))
    })
    .await?;
    report.check(
        format!("{what}: clicking a related pod opens that pod's page ({})", pod.name),
        pod.namespace == owner.namespace
            && pod.name.starts_with(&format!("{}-", owner.name))
            && section_of(&page, "containers").is_some_and(|(kind, rows)| kind == "table" && rows >= 1),
    );
    cx.update(|cx| nav.back(cx));
    let returned = wait_for(cx, "back to return from the pod", |cx| {
        matches!(workspace.read(cx).route(), Route::Object { r: shown, .. } if shown == owner).then_some(())
    })
    .await;
    report.check(format!("{what}: back returns from the pod"), returned.is_ok());
    returned
}

/// The pages of the common kinds, on the demo's `api-gateway` in `default`: a Deployment with
/// its ReplicaSets, pods and the Service that selects them, a Pod reached by clicking through,
/// and the Service with the same pods. The pod counts are the engine's own (the namespace
/// selection, which is some other namespace here, does not apply to an object's page).
async fn common_pages(
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    const NAMESPACE: &str = "default";
    const APP: &str = "api-gateway";
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let origin = cx.update(|cx| workspace.read(cx).route().clone());
    let find = |name: &'static str, cx: &mut AsyncApp| {
        cx.update(|cx| session.read(cx).find_type(name).cloned()).ok_or(format!("discovery did not report {name}"))
    };
    let (pods, deployments, services) = (find("po", cx)?, find("deploy", cx)?, find("svc", cx)?);
    let handle = cx.update(|cx| session.update(cx, |s, cx| s.acquire(&pods, Scope::All, cx)));
    let pod_store = handle.store().clone();
    // What the mock runs for the app: the pods of the Deployment, by name.
    let app_pods = |cx: &App| {
        let rows = pod_store.read(cx).model().rows();
        let prefix = format!("{APP}-");
        rows.iter().filter(|row| row.namespace.as_deref() == Some(NAMESPACE) && row.name.starts_with(&prefix)).count()
    };
    let object =
        |ty: &ResourceType| ObjectRef { ty: ty.key.clone(), namespace: Some(NAMESPACE.into()), name: APP.into() };
    let lists_the_pods = |page: &PageSnapshot, cx: &App| {
        related_of(page, "pods").is_some_and(|(state, total, _)| state == "ready" && total > 0 && total == app_pods(cx))
    };

    // Deployment.
    let deployment = object(&deployments);
    let opened = Instant::now();
    open_page(workspace, &deployment, "workloads/deployment.yaml", cx).await?;
    let (page, ok) = page_where(workspace, cx, |page, cx| {
        lists_the_pods(page, cx) && related_of(page, "services").is_some_and(|(state, ..)| state == "ready")
    })
    .await;
    let page = page.ok_or("the Deployment page disappeared")?;
    say(format!(
        "detail page of {}: {} after {}; header {:?}; related {:?}; {} stores",
        deployment.url_path(),
        page.source,
        ms(opened.elapsed()),
        page.header,
        page.related,
        page.stores
    ));
    report.check(
        format!(
            "the Deployment page lists the deployment's pods, as many as the engine holds ({})",
            cx.update(|cx| app_pods(cx))
        ),
        ok && page.source == "builtin:workloads/deployment.yaml",
    );
    report.check(
        "the Deployment page has its rollout, ReplicaSets, pod template and containers",
        section_of(&page, "rollout").is_some_and(|(kind, rows)| kind == "progress" && rows >= 1)
            && related_of(&page, "replicasets").is_some_and(|(state, total, _)| state == "ready" && total >= 1)
            && section_of(&page, "containers").is_some_and(|(kind, rows)| kind == "table" && rows >= 1),
    );
    report.check(
        "the Deployment page shows the one Service whose selector matches its pods",
        matches!(related_of(&page, "services"), Some(("ready", 1, _))),
    );
    report.check(
        format!("the Deployment page reports no problems ({} stores)", page.stores),
        page.diagnostics == 0 && (1..=24).contains(&page.stores),
    );
    follow_first_pod("Deployment", &deployment, workspace, cx, report).await?;
    cx.update(|cx| nav.back(cx));
    wait_for(cx, "back to return from the Deployment", |cx| (*workspace.read(cx).route() == origin).then_some(()))
        .await?;

    // Service.
    let service = object(&services);
    open_page(workspace, &service, "networking/service.yaml", cx).await?;
    let (page, ok) = page_where(workspace, cx, lists_the_pods).await;
    let page = page.ok_or("the Service page disappeared")?;
    say(format!(
        "detail page of {}: {}; header {:?}; related {:?}",
        service.url_path(),
        page.source,
        page.header,
        page.related
    ));
    report.check(
        "the Service page lists the pods its selector matches, as many as the engine holds",
        ok && page.source == "builtin:networking/service.yaml",
    );
    report.check(
        "the Service page has its ports table and reports no problems",
        section_of(&page, "ports").is_some_and(|(kind, rows)| kind == "table" && rows >= 1) && page.diagnostics == 0,
    );
    follow_first_pod("Service", &service, workspace, cx, report).await?;
    cx.update(|cx| nav.back(cx));
    wait_for(cx, "back to return from the Service", |cx| (*workspace.read(cx).route() == origin).then_some(())).await?;
    drop(handle);
    Ok(())
}

/// The detail page of one of the demo's OpenSearch clusters: the built-in definition is used,
/// the resources linked to the cluster are found (by label and by owner, whatever the
/// namespace filter says), a related row leads to that object's own page, and `back` returns.
async fn detail_pages(
    demo: &str,
    workspace: &Entity<Workspace>,
    session: &Entity<ClusterSession>,
    cx: &mut AsyncApp,
    report: &mut Report,
) -> Result<(), String> {
    let cluster = MockProvider::config_for(demo).and_then(|config| config.opensearch_cluster(1));
    let ty =
        cx.update(|cx| session.read(cx).types().iter().find(|ty| &*ty.key.plural == "opensearchclusters").cloned());
    let (Some((namespace, name)), Some(ty)) = (cluster, ty) else {
        say("SKIP: detail pages (this demo cluster has no OpenSearch clusters)");
        return Ok(());
    };
    let nav = cx.update(|cx| workspace.read(cx).navigator().clone());
    let origin = cx.update(|cx| workspace.read(cx).route().clone());
    let r = ObjectRef { ty: ty.key.clone(), namespace: Some(namespace.as_str().into()), name: name.into() };
    let opened = Instant::now();
    cx.update(|cx| nav.navigate(Route::Object { r: r.clone(), tab: ObjectTab::Overview }, cx));
    let page = wait_for(cx, "the OpenSearch cluster's page and its related resources", |cx| {
        matches!(workspace.read(cx).route(), Route::Object { r: shown, .. } if *shown == r).then_some(())?;
        detail_snapshot(workspace, cx)?.page.filter(|page| {
            page.source.ends_with("opensearchcluster.yaml")
                && !page.related.is_empty()
                && page.related.iter().all(|(_, state, ..)| *state != "loading")
        })
    })
    .await?;
    say(format!(
        "detail page of {}: {} after {}; header {:?}; related {:?}; {} stores",
        r.url_path(),
        page.source,
        ms(opened.elapsed()),
        page.header,
        page.related,
        page.stores
    ));
    let related = |id: &str| page.related.iter().find(|(section, ..)| section == id).cloned();
    report.check(
        "an OpenSearch cluster gets the built-in OpenSearch page",
        page.source == "builtin:opensearch/opensearchcluster.yaml",
    );
    report.check(
        "the page finds the cluster's six pods by label and knows how many are ready",
        matches!(related("pods"), Some((_, "ready", 6, Some(_)))),
    );
    report.check(
        "the page finds the cluster's two StatefulSets by owner",
        matches!(related("statefulsets"), Some((_, "ready", 2, _))),
    );
    report.check(
        "the page finds the cluster's six volume claims by label",
        matches!(related("pvcs"), Some((_, "ready", 6, _))),
    );
    report.check(
        "the page has a node pools table with a row per pool",
        page.sections.iter().any(|(id, kind, rows)| id == "node-pools" && *kind == "table" && *rows == 2),
    );
    report.check(
        format!("the page reports no problems and stays within its watch budget ({} stores)", page.stores),
        page.diagnostics == 0 && (1..=24).contains(&page.stores),
    );

    let detail = cx.update(|cx| workspace.read(cx).detail_pane().cloned()).ok_or("the object pane disappeared")?;
    let moved = cx.update(|cx| detail.update(cx, |detail, cx| detail.selftest_page_key("j", cx)));
    report.check("j puts a cursor on the page", moved);
    let followed = cx.update(|cx| detail.update(cx, |detail, cx| detail.selftest_open_related("pods", 0, cx)));
    drop(detail);
    report.check("the first related pod can be followed", followed);
    if followed {
        let (pod, page) = wait_for(cx, "the page of the related pod", |cx| {
            let Route::Object { r: shown, .. } = workspace.read(cx).route() else { return None };
            let shown = (&*shown.ty.plural == "pods").then(|| shown.clone())?;
            let page = detail_snapshot(workspace, cx)?.page.filter(|page| page.source.ends_with("pod.yaml"))?;
            Some((shown, page))
        })
        .await?;
        say(format!("followed to {}: {}; sections {:?}", pod.url_path(), page.source, page.sections));
        report.check(
            "following a related row opens that pod",
            pod.namespace.as_deref() == Some(namespace.as_str()) && pod.name.starts_with(&format!("{name}-")),
        );
        report.check(
            "the pod's page keeps the containers table",
            // One row per container: how many the demo pod has is the demo cluster's business.
            page.sections.iter().any(|(id, kind, rows)| id == "containers" && *kind == "table" && *rows >= 1),
        );
        cx.update(|cx| nav.back(cx));
        wait_for(cx, "back to return to the cluster", |cx| {
            matches!(workspace.read(cx).route(), Route::Object { r: shown, .. } if *shown == r).then_some(())
        })
        .await?;
    }
    cx.update(|cx| nav.back(cx));
    wait_for(cx, "back to return to where the step began", |cx| (*workspace.read(cx).route() == origin).then_some(()))
        .await?;
    Ok(())
}
