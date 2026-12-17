//! The object pane (Overview / YAML / Events tabs).
//!
//! Fed by `Session::watch_object`, never by table rows: the pane is live, survives deletion of
//! the object (the last known state stays visible under a banner) and works for deep links.
//!
//! * The Overview tab shows a [`Page`]: plain data built by `kuboid_core::pages` from the
//!   object and the rows of its related resources (see [`page`] for the renderer and
//!   [`related`] for how the related rows are watched). The page is rebuilt when the object or
//!   a related list changes, at most once per frame; rendering never walks the JSON.
//! * YAML is generated only while the YAML tab is shown, on the background executor, and the
//!   editor text is replaced only when it actually changed (restoring the scroll offset and
//!   selection) and at most every [`YAML_REPLACE_INTERVAL`] while the object keeps changing.
//! * Events are fetched when the Events tab opens and every 15 s while it stays open.
//! * Metrics sections of the page name what to show; the numbers are polled by the engine
//!   while this pane holds a [`MetricsLease`] for them, which it does only while the Overview
//!   tab is shown in the window's active tab and the section is not collapsed. New answers
//!   repaint the page; they never rebuild it.

#[path = "detail_page.rs"]
mod page;
#[path = "detail_related.rs"]
mod related;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, AsyncApp, ClipboardItem, Context, Div, ElementId, Entity, FocusHandle, Focusable,
    FontWeight, Global, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, ScrollHandle,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Task, WeakEntity, Window, div,
    px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::clipboard::Clipboard;
use gpui_component::input::{self, Editor, EditorState};
use gpui_component::switch::Switch;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex};
use kuboid_core::dashboard::Tone;
use kuboid_core::format::{age_refresh_interval, cell_text};
use kuboid_core::metrics::{MetricsDemand, MetricsStore, request_budgets, resolve};
use kuboid_core::object::{KubeObject, ObjectEvent, YamlOptions, to_yaml};
use kuboid_core::pages::{DefError, MetricsBlock, Page, PageContext, PageRegistry, SectionBody};
use kuboid_core::types::{ApiError, ApiErrorKind, Cell, ColumnDef, ObjectRef, ResourceType, Row, WatchStatus};

use self::page::{Block, CursorKey, UiState, blocks, rebuild_delay};
use self::related::RelatedResolver;
use crate::actions::{
    self, Cancel, Confirm, CopyYaml, FocusSearch, SelectNext, SelectPrev, ToggleManagedFields, ToggleSecretDecode, keys,
};
use crate::components::{
    LinkClick as _, age_text, empty_state, error_state, error_text, kbd, loading_state, mono, now_unix, spinner,
    status_dot, tone_badge, tooltip, tooltip_with_key,
};
use crate::logs_view::{LogsView, ShowLogs};
use crate::metrics::{MetricsLease, block_phase, phase_text, series_of};
use crate::nav::{ConnState, Navigator, ObjectTab, PaneStatus, Route, WindowHome};
use crate::selftest::{DetailSelfTest, DetailSnapshot, MetricsLineSnapshot, MetricsSnapshot, PageSnapshot};
use crate::session_state::{ClusterSession, SessionEvent};
use crate::stores::ui_stats;
use crate::theme::{status_tone, tone_bg, tone_color};

/// Minimum spacing between two applied object updates.
const FRAME: Duration = Duration::from_millis(16);
const EVENTS_REFRESH: Duration = Duration::from_secs(15);
/// Least time between two replacements of the YAML document caused by object updates. Each
/// replacement rebuilds the editor's text layout and restarts its syntax highlighting, so an
/// object that is rewritten many times a second must not replace it as often.
const YAML_REPLACE_INTERVAL: Duration = Duration::from_millis(400);
/// Labels/annotations shown as chips before "View all".
const INLINE_CHIPS: usize = 6;
const CHIP_WIDTH: Pixels = px(280.);
const EVENT_ROW_HEIGHT: Pixels = px(28.);
const FIELD_LABEL_WIDTH: Pixels = px(132.);

/// `(header, width)`; a column without a width takes the remaining space.
type Columns = &'static [(&'static str, Option<f32>)];

const CONDITION_COLUMNS: Columns = &[
    ("Type", Some(180.)),
    ("Status", Some(80.)),
    ("Reason", Some(180.)),
    ("Message", None),
    ("Last transition", Some(110.)),
];
const EVENT_COLUMNS: Columns = &[
    ("Last seen", Some(84.)),
    ("Type", Some(80.)),
    ("Reason", Some(170.)),
    ("From", Some(170.)),
    ("Count", Some(52.)),
    ("Message", None),
];

#[derive(Default)]
struct YamlState {
    /// Created when the first document has been generated.
    editor: Option<Entity<EditorState>>,
    /// What the editor shows; kept to detect no-op updates and for the Copy button.
    text: SharedString,
    lines: usize,
    hide_managed: bool,
    decode: bool,
    /// The object or an option changed since the document being shown (or generated right now)
    /// was started.
    dirty: bool,
    /// The user asked for a different document (tab opened, option toggled): generate at once
    /// and show that it is being worked on.
    urgent: bool,
    /// The running generation (possibly still waiting out the replace interval).
    task: Option<Task<()>>,
    /// Where the editor was scrolled to before its tab moved to another window.
    restore_scroll: Option<gpui::Point<gpui::Pixels>>,
    /// When the editor's document was last replaced.
    replaced: Option<Instant>,
}

impl YamlState {
    /// The document shown is not (yet) the one for the current object and options.
    fn pending(&self) -> bool {
        self.dirty || self.task.is_some()
    }
}

/// How long a regeneration waits before it starts: not at all when the user asked for it or
/// nothing is shown yet, otherwise until [`YAML_REPLACE_INTERVAL`] has passed since the
/// document was last replaced.
fn yaml_wait(urgent: bool, replaced: Option<Instant>, now: Instant) -> Duration {
    match replaced {
        Some(replaced) if !urgent => YAML_REPLACE_INTERVAL.saturating_sub(now.saturating_duration_since(replaced)),
        _ => Duration::ZERO,
    }
}

/// The YAML document of `object` and its line count. Runs on the background executor: for a
/// large object this is milliseconds of work per megabyte.
fn yaml_document(object: &KubeObject, options: YamlOptions) -> (String, usize) {
    let text = to_yaml(object, options);
    let lines = text.lines().count();
    (text, lines)
}

struct EventKind {
    text: SharedString,
    tone: Tone,
}

struct EventRow {
    last_seen: Option<i64>,
    kind: EventKind,
    reason: SharedString,
    source: SharedString,
    count: SharedString,
    message: SharedString,
}

#[derive(Default)]
struct EventsState {
    rows: Vec<EventRow>,
    /// A fetch has succeeded at least once.
    loaded: bool,
    loading: bool,
    error: Option<ApiError>,
}

/// The page definitions in use: the built-ins plus the user's directory, re-read when the
/// directory changes (checked each time an object pane opens).
pub(crate) struct Pages {
    registry: Arc<PageRegistry>,
    dir: Option<PathBuf>,
    fingerprint: Fingerprint,
    /// The registry was rebuilt with errors and nobody has been told yet.
    unannounced: bool,
    /// Evaluation problems of the page shown last (debug HUD).
    diagnostics: Vec<Arc<str>>,
}

/// File name, size and modification time of every definition file.
type Fingerprint = Vec<(String, u64, Option<SystemTime>)>;

impl Global for Pages {}

impl Pages {
    /// `KUBOID_PAGES_DIR`, else `<state dir>/pages`. The self-test keeps its state in memory
    /// and so has no user directory unless it is given one.
    fn dir() -> Option<PathBuf> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        match var("KUBOID_PAGES_DIR") {
            Some(dir) => Some(PathBuf::from(dir)),
            None if var("KUBOID_SELFTEST").is_some() => None,
            None => crate::persist::state_dir().map(|dir| dir.join("pages")),
        }
    }

    fn fingerprint(dir: Option<&PathBuf>) -> Fingerprint {
        let Some(entries) = dir.and_then(|dir| std::fs::read_dir(dir).ok()) else { return Vec::new() };
        let mut files: Fingerprint = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let meta = entry.metadata().ok()?;
                (name.ends_with(".yaml") || name.ends_with(".yml")).then(|| (name, meta.len(), meta.modified().ok()))
            })
            .collect();
        files.sort();
        files
    }

    fn load(dir: Option<PathBuf>, fingerprint: Fingerprint) -> Self {
        let registry = match &dir {
            Some(dir) => PageRegistry::with_user_dir(dir),
            None => PageRegistry::builtin(),
        };
        let unannounced = !registry.errors().is_empty();
        Self { registry: Arc::new(registry), dir, fingerprint, unannounced, diagnostics: Vec::new() }
    }

    /// The registry, built on first use and rebuilt when the user's directory changed.
    pub(crate) fn current(cx: &mut App) -> Arc<PageRegistry> {
        let dir = Self::dir();
        let fingerprint = Self::fingerprint(dir.as_ref());
        match cx.try_global::<Pages>() {
            Some(pages) if pages.dir == dir && pages.fingerprint == fingerprint => pages.registry.clone(),
            _ => {
                let pages = Self::load(dir, fingerprint);
                let registry = pages.registry.clone();
                cx.set_global(pages);
                registry
            }
        }
    }

    pub(crate) fn registry(&self) -> &Arc<PageRegistry> {
        &self.registry
    }

    pub(crate) fn diagnostics(&self) -> &[Arc<str>] {
        &self.diagnostics
    }

    /// The errors to tell the user about, once per rebuild of the registry.
    fn announce(cx: &mut App) -> Option<Vec<DefError>> {
        let pages = cx.try_global::<Pages>().filter(|pages| pages.unannounced)?;
        let errors = pages.registry.errors().to_vec();
        cx.global_mut::<Pages>().unannounced = false;
        Some(errors)
    }

    fn set_diagnostics(diagnostics: &[Arc<str>], cx: &mut App) {
        if cx.try_global::<Pages>().is_some_and(|pages| pages.diagnostics != diagnostics) {
            cx.global_mut::<Pages>().diagnostics = diagnostics.to_vec();
        }
    }
}

pub struct DetailView {
    session: Entity<ClusterSession>,
    nav: Navigator,
    r: ObjectRef,
    /// `None` when discovery no longer offers the type.
    ty: Option<ResourceType>,
    tab: ObjectTab,
    focus_handle: FocusHandle,

    /// Last known state; kept after deletion.
    object: Option<Arc<KubeObject>>,
    deleted: bool,
    /// The watch has reported the object or its absence at least once.
    resolved: bool,
    status: WatchStatus,
    now: i64,

    /// The page definitions as they were when the pane opened.
    pages: Arc<PageRegistry>,
    /// The watches behind the page's related resources. Started with the first object,
    /// whatever tab is shown: the header rollups are visible on every tab.
    resolver: RelatedResolver,
    /// What the Overview tab and the header show; rebuilt, never patched.
    page: Option<Page>,
    /// `page` flattened for rendering and the cursor.
    blocks: Vec<Block>,
    ui: UiState,
    cursor: Option<CursorKey>,
    page_scroll: ScrollHandle,
    /// The object or a related list changed since `page` was built.
    page_dirty: bool,
    /// Waiting out the pause between two builds.
    rebuild: Option<Task<()>>,
    /// When the page was last built and what that cost.
    last_build: Option<(Instant, Duration)>,
    yaml: YamlState,
    events: EventsState,
    events_scroll: ScrollHandle,
    /// The Logs tab of a pod. Exists exactly while that tab is shown: dropping it closes
    /// the pod's log streams.
    logs: Option<Entity<LogsView>>,
    /// The tab showing this pane is the active one of its window.
    active: bool,
    /// The session's metrics, read while drawing the page's metrics sections.
    metrics_store: MetricsStore,
    /// Held while the page has a metrics section that is not collapsed; paused while the
    /// section cannot be seen (another tab of the object, or a tab in the background).
    metrics: Option<MetricsLease>,

    watch: Option<Task<()>>,
    events_task: Option<Task<()>>,
    ticker: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl DetailView {
    /// The type of `r` may be missing from discovery (`session.type_by_key(&r.ty)` is `None`
    /// after a CRD was removed): an error state is shown until discovery offers it again.
    pub fn new(
        session: Entity<ClusterSession>,
        r: ObjectRef,
        tab: ObjectTab,
        nav: Navigator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let ty = session.read(cx).type_by_key(&r.ty).cloned();
        let pages = Pages::current(cx);
        if let Some(errors) = Pages::announce(cx) {
            let first = errors.first().map(ToString::to_string).unwrap_or_default();
            let text = match errors.len() {
                1 => format!("A page definition has an error: {}", clip(&first, 240)),
                n => format!("{n} errors in page definitions (see the debug HUD). First: {}", clip(&first, 200)),
            };
            window.push_notification(text, cx);
        }
        let resolver = RelatedResolver::new(session.clone());
        let metrics_store = session.read(cx).metrics().read(cx).store().clone();
        let tab = if tab.applies_to(&r.ty) { tab } else { ObjectTab::Overview };
        // Not `subscribe_in`: the tab may be in another window by the time the event arrives.
        let subscription = cx.subscribe(&session, |this, _, event: &SessionEvent, cx| {
            if matches!(event, SessionEvent::TypesChanged) {
                let (home, weak) = (this.nav.home().clone(), cx.weak_entity());
                cx.defer(move |cx| {
                    home.update(cx, |window, cx| weak.update(cx, |this, cx| this.types_changed(window, cx)).ok());
                });
            }
        });
        let mut this = Self {
            session,
            nav,
            r,
            ty,
            tab,
            focus_handle: cx.focus_handle(),
            object: None,
            deleted: false,
            resolved: false,
            status: WatchStatus::Listing,
            now: now_unix(),
            pages,
            resolver,
            page: None,
            blocks: Vec::new(),
            ui: UiState::default(),
            cursor: None,
            page_scroll: ScrollHandle::new(),
            page_dirty: false,
            rebuild: None,
            last_build: None,
            yaml: YamlState { hide_managed: true, ..YamlState::default() },
            events: EventsState::default(),
            events_scroll: ScrollHandle::new(),
            logs: None,
            active: true,
            metrics_store,
            metrics: None,
            watch: None,
            events_task: None,
            ticker: None,
            _subscriptions: vec![subscription],
        };
        this.start_watch(window, cx);
        this.sync_logs(window, cx);
        this
    }

    /// Called by the workspace when the route's tab changes (keys `1`/`2`/`3`/`y`, back and
    /// forward, or this pane's own `nav.replace(Route::Object { r, tab })`). Does not navigate.
    pub fn set_tab(&mut self, tab: ObjectTab, window: &mut Window, cx: &mut Context<Self>) {
        let tab = if tab.applies_to(&self.r.ty) { tab } else { ObjectTab::Overview };
        self.tab = tab;
        self.sync_logs(window, cx);
        if tab == ObjectTab::Yaml {
            // Opening the tab is a request for the document: no waiting out the interval.
            self.yaml.urgent = self.yaml.dirty;
        } else {
            // Nothing is generated for a tab that is not shown; what is dirty stays dirty.
            self.yaml.dirty |= self.yaml.task.take().is_some();
        }
        self.sync_yaml(window, cx);
        if tab == ObjectTab::Events {
            self.ensure_events(cx);
        } else {
            self.events_task = None;
            self.events.loading = false;
        }
        self.restart_ticker(cx);
        self.sync_metrics(cx);
        cx.notify();
    }

    /// Makes the Logs tab's view when that tab is shown and drops it (and with it the pod's
    /// log streams) when it is not.
    fn sync_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab != ObjectTab::Logs {
            self.logs = None;
        } else if self.logs.is_none() {
            let (session, r, nav) = (self.session.clone(), self.r.clone(), self.nav.clone());
            let focus = self.focus_handle.clone();
            self.logs = Some(cx.new(|cx| LogsView::new(session, r, nav, focus, window, cx)));
        }
    }

    /// The Logs tab's view, while that tab is shown.
    pub(crate) fn logs_view(&self) -> Option<&Entity<LogsView>> {
        self.logs.as_ref()
    }

    /// Whether the tab showing this pane is the active one of its window: a pod's logs
    /// are not read, and metrics are not polled, for a tab in the background.
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if let Some(logs) = &self.logs {
            logs.update(cx, |logs, cx| logs.set_active(active, cx));
        }
        if std::mem::replace(&mut self.active, active) != active {
            self.sync_metrics(cx);
            if active {
                // What was answered while this was away (the lease lingers for a moment).
                self.metrics_changed(cx);
            }
        }
    }

    // ----- metrics -----

    /// The page's metrics sections that are open.
    fn open_metrics(&self) -> Vec<&MetricsBlock> {
        let sections = self.page.iter().flat_map(|page| &page.sections);
        sections
            .filter(|section| !self.ui.is_collapsed(section))
            .filter_map(|section| match &section.body {
                SectionBody::Metrics(block) => Some(block),
                _ => None,
            })
            .collect()
    }

    /// Whether a metrics section can be seen at all right now.
    fn metrics_visible(&self) -> bool {
        self.active && self.tab == ObjectTab::Overview
    }

    /// Brings the lease in line with the page: what its open metrics sections ask for is
    /// polled while they can be seen, and nothing is polled otherwise. Called when the page
    /// was rebuilt, a section was toggled, the object's tab changed or the pane's tab went to
    /// the background or came back.
    pub(crate) fn sync_metrics(&mut self, cx: &mut Context<Self>) {
        let blocks = self.open_metrics();
        if blocks.is_empty() {
            self.metrics = None;
            return;
        }
        let mut demands: Vec<MetricsDemand> = Vec::new();
        for demand in blocks.iter().flat_map(|block| &block.demands) {
            if !demands.contains(demand) {
                demands.push(demand.clone());
            }
        }
        let series = series_of(blocks.iter().copied());
        let paused = !self.metrics_visible();
        if !paused {
            // Requests and limits of the pods behind a rollup come from their specs.
            for block in &blocks {
                request_budgets(block, &self.metrics_store);
            }
        }
        match &mut self.metrics {
            Some(lease) => {
                lease.set_demands(demands);
                lease.set_series(series);
                lease.set_paused(paused);
            }
            None => {
                let store = self.metrics_store.clone();
                let mut lease =
                    MetricsLease::new(&store, demands, paused, cx, |this: &mut Self, cx| this.metrics_changed(cx));
                lease.set_series(series);
                self.metrics = Some(lease);
            }
        }
    }

    /// The lease has new answers: the numbers are read while drawing, so this is a repaint.
    /// Only a section that goes from a note to its lines (or back) changes the blocks; the
    /// page itself is never rebuilt for a poll.
    fn metrics_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(lease) = &self.metrics {
            let lost = self.session.read(cx).metrics().read(cx).auth_error(lease.demands());
            if let Some(error) = lost {
                self.report_if_auth_lost(&error, cx);
            }
        }
        self.refresh_blocks();
        cx.notify();
    }

    /// Read by the workspace's status bar on every render: O(1).
    pub fn pane_status(&self, _cx: &App) -> PaneStatus {
        if self.ty.is_none() { PaneStatus::default() } else { PaneStatus::of_status(&self.status) }
    }

    fn is_secret(&self) -> bool {
        self.r.ty.group.is_empty() && &*self.r.ty.plural == "secrets"
    }

    // ----- object watch -----

    fn start_watch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ty) = &self.ty else { return };
        let mut watch = self.session.read(cx).session().watch_object(ty, &self.r);
        self.status = WatchStatus::Listing;
        let home = self.nav.home().clone();
        let _ = window;
        // Not `spawn_in`: that binds the task to the window the pane was created in, and the
        // tab may be moved to another one (whose predecessor then closes) while this runs.
        self.watch = Some(cx.spawn(async move |this, cx| {
            while let Some(first) = watch.next().await {
                let mut events = vec![first];
                events.extend(std::iter::from_fn(|| watch.try_next()));
                let applied =
                    Self::in_home(&this, &home, cx, move |this, window, cx| this.apply(events, window, cx)).await;
                if applied.is_none() {
                    break;
                }
                cx.background_executor().timer(FRAME).await;
            }
        }));
        cx.notify();
    }

    /// Runs `f` with this pane and the window its tab is in right now. That window can be
    /// momentarily unavailable (it is being updated, or the tab is between two windows): `f`
    /// is kept and tried again a frame later. `None` once the pane is gone.
    async fn in_home<R>(
        this: &WeakEntity<Self>,
        home: &WindowHome,
        cx: &mut AsyncApp,
        f: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) -> R,
    ) -> Option<R> {
        let mut f = Some(f);
        // Ten seconds of frames: a window that stays away that long is not coming back.
        for _ in 0..600 {
            let outcome = cx.update(|cx| {
                home.update(cx, |window, cx| {
                    let f = f.take()?;
                    this.update(cx, |this, cx| f(this, window, cx)).ok()
                })
            });
            match outcome {
                Some(result) => return result,
                None if this.upgrade().is_none() => return None,
                None => cx.background_executor().timer(FRAME).await,
            }
        }
        None
    }

    /// The tab was moved to `window`. The YAML editor is bound to the window it was created in
    /// (focus, caret): it is dropped and made anew from the object, at the same scroll offset.
    /// The object, its watch and the page are untouched.
    pub fn rehome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.yaml.editor.take() {
            self.yaml.restore_scroll = Some(editor.read(cx).scroll_offset());
            self.yaml.dirty = true;
            self.yaml.urgent = true;
            self.sync_yaml(window, cx);
        }
        if let Some(logs) = &self.logs {
            logs.update(cx, |logs, cx| logs.rehome(window, cx));
        }
        cx.notify();
    }

    fn apply(&mut self, events: Vec<ObjectEvent>, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        for event in events {
            match event {
                ObjectEvent::Updated(object) => {
                    self.object = Some(object);
                    self.deleted = false;
                    self.resolved = true;
                    changed = true;
                }
                ObjectEvent::Deleted => {
                    self.deleted = true;
                    self.resolved = true;
                }
                ObjectEvent::Status(status) => {
                    if let WatchStatus::Retrying { error, .. } | WatchStatus::Failed(error) = &status {
                        self.report_if_auth_lost(error, cx);
                    }
                    self.status = status;
                }
            }
        }
        if changed {
            self.replan(cx);
            self.yaml.dirty = true;
            self.sync_yaml(window, cx);
            self.ensure_events(cx);
            self.restart_ticker(cx);
        }
        cx.notify();
    }

    fn report_if_auth_lost(&self, error: &ApiError, cx: &mut Context<Self>) {
        if matches!(error.kind, ApiErrorKind::Unauthorized | ApiErrorKind::Auth) {
            let error = error.clone();
            self.session.update(cx, |session, cx| session.report_auth_lost(error, cx));
        }
    }

    // ----- the page -----

    /// The object (or discovery) changed: ask the page which related resources it wants now,
    /// keep the watches that are still wanted, and rebuild.
    fn replan(&mut self, cx: &mut Context<Self>) {
        let (Some(object), Some(ty)) = (self.object.clone(), self.ty.clone()) else { return };
        let types = self.session.read(cx).types().clone();
        let pages = self.pages.clone();
        let context = PageContext { ty: &ty, types: &types, now: now_unix(), object_name: &self.r.name };
        let queries = pages.page_for(&ty).queries(&object, &context);
        self.resolver.sync(queries, cx);
        self.mark_page_dirty(cx);
    }

    /// A related store changed.
    fn related_changed(&mut self, cx: &mut Context<Self>) {
        self.mark_page_dirty(cx);
    }

    /// Rebuilds the page now, or after the pause the last build's cost asks for; changes that
    /// arrive meanwhile are picked up by that one rebuild.
    fn mark_page_dirty(&mut self, cx: &mut Context<Self>) {
        self.page_dirty = true;
        if self.rebuild.is_some() {
            return;
        }
        let wait =
            self.last_build.map_or(Duration::ZERO, |(at, cost)| rebuild_delay(cost).saturating_sub(at.elapsed()));
        if wait.is_zero() {
            self.rebuild_page(cx);
            return;
        }
        self.rebuild = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            this.update(cx, |this, cx| {
                this.rebuild = None;
                if this.page_dirty {
                    this.rebuild_page(cx);
                }
            })
            .ok();
        }));
    }

    /// Work proportional to the object's size plus the rows the queries matched, never to the
    /// cluster.
    fn rebuild_page(&mut self, cx: &mut Context<Self>) {
        self.page_dirty = false;
        let (Some(object), Some(ty)) = (self.object.clone(), self.ty.clone()) else { return };
        let started = Instant::now();
        let types = self.session.read(cx).types().clone();
        self.now = now_unix();
        let context = PageContext { ty: &ty, types: &types, now: self.now, object_name: &self.r.name };
        let page = self.pages.page_for(&ty).build(&object, &self.resolver.data(cx), &context);
        let store = &self.metrics_store;
        self.blocks = blocks(&page, &self.ui, &|block| block_phase(block, store));
        let ages_changed = self.page.as_ref().map(|old| old.youngest) != Some(page.youngest);
        Pages::set_diagnostics(&page.diagnostics, cx);
        self.page = Some(page);
        self.sync_metrics(cx);
        let cost = started.elapsed();
        self.last_build = Some((Instant::now(), cost));
        self.resolver.report_cost(cost, cx);
        if ages_changed {
            self.restart_ticker(cx);
        }
        cx.notify();
    }

    fn retry_related(&mut self, id: &str, cx: &mut Context<Self>) {
        self.resolver.retry(id, cx);
        cx.notify();
    }

    /// Discovery was refreshed: links and related kinds may resolve now, and a missing type
    /// may be back.
    fn types_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ty.is_none() {
            self.ty = self.session.read(cx).type_by_key(&self.r.ty).cloned();
            self.start_watch(window, cx);
        }
        self.replan(cx);
        cx.notify();
    }

    // ----- ages -----

    /// One coarse timer for the soonest change of any age shown on the current tab.
    fn restart_ticker(&mut self, cx: &mut Context<Self>) {
        self.now = now_unix();
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(wait) = this.update(cx, |this, cx| this.tick(cx)) else { break };
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    fn tick(&mut self, cx: &mut Context<Self>) -> Duration {
        self.now = now_unix();
        let youngest = match self.tab {
            ObjectTab::Overview => self.page.as_ref().and_then(|page| page.youngest),
            ObjectTab::Events => self.events.rows.first().and_then(|row| row.last_seen),
            ObjectTab::Yaml | ObjectTab::Logs => None,
        };
        let idle = Duration::from_secs(60);
        match youngest {
            Some(unix) => {
                cx.notify();
                age_refresh_interval(self.now - unix).clamp(Duration::from_secs(1), idle)
            }
            None => idle,
        }
    }

    // ----- YAML -----

    fn yaml_options(&self) -> YamlOptions {
        YamlOptions {
            hide_managed_fields: self.yaml.hide_managed,
            decode_secrets: self.yaml.decode && self.is_secret(),
        }
    }

    /// Regenerates the document if the YAML tab is visible and something changed. The YAML is
    /// produced off the UI thread; while one generation runs, further changes only mark the
    /// document dirty and are picked up, all at once, when it has been applied.
    fn sync_yaml(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab != ObjectTab::Yaml || !self.yaml.dirty || self.yaml.task.is_some() || self.object.is_none() {
            return;
        }
        let wait = yaml_wait(self.yaml.urgent || self.yaml.editor.is_none(), self.yaml.replaced, Instant::now());
        let home = self.nav.home().clone();
        let _ = window;
        self.yaml.task = Some(cx.spawn(async move |this, cx| {
            if !wait.is_zero() {
                cx.background_executor().timer(wait).await;
            }
            // Whatever is current once the wait is over.
            let Ok(Some((object, options))) = this.update(cx, |this, _| {
                this.yaml.dirty = false;
                this.object.clone().map(|object| (object, this.yaml_options()))
            }) else {
                return;
            };
            let (text, lines) = cx.background_executor().spawn(async move { yaml_document(&object, options) }).await;
            // Through the window the tab is in by now, like the object watch.
            Self::in_home(&this, &home, cx, move |this, window, cx| {
                this.yaml.task = None;
                this.yaml.urgent = false;
                // An option toggled meanwhile replaced this task; a newer object did not.
                if options == this.yaml_options() {
                    this.show_yaml(text, lines, window, cx);
                }
                this.sync_yaml(window, cx);
                cx.notify();
            })
            .await;
        }));
    }

    /// Puts a generated document into the editor, unless it is what the editor already shows.
    fn show_yaml(&mut self, text: String, lines: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.yaml.editor.is_some() && *text == *self.yaml.text {
            return;
        }
        let text = SharedString::from(text);
        self.yaml.lines = lines;
        self.yaml.text = text.clone();
        self.yaml.replaced = Some(Instant::now());
        match &self.yaml.editor {
            Some(editor) => editor.update(cx, |state, cx| {
                // `set_value` jumps to the top and drops the selection: put both back.
                let offset = state.scroll_offset();
                let selection = state.selected_range();
                state.set_value(text, window, cx);
                if selection != (0..0) {
                    state.set_selected_range(selection, cx);
                }
                state.set_scroll_offset(offset, cx);
            }),
            None => {
                self.yaml.editor = Some(cx.new(|cx| {
                    EditorState::new(window, cx)
                        .language("yaml")
                        .line_number(true)
                        .folding(true)
                        .soft_wrap(false)
                        .default_value(text)
                }));
                // The editor replaces one that moved windows with its tab: back to where it was.
                if let (Some(offset), Some(editor)) = (self.yaml.restore_scroll.take(), &self.yaml.editor) {
                    editor.update(cx, |state, cx| state.set_scroll_offset(offset, cx));
                }
            }
        }
    }

    /// The user changed what the document should contain: regenerate now, dropping a
    /// generation that is running or waiting for the old options.
    fn regenerate_yaml(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.yaml.task = None;
        self.yaml.dirty = true;
        self.yaml.urgent = true;
        self.sync_yaml(window, cx);
        cx.notify();
    }

    fn set_hide_managed(&mut self, hide: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.yaml.hide_managed = hide;
        self.regenerate_yaml(window, cx);
    }

    fn set_decode(&mut self, decode: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_secret() {
            return;
        }
        self.yaml.decode = decode;
        self.regenerate_yaml(window, cx);
    }

    fn copy_yaml(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab == ObjectTab::Yaml && self.yaml.editor.is_some() {
            copy_text(self.yaml.text.to_string(), "YAML", window, cx);
        } else {
            cx.propagate();
        }
    }

    /// `/` on the YAML tab opens the editor's own search.
    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(logs) = &self.logs {
            return logs.update(cx, |logs, cx| logs.focus_filter(window, cx));
        }
        let editor = self.yaml.editor.as_ref().filter(|_| self.tab == ObjectTab::Yaml);
        let Some(editor) = editor else { return };
        let focus = editor.focus_handle(cx);
        editor.update(cx, |state, cx| state.focus(window, cx));
        window.defer(cx, move |window, cx| focus.dispatch_action(&input::Search, window, cx));
    }

    // ----- events -----

    /// Starts the fetch loop if the Events tab is shown and the object is known.
    fn ensure_events(&mut self, cx: &mut Context<Self>) {
        if self.tab != ObjectTab::Events || self.object.is_none() || self.events_task.is_some() {
            return;
        }
        self.events_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let request = this.update(cx, |this, cx| {
                    this.events.loading = true;
                    cx.notify();
                    this.object.clone().map(|object| (this.session.read(cx).session().clone(), object))
                });
                let Ok(Some((session, object))) = request else { break };
                let result = session.object_events(&object).await;
                if this.update(cx, |this, cx| this.events_loaded(result, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(EVENTS_REFRESH).await;
            }
        }));
    }

    fn refresh_events(&mut self, cx: &mut Context<Self>) {
        self.events_task = None;
        self.ensure_events(cx);
    }

    fn events_loaded(&mut self, result: Result<(Vec<ColumnDef>, Vec<Row>), ApiError>, cx: &mut Context<Self>) {
        self.events.loading = false;
        match result {
            Ok((columns, rows)) => {
                self.now = now_unix();
                self.events.rows = event_rows(&columns, &rows, self.now);
                self.events.loaded = true;
                self.events.error = None;
                self.restart_ticker(cx);
            }
            Err(error) => {
                self.report_if_auth_lost(&error, cx);
                self.events.error = Some(error);
            }
        }
        cx.notify();
    }

    // ----- rendering: shared pieces -----

    fn back_button(&self) -> Button {
        let nav = self.nav.clone();
        Button::new("detail-back")
            .label("Back")
            .small()
            .icon(IconName::ArrowLeft)
            .on_click(move |_, _, cx| nav.back(cx))
    }

    fn retry_button(&self, cx: &Context<Self>) -> Button {
        Button::new("detail-retry")
            .label("Retry")
            .small()
            .on_click(cx.listener(|this, _, window, cx| this.start_watch(window, cx)))
    }

    // ----- rendering: header -----

    fn render_header(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let page = self.page.as_ref();
        let (nav, table) = (self.nav.clone(), Route::Table(self.r.ty.clone()));
        let named = self.object.as_ref().and_then(|object| Some((object.kind()?, object.api_version()?)));
        let kind: SharedString = match (named, &self.ty) {
            (Some((kind, api_version)), _) if !kind.is_empty() => format!("{kind} · {api_version}").into(),
            (_, Some(ty)) => format!("{} · {}", ty.kind, ty.key.api_version()).into(),
            _ => self.r.ty.to_string().into(),
        };
        let deleting = self.object.as_ref().and_then(|object| object.deletion_timestamp());
        let (state, state_tone) = if self.deleted && self.object.is_some() {
            ("Deleted", Tone::Neutral)
        } else {
            (ConnState::of(&self.status).label(), status_tone(&self.status))
        };
        let state_tip: SharedString = match &self.status {
            WatchStatus::Retrying { error, .. } | WatchStatus::Failed(error) => error.message.clone().into(),
            WatchStatus::Live => "Watching this object for changes".into(),
            WatchStatus::Listing => "Loading the object".into(),
        };

        v_flex()
            .flex_none()
            .px_4()
            .pt_3()
            .pb_2()
            .gap_1()
            .child(
                h_flex().child(
                    clickable("detail-breadcrumb", div().child(SharedString::from(self.r.ty.plural.clone())), cx)
                        .text_sm()
                        .on_link_click(&nav.clone(), move |_, _, cx| nav.navigate(table.clone(), cx))
                        .tooltip(tooltip("Back to the list")),
                ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .font_family(mono(cx))
                            .child(SharedString::from(self.r.name.clone())),
                    )
                    .child(Clipboard::new("detail-copy-name").value(SharedString::from(self.r.name.clone())))
                    .children(page.into_iter().flat_map(|page| &page.header.badges).enumerate().map(|(ix, b)| {
                        let chip = h_flex().id(("detail-badge", ix)).flex_none().child(tone_badge(
                            SharedString::from(b.text.clone()),
                            b.tone,
                            cx,
                        ));
                        match &b.tooltip {
                            Some(tip) => chip.tooltip(tooltip(SharedString::from(tip.clone()))),
                            None => chip,
                        }
                    }))
                    .children(deleting.map(|_| {
                        div()
                            .id("detail-terminating")
                            .child(tone_badge("Terminating", Tone::Warn, cx))
                            .tooltip(tooltip("Deletion was requested; waiting for finalizers or shutdown"))
                    }))
                    .child(div().flex_1())
                    .child(
                        h_flex()
                            .id("detail-watch-status")
                            .flex_none()
                            .gap_1p5()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(status_dot(state_tone, cx))
                            .child(state)
                            .tooltip(tooltip(state_tip)),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(kind)
                    .children(self.header_namespace(cx)),
            )
            .children(page.and_then(|page| self.render_stats(page, cx)))
    }

    fn header_namespace(&self, cx: &App) -> Option<Div> {
        let namespace = self.r.namespace.as_ref()?;
        let text = div().font_family(mono(cx)).child(SharedString::from(namespace.clone()));
        let types = self.session.read(cx).types();
        let target = types
            .iter()
            .find(|t| t.key.group.is_empty() && &*t.key.plural == "namespaces")
            .map(|t| ObjectRef { ty: t.key.clone(), namespace: None, name: namespace.clone() });
        let link = match target {
            Some(target) => {
                let nav = self.nav.clone();
                clickable("detail-header-namespace", text, cx)
                    .on_link_click(&nav.clone(), move |_, _, cx| nav.open_object(target.clone(), cx))
                    .into_any_element()
            }
            None => text.into_any_element(),
        };
        Some(h_flex().gap_1p5().child("·").child("in").child(link))
    }

    fn render_banners(&self, cx: &Context<Self>) -> Vec<Div> {
        let mut banners = Vec::new();
        if self.object.is_none() {
            return banners;
        }
        if self.deleted {
            banners.push(banner(
                Tone::Bad,
                "This object was deleted",
                Some("Showing its last known state.".into()),
                cx,
            ));
        }
        match &self.status {
            WatchStatus::Retrying { error, attempt, .. } => banners.push(banner(
                Tone::Warn,
                format!("Connection lost. Retrying (attempt {attempt})…"),
                Some(clip(&error.message, 300)),
                cx,
            )),
            WatchStatus::Failed(error) => banners.push(
                banner(Tone::Bad, "No longer watching this object", Some(clip(&error.message, 300)), cx)
                    .child(self.retry_button(cx)),
            ),
            WatchStatus::Listing | WatchStatus::Live => {}
        }
        // A broken definition never hides a working page; say which page is shown instead.
        if let Some(ty) = &self.ty
            && let Some(error) = self.pages.errors_for(ty).next()
        {
            let file = error.source.strip_prefix("user:").unwrap_or(&error.source);
            let shown = match self.pages.page_for(ty).name() {
                "generic" => "the generic page".to_owned(),
                name if name.starts_with("builtin:") => "the built-in page".to_owned(),
                name => format!("the page from {}", name.strip_prefix("user:").unwrap_or(name)),
            };
            let location = error.location.as_ref().map(|location| format!("{location}: ")).unwrap_or_default();
            banners.push(banner(
                Tone::Warn,
                format!("The page definition {file} has an error; showing {shown}"),
                Some(clip(&format!("{location}{}", error.message), 300)),
                cx,
            ));
        }
        banners
    }

    fn render_tabs(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (nav, r) = (self.nav.clone(), self.r.clone());
        let tabs: Vec<ObjectTab> = ObjectTab::ALL.into_iter().filter(|tab| tab.applies_to(&r.ty)).collect();
        let selected = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        let labels: Vec<Tab> = tabs.iter().map(|tab| Tab::new().label(tab.label())).collect();
        let logs_key = tabs.contains(&ObjectTab::Logs).then(|| kbd("4"));
        h_flex()
            .flex_none()
            .px_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                TabBar::new("detail-tabs")
                    .underline()
                    .selected_index(selected)
                    .on_click(move |ix: &usize, _, cx| {
                        if let Some(tab) = tabs.get(*ix) {
                            nav.replace(Route::Object { r: r.clone(), tab: *tab }, cx);
                        }
                    })
                    .children(labels),
            )
            .child(div().flex_1())
            .child(
                h_flex()
                    .id("detail-tab-keys")
                    .gap_1()
                    .px_2()
                    .child(kbd("1"))
                    .child(kbd("2"))
                    .child(kbd("3"))
                    .children(logs_key)
                    .tooltip(tooltip_with_key("Switch tabs; jump to YAML", keys::YAML)),
            )
    }

    // ----- rendering: YAML tab -----

    fn render_yaml(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let Some(editor) = &self.yaml.editor else { return loading_state("Rendering YAML…", cx) };
        let info = format!(
            "{} {} · {}",
            self.yaml.lines,
            if self.yaml.lines == 1 { "line" } else { "lines" },
            format_bytes(self.yaml.text.len())
        );
        let toolbar = h_flex()
            .flex_none()
            .px_4()
            .py_1p5()
            .gap_5()
            .text_sm()
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        Switch::new("detail-hide-managed")
                            .checked(self.yaml.hide_managed)
                            .small()
                            .label("Hide managed fields")
                            .on_click(
                                cx.listener(|this, on: &bool, window, cx| this.set_hide_managed(*on, window, cx)),
                            ),
                    )
                    .child(kbd(keys::MANAGED_FIELDS)),
            )
            .children(self.is_secret().then(|| {
                h_flex()
                    .gap_1p5()
                    .child(
                        Switch::new("detail-decode")
                            .checked(self.yaml.decode)
                            .small()
                            .label("Decode")
                            .on_click(cx.listener(|this, on: &bool, window, cx| this.set_decode(*on, window, cx))),
                    )
                    .child(kbd(keys::SECRET_DECODE))
            }))
            .child(div().flex_1())
            // A document asked for by the user (an option toggled) is being generated.
            .children((self.yaml.urgent && self.yaml.task.is_some()).then(spinner))
            .child(div().text_xs().text_color(theme.muted_foreground).child(SharedString::from(info)))
            .child(
                h_flex()
                    .id("detail-copy-yaml-wrap")
                    .child(
                        Button::new("detail-copy-yaml")
                            .label("Copy")
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| this.copy_yaml(window, cx))),
                    )
                    .tooltip(tooltip_with_key("Copy the document", keys::COPY)),
            );
        v_flex().size_full().child(toolbar).child(
            div()
                .flex_1()
                .min_h_0()
                .border_t_1()
                .border_color(theme.border)
                .child(Editor::new(editor).readonly(true).bordered(false).size_full()),
        )
    }

    // ----- rendering: Events tab -----

    fn render_events(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let events = &self.events;
        if !events.loaded {
            return match &events.error {
                Some(error) => error_state("Could not load events", error.message.clone(), None, cx).child(
                    Button::new("detail-events-retry")
                        .label("Retry")
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_events(cx))),
                ),
                None => loading_state("Loading events…", cx),
            };
        }
        let count = events.rows.len();
        let caption = format!("{count} {} · refreshed every 15s", if count == 1 { "event" } else { "events" });
        let toolbar = h_flex()
            .flex_none()
            .px_4()
            .py_1p5()
            .gap_2()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(SharedString::from(caption))
            .children(events.loading.then(spinner))
            .child(div().flex_1())
            .child(
                Button::new("detail-events-refresh")
                    .label("Refresh")
                    .xsmall()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_events(cx))),
            );
        let body = if count == 0 {
            empty_state(
                IconName::Inbox,
                "No events for this object",
                "Events are kept by the cluster for a short time.",
                cx,
            )
        } else {
            // Rows are as tall as their wrapped message, so this is a plain scrolling column and
            // not a `uniform_list`; an object has at most a few hundred events.
            v_flex().size_full().px_2().child(table_header(EVENT_COLUMNS, cx)).child(
                v_flex()
                    .id("detail-events")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.events_scroll)
                    .children((0..count).filter_map(|ix| self.render_event_row(ix, cx))),
            )
        };
        v_flex()
            .size_full()
            .child(toolbar)
            .children(
                events.error.as_ref().map(|error| div().px_4().pb_1().child(error_text(error.message.clone(), cx))),
            )
            .child(div().flex_1().min_h_0().child(body))
    }

    fn render_event_row(&self, ix: usize, cx: &App) -> Option<Stateful<Div>> {
        let event = self.events.rows.get(ix)?;
        let muted = cx.theme().muted_foreground;
        let cell = |text: &SharedString| div().truncate().child(text.clone()).into_any_element();
        let row = table_row(
            EVENT_COLUMNS,
            vec![
                age_text(("detail-event-age", ix), event.last_seen, self.now).text_color(muted).into_any_element(),
                h_flex().child(tone_badge(event.kind.text.clone(), event.kind.tone, cx)).into_any_element(),
                cell(&event.reason),
                div().truncate().text_color(muted).child(event.source.clone()).into_any_element(),
                cell(&event.count),
                // The message wraps: it is the one cell whose text matters in full.
                div().w_full().whitespace_normal().child(event.message.clone()).into_any_element(),
            ],
            cx,
        )
        .flex_none()
        .min_h(EVENT_ROW_HEIGHT)
        .id(("detail-event", ix));
        Some(row)
    }

    // ----- rendering: states -----

    /// What to show instead of the tabs while there is no object to show.
    fn render_unavailable(&self, cx: &Context<Self>) -> Div {
        let Some(ty) = &self.ty else {
            return error_state(
                "Unknown resource type",
                format!("The server does not offer {}.", self.r.ty),
                Some("Refresh API resources to check again.".into()),
                cx,
            )
            .child(self.back_button());
        };
        let name = &self.r.name;
        match &self.status {
            WatchStatus::Failed(error) => {
                let (title, hint): (&str, Option<SharedString>) = match error.kind {
                    ApiErrorKind::NotFound => {
                        ("Not found", Some(format!("There is no {} named {name}.", ty.kind).into()))
                    }
                    ApiErrorKind::Forbidden => {
                        ("Access denied", Some(format!("You are not allowed to view this {}.", ty.kind).into()))
                    }
                    _ => ("Could not load the object", None),
                };
                let state = error_state(title, error.message.clone(), hint, cx);
                let buttons = h_flex().gap_2().child(self.back_button());
                state.child(if error.kind == ApiErrorKind::NotFound {
                    buttons
                } else {
                    buttons.child(self.retry_button(cx))
                })
            }
            _ if self.resolved && self.deleted => {
                empty_state(IconName::Inbox, "Not found", format!("There is no {} named {name}.", ty.kind), cx)
                    .child(self.back_button())
            }
            WatchStatus::Retrying { error, attempt, .. } => {
                loading_state(format!("Connection problem. Retrying (attempt {attempt})…"), cx)
                    .child(error_text(clip(&error.message, 300), cx).max_w(px(560.)))
            }
            _ => loading_state(format!("Loading {name}…"), cx),
        }
    }
}

impl DetailView {
    /// The page's metrics sections as they are drawn right now (self-test).
    fn metrics_snapshots(&self, page: &Page) -> Vec<MetricsSnapshot> {
        let store = &self.metrics_store;
        let line = |block: &MetricsBlock, line: &kuboid_core::pages::MetricsLine| {
            let view = resolve(line, store, &block.demands);
            MetricsLineSnapshot {
                label: line.label.to_string(),
                usage: view.usage.map(|usage| (usage.cpu_nanos, usage.memory_bytes)),
                reporting: view.reporting,
                history: store.history(&line.series).len(),
            }
        };
        page.sections
            .iter()
            .filter_map(|section| match &section.body {
                SectionBody::Metrics(block) => Some((section, block)),
                _ => None,
            })
            .map(|(section, block)| {
                let phase = block_phase(block, store);
                MetricsSnapshot {
                    section: section.id.to_string(),
                    phase: phase.name(),
                    note: phase_text(&phase, block.problem.as_deref(), now_unix()),
                    demands: block.demands.iter().map(|demand| demand.label()).collect(),
                    polled: self.metrics.as_ref().is_some_and(|lease| !lease.is_paused())
                        && !self.ui.is_collapsed(section),
                    total: line(block, &block.total),
                    lines: block.lines.iter().map(|l| line(block, l)).collect(),
                }
            })
            .collect()
    }
}

impl DetailSelfTest for DetailView {
    fn selftest_snapshot(&self, _cx: &App) -> Option<DetailSnapshot> {
        Some(DetailSnapshot {
            tab: self.tab,
            loaded: self.object.is_some(),
            // Only a document that reflects the current object and options counts.
            yaml_bytes: self.yaml.editor.as_ref().filter(|_| !self.yaml.pending()).map(|_| self.yaml.text.len()),
            events: self.events.loaded.then_some(self.events.rows.len()),
            hide_managed: self.yaml.hide_managed,
            page: self.page.as_ref().map(|page| PageSnapshot {
                source: page.source.to_string(),
                header: page
                    .header
                    .badges
                    .iter()
                    .map(|badge| badge.text.to_string())
                    .chain(page.header.stats.iter().map(|stat| format!("{} {}", stat.label, stat.value)))
                    .collect(),
                sections: page.sections.iter().map(|s| (s.id.to_string(), s.body.kind(), s.body.len())).collect(),
                related: page
                    .sections
                    .iter()
                    .filter_map(|section| match &section.body {
                        SectionBody::Related(view) => {
                            Some((section.id.to_string(), view.state.name(), view.rollup.total, view.rollup.ready))
                        }
                        _ => None,
                    })
                    .collect(),
                diagnostics: page.diagnostics.len(),
                stores: self.resolver.store_count(),
                metrics: self.metrics_snapshots(page),
            }),
        })
    }

    fn selftest_open_related(&mut self, section: &str, index: usize, cx: &mut Context<Self>) -> bool {
        self.open_related_item(section, index, cx)
    }

    fn selftest_page_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        match key {
            "j" => self.move_page_cursor(1, cx),
            "k" => self.move_page_cursor(-1, cx),
            "enter" => return self.confirm_page_cursor(cx),
            _ => return false,
        }
        self.cursor.is_some()
    }
}

impl Focusable for DetailView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DetailView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui_stats::count_render();
        let yaml_tab = self.tab == ObjectTab::Yaml;
        let overview = self.tab == ObjectTab::Overview;
        let content = match &self.page {
            None => self.render_unavailable(cx).into_any_element(),
            Some(page) => v_flex()
                .size_full()
                .child(self.render_tabs(cx))
                .child(div().flex_1().min_h_0().child(match self.tab {
                    ObjectTab::Overview => self.render_page(page, cx).into_any_element(),
                    ObjectTab::Yaml => self.render_yaml(cx).into_any_element(),
                    ObjectTab::Events => self.render_events(cx).into_any_element(),
                    ObjectTab::Logs => {
                        self.logs.clone().map_or_else(|| div().into_any_element(), |logs| logs.into_any_element())
                    }
                }))
                .into_any_element(),
        };
        v_flex()
            .id("detail-pane")
            .track_focus(&self.focus_handle)
            .when(yaml_tab, |pane| pane.key_context(actions::YAML_CONTEXT))
            .size_full()
            .on_action(cx.listener(|this, _: &ToggleManagedFields, window, cx| {
                this.set_hide_managed(!this.yaml.hide_managed, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSecretDecode, window, cx| this.set_decode(!this.yaml.decode, window, cx)),
            )
            .on_action(cx.listener(|this, _: &CopyYaml, window, cx| this.copy_yaml(window, cx)))
            // The editor lets `Copy` through when nothing is selected: copy the whole document.
            .on_action(cx.listener(|this, _: &input::Copy, window, cx| this.copy_yaml(window, cx)))
            // The editor lets `Escape` through when it has nothing to dismiss: hand focus back
            // to the pane so the single-key shortcuts work again.
            .on_action(cx.listener(|this, _: &input::Escape, window, cx| window.focus(&this.focus_handle, cx)))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| this.focus_search(window, cx)))
            // `4` / `l`: a pod's Logs tab. Other objects have none: the key goes on.
            .on_action(cx.listener(|this, _: &ShowLogs, _, cx| {
                if ObjectTab::Logs.applies_to(&this.r.ty) {
                    this.nav.replace(Route::Object { r: this.r.clone(), tab: ObjectTab::Logs }, cx);
                } else {
                    cx.propagate();
                }
            }))
            // The Overview tab's cursor: related rows and links, in page order.
            .when(overview, |pane| {
                pane.on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_page_cursor(1, cx)))
                    .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_page_cursor(-1, cx)))
                    .on_action(cx.listener(|this, _: &Confirm, _, cx| {
                        if !this.confirm_page_cursor(cx) {
                            cx.propagate();
                        }
                    }))
                    .on_action(cx.listener(|this, _: &Cancel, _, cx| {
                        // With no cursor to clear, escape is the workspace's "go back".
                        if this.cursor.take().is_some() {
                            cx.notify();
                        } else {
                            cx.propagate();
                        }
                    }))
            })
            .child(self.render_header(cx))
            .children(self.render_banners(cx))
            .child(div().flex_1().min_h_0().child(content))
    }
}

// ----- free helpers -----

fn copy_text(text: String, what: &str, window: &mut Window, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    window.push_notification(format!("Copied {what}"), cx);
}

/// `text` cut to at most `max` bytes on a character boundary, with an ellipsis.
fn clip(text: &str, max: usize) -> SharedString {
    if text.len() <= max {
        return SharedString::from(text.to_owned());
    }
    let end = (0..=max).rev().find(|ix| text.is_char_boundary(*ix)).unwrap_or(0);
    format!("{}…", &text[..end]).into()
}

fn format_bytes(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.),
    }
}

/// Link-coloured, underlined on hover.
fn clickable(id: impl Into<ElementId>, content: Div, cx: &App) -> Stateful<Div> {
    content.id(id).text_color(cx.theme().link).cursor_pointer().hover(|style| style.underline())
}

fn banner(tone: Tone, title: impl Into<SharedString>, detail: Option<SharedString>, cx: &App) -> Div {
    h_flex()
        .flex_none()
        .mx_4()
        .mb_2()
        .px_3()
        .py_1p5()
        .gap_2()
        .rounded(cx.theme().radius)
        .bg(tone_bg(tone, cx))
        .text_sm()
        .child(Icon::new(IconName::TriangleAlert).small().text_color(tone_color(tone, cx)))
        .child(div().flex_none().font_weight(FontWeight::MEDIUM).child(title.into()))
        .children(detail.map(|detail| {
            div().flex_1().min_w_0().truncate().text_xs().text_color(cx.theme().muted_foreground).child(detail)
        }))
}

fn table_cells(columns: Columns, cells: impl IntoIterator<Item = AnyElement>) -> impl Iterator<Item = Div> {
    columns.iter().zip(cells).map(|((_, width), cell)| match width {
        Some(width) => div().w(px(*width)).flex_none().overflow_hidden().child(cell),
        None => div().flex_1().min_w_0().child(cell),
    })
}

fn table_header(columns: Columns, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .w_full()
        .gap_3()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .children(table_cells(columns, columns.iter().map(|(title, _)| div().child(*title).into_any_element())))
}

fn table_row(columns: Columns, cells: Vec<AnyElement>, cx: &App) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap_3()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(cx.theme().border.opacity(0.5))
        .text_sm()
        .children(table_cells(columns, cells))
}

/// Picks the columns the Events tab shows out of the server's table, by header.
fn event_rows(columns: &[ColumnDef], rows: &[Row], now: i64) -> Vec<EventRow> {
    let index = |name: &str| columns.iter().position(|c| c.name.eq_ignore_ascii_case(name));
    let (last_seen, kind, reason, source, count, message) =
        (index("Last Seen"), index("Type"), index("Reason"), index("Source"), index("Count"), index("Message"));
    rows.iter()
        .map(|row| {
            let cell = |ix: Option<usize>| ix.and_then(|ix| row.cells.get(ix));
            let text = |ix: Option<usize>| -> SharedString {
                cell(ix).map(|c| cell_text(c, now).into_owned()).unwrap_or_default().into()
            };
            let kind = text(kind);
            let tone = match &*kind {
                "Warning" => Tone::Warn,
                "Normal" => Tone::Neutral,
                _ => Tone::Info,
            };
            EventRow {
                last_seen: match cell(last_seen) {
                    Some(Cell::Time(unix)) => Some(*unix),
                    _ => row.created,
                },
                kind: EventKind { text: kind, tone },
                reason: text(reason),
                source: text(source),
                count: text(count),
                message: text(message),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The regression: every object update replaced the whole editor document, up to 60 times
    /// a second. Updates now wait out the interval; what the user asks for does not.
    #[test]
    fn object_updates_replace_the_document_at_most_once_per_interval() {
        let now = Instant::now();
        let ago = |ms: u64| now.checked_sub(Duration::from_millis(ms));
        assert_eq!(yaml_wait(false, None, now), Duration::ZERO, "nothing shown yet");
        assert_eq!(yaml_wait(false, ago(0), now), YAML_REPLACE_INTERVAL);
        assert_eq!(yaml_wait(false, ago(100), now), YAML_REPLACE_INTERVAL - Duration::from_millis(100));
        assert_eq!(yaml_wait(false, ago(5_000), now), Duration::ZERO, "a quiet object updates at once");
        assert_eq!(yaml_wait(true, ago(0), now), Duration::ZERO, "a toggled option is not made to wait");
    }

    #[test]
    fn the_document_follows_the_options() {
        let object = KubeObject::new(serde_json::json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "settings", "managedFields": [{"manager": "kubectl"}]},
            "data": {"a": "1", "b": "2"}
        }));
        let (hidden, hidden_lines) =
            yaml_document(&object, YamlOptions { hide_managed_fields: true, decode_secrets: false });
        let (full, full_lines) = yaml_document(&object, YamlOptions::default());
        assert!(!hidden.contains("managedFields") && full.contains("managedFields"));
        assert_eq!(hidden_lines, hidden.lines().count());
        assert!(full_lines > hidden_lines && hidden.contains("name: settings"));
    }

    #[test]
    fn a_document_being_generated_is_pending() {
        let mut yaml = YamlState::default();
        assert!(!yaml.pending());
        yaml.dirty = true;
        assert!(yaml.pending());
        yaml.dirty = false;
        yaml.task = Some(Task::ready(()));
        assert!(yaml.pending(), "until the generation has been applied");
    }
}
