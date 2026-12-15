//! The object pane (Overview / YAML / Events tabs).
//!
//! Fed by `Session::watch_object`, never by table rows: the pane is live, survives deletion of
//! the object (the last known state stays visible under a banner) and works for deep links.
//!
//! * Object updates are parsed once into a [`Summary`]; rendering never walks the JSON.
//! * YAML is generated only while the YAML tab is shown, on the background executor, and the
//!   editor text is replaced only when it actually changed (restoring the scroll offset and
//!   selection) and at most every [`YAML_REPLACE_INTERVAL`] while the object keeps changing.
//! * Events are fetched when the Events tab opens and every 15 s while it stays open.

#[path = "detail_summary.rs"]
mod summary;

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, ElementId, Entity, FocusHandle, Focusable,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, UniformListScrollHandle, Window, div, px,
    uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::clipboard::Clipboard;
use gpui_component::input::{self, Editor, EditorState};
use gpui_component::switch::Switch;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex};
use kuboid_core::dashboard::Tone;
use kuboid_core::format::{age_refresh_interval, cell_text};
use kuboid_core::object::{KubeObject, ObjectEvent, YamlOptions, to_yaml};
use kuboid_core::types::{ApiError, ApiErrorKind, Cell, ColumnDef, ObjectRef, ResourceType, Row, WatchStatus};

use self::summary::{Badge, Link, Summary, summarize};
use crate::actions::{self, CopyYaml, FocusSearch, ToggleManagedFields, ToggleSecretDecode, keys};
use crate::components::{
    age_text, empty_state, error_state, error_text, kbd, kv_chip, loading_state, mono, now_unix, section_label,
    spinner, status_dot, tone_badge, tooltip, tooltip_with_key,
};
use crate::nav::{ConnState, Navigator, ObjectTab, PaneStatus, Route};
use crate::selftest::{DetailSelfTest, DetailSnapshot};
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
const CONTAINER_COLUMNS: Columns = &[
    ("Name", Some(170.)),
    ("Image", None),
    ("State", Some(200.)),
    ("Ready", Some(52.)),
    ("Restarts", Some(64.)),
    ("Last termination", Some(230.)),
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

struct EventRow {
    last_seen: Option<i64>,
    kind: Badge,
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

#[derive(Clone, Copy, PartialEq)]
enum Pairs {
    Labels,
    Annotations,
}

impl Pairs {
    fn id(self) -> &'static str {
        match self {
            Pairs::Labels => "label",
            Pairs::Annotations => "annotation",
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
    summary: Option<Summary>,
    deleted: bool,
    /// The watch has reported the object or its absence at least once.
    resolved: bool,
    status: WatchStatus,
    now: i64,

    labels_expanded: bool,
    annotations_expanded: bool,
    yaml: YamlState,
    events: EventsState,
    events_scroll: UniformListScrollHandle,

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
        let subscription = cx.subscribe_in(&session, window, |this, _, event: &SessionEvent, window, cx| {
            if matches!(event, SessionEvent::TypesChanged) {
                this.types_changed(window, cx);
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
            summary: None,
            deleted: false,
            resolved: false,
            status: WatchStatus::Listing,
            now: now_unix(),
            labels_expanded: false,
            annotations_expanded: false,
            yaml: YamlState { hide_managed: true, ..YamlState::default() },
            events: EventsState::default(),
            events_scroll: UniformListScrollHandle::new(),
            watch: None,
            events_task: None,
            ticker: None,
            _subscriptions: vec![subscription],
        };
        this.start_watch(window, cx);
        this
    }

    /// Called by the workspace when the route's tab changes (keys `1`/`2`/`3`/`y`, back and
    /// forward, or this pane's own `nav.replace(Route::Object { r, tab })`). Does not navigate.
    pub fn set_tab(&mut self, tab: ObjectTab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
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
        self.watch = Some(cx.spawn_in(window, async move |this, cx| {
            while let Some(first) = watch.next().await {
                let mut events = vec![first];
                events.extend(std::iter::from_fn(|| watch.try_next()));
                // Through the task's own window: `update_in` needs the entity to have been
                // rendered already, which the first event can beat.
                let applied = cx.update(|window, cx| this.update(cx, |this, cx| this.apply(events, window, cx)));
                if !matches!(applied, Ok(Ok(()))) {
                    break;
                }
                cx.background_executor().timer(FRAME).await;
            }
        }));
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
            self.rebuild_summary(cx);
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

    fn rebuild_summary(&mut self, cx: &App) {
        self.summary = self.object.as_ref().map(|object| summarize(object, &self.r, self.session.read(cx).types()));
    }

    /// Discovery was refreshed: owner links may resolve now, and a missing type may be back.
    fn types_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ty.is_none() {
            self.ty = self.session.read(cx).type_by_key(&self.r.ty).cloned();
            self.start_watch(window, cx);
        }
        self.rebuild_summary(cx);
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
            ObjectTab::Overview => self.summary.as_ref().and_then(|s| s.youngest),
            ObjectTab::Events => self.events.rows.first().and_then(|row| row.last_seen),
            ObjectTab::Yaml => None,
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
        self.yaml.task = Some(cx.spawn_in(window, async move |this, cx| {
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
            // Through the task's own window, like the object watch.
            cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.yaml.task = None;
                    this.yaml.urgent = false;
                    // An option toggled meanwhile replaced this task; a newer object did not.
                    if options == this.yaml_options() {
                        this.show_yaml(text, lines, window, cx);
                    }
                    this.sync_yaml(window, cx);
                    cx.notify();
                })
                .ok();
            })
            .ok();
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

    /// A name that navigates to its object when the target is known.
    fn link(&self, id: impl Into<ElementId>, link: &Link, cx: &App) -> AnyElement {
        let text = div().font_family(mono(cx)).child(link.text.clone());
        match &link.target {
            Some(target) => {
                let (nav, target) = (self.nav.clone(), target.clone());
                clickable(id, text, cx).on_click(move |_, _, cx| nav.open_object(target.clone(), cx)).into_any_element()
            }
            None => text.into_any_element(),
        }
    }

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
        let summary = self.summary.as_ref();
        let (nav, table) = (self.nav.clone(), Route::Table(self.r.ty.clone()));
        let kind: SharedString = match (summary, &self.ty) {
            (Some(s), _) if !s.kind.is_empty() => format!("{} · {}", s.kind, s.api_version).into(),
            (_, Some(ty)) => format!("{} · {}", ty.kind, ty.key.api_version()).into(),
            _ => self.r.ty.to_string().into(),
        };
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
                        .on_click(move |_, _, cx| nav.navigate(table.clone(), cx))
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
                    .children(
                        summary.into_iter().flat_map(|s| &s.badges).map(|b| tone_badge(b.text.clone(), b.tone, cx)),
                    )
                    .children(summary.and_then(|s| s.deleting).map(|_| {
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
    }

    fn header_namespace(&self, cx: &App) -> Option<Div> {
        let fallback;
        let link = match self.summary.as_ref().and_then(|s| s.namespace.as_ref()) {
            Some(link) => link,
            None => {
                let namespace = self.r.namespace.as_ref()?;
                fallback = Link { text: SharedString::from(namespace.clone()), target: None };
                &fallback
            }
        };
        Some(h_flex().gap_1p5().child("·").child("in").child(self.link("detail-header-namespace", link, cx)))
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
        banners
    }

    fn render_tabs(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let (nav, r) = (self.nav.clone(), self.r.clone());
        let selected = ObjectTab::ALL.iter().position(|tab| *tab == self.tab).unwrap_or(0);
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
                        if let Some(tab) = ObjectTab::ALL.get(*ix) {
                            nav.replace(Route::Object { r: r.clone(), tab: *tab }, cx);
                        }
                    })
                    .children(ObjectTab::ALL.map(|tab| Tab::new().label(tab.label()))),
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
                    .tooltip(tooltip_with_key("Switch tabs; jump to YAML", keys::YAML)),
            )
    }

    // ----- rendering: Overview tab -----

    fn render_overview(&self, summary: &Summary, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let dash = || div().text_color(muted).child("-");
        let mono_value = |text: &SharedString| div().font_family(mono(cx)).child(text.clone());
        let optional = |text: &Option<SharedString>| text.as_ref().map_or_else(dash, mono_value);

        let mut grid = v_flex()
            .gap_2()
            .text_sm()
            .child(field("Age", age_text("detail-age", summary.created, self.now), cx))
            .children(
                summary.namespace.as_ref().map(|ns| field("Namespace", self.link("detail-namespace", ns, cx), cx)),
            )
            .child(field("UID", optional(&summary.uid), cx))
            .child(field("Resource version", optional(&summary.resource_version), cx));

        if let Some(pod) = &summary.pod {
            let linked = |id: &'static str, link: &Option<Link>| match link {
                Some(link) => self.link(id, link, cx),
                None => dash().into_any_element(),
            };
            grid = grid
                .child(field("Node", linked("detail-node", &pod.node), cx))
                .child(field("Pod IP", optional(&pod.pod_ip), cx))
                .child(field("QoS class", optional(&pod.qos), cx))
                .child(field("Service account", linked("detail-service-account", &pod.service_account), cx));
        }

        grid = grid.child(field("Labels", self.render_pairs(Pairs::Labels, &summary.labels, cx), cx)).child(field(
            "Annotations",
            self.render_pairs(Pairs::Annotations, &summary.annotations, cx),
            cx,
        ));

        if !summary.owners.is_empty() {
            let label = if summary.owners.len() == 1 { "Owner" } else { "Owners" };
            let owners = v_flex().gap_1().children(summary.owners.iter().enumerate().map(|(ix, owner)| {
                h_flex()
                    .gap_1p5()
                    .child(div().text_color(muted).child(owner.kind.clone()))
                    .child(self.link(("detail-owner", ix), &owner.link, cx))
                    .children(owner.controller.then(|| tone_badge("controller", Tone::Neutral, cx)))
            }));
            grid = grid.child(field(label, owners, cx));
        }
        if !summary.finalizers.is_empty() {
            let finalizers = h_flex().flex_wrap().gap_1().children(
                summary.finalizers.iter().map(|f| tone_badge(f.clone(), Tone::Neutral, cx).font_family(mono(cx))),
            );
            grid = grid.child(field("Finalizers", finalizers, cx));
        }

        let mut body = v_flex().p_4().gap_5().child(grid);

        if let Some(pod) = summary.pod.as_ref().filter(|pod| !pod.containers.is_empty()) {
            let rows = pod.containers.iter().enumerate().map(|(ix, c)| {
                let name = h_flex()
                    .gap_1()
                    .child(div().min_w_0().truncate().font_family(mono(cx)).child(c.name.clone()))
                    .children(c.init.then(|| tone_badge("init", Tone::Neutral, cx)));
                let image = div()
                    .id(("detail-image", ix))
                    .truncate()
                    .font_family(mono(cx))
                    .child(c.image.clone())
                    .tooltip(tooltip(c.image.clone()));
                let ready = match c.ready {
                    Some(true) => div().child("Yes"),
                    Some(false) => div().text_color(tone_color(Tone::Warn, cx)).child("No"),
                    None => dash(),
                };
                let last = match &c.last_termination {
                    Some(reason) => h_flex().gap_1p5().child(div().min_w_0().truncate().child(reason.clone())).child(
                        age_text(("detail-last-termination", ix), c.last_terminated_at, self.now)
                            .flex_none()
                            .text_color(muted),
                    ),
                    None => dash(),
                };
                table_row(
                    CONTAINER_COLUMNS,
                    vec![
                        name.into_any_element(),
                        image.into_any_element(),
                        h_flex().child(tone_badge(c.state.text.clone(), c.state.tone, cx)).into_any_element(),
                        ready.into_any_element(),
                        div().child(SharedString::from(c.restarts.to_string())).into_any_element(),
                        last.into_any_element(),
                    ],
                    cx,
                )
            });
            body = body.child(section("Containers", cx).child(table_header(CONTAINER_COLUMNS, cx)).children(rows));
        }

        if !summary.conditions.is_empty() {
            let rows = summary.conditions.iter().enumerate().map(|(ix, c)| {
                table_row(
                    CONDITION_COLUMNS,
                    vec![
                        div().child(c.ty.clone()).into_any_element(),
                        h_flex().child(tone_badge(c.status.text.clone(), c.status.tone, cx)).into_any_element(),
                        div().child(c.reason.clone()).into_any_element(),
                        div().text_color(muted).child(c.message.clone()).into_any_element(),
                        age_text(("detail-condition", ix), c.transitioned, self.now).into_any_element(),
                    ],
                    cx,
                )
            });
            body = body.child(section("Conditions", cx).child(table_header(CONDITION_COLUMNS, cx)).children(rows));
        }

        for (title, fields) in [("Spec", &summary.spec), ("Status", &summary.status)] {
            if !fields.is_empty() {
                let list = v_flex().gap_1().text_sm().children(fields.iter().map(|(key, value)| {
                    h_flex()
                        .items_start()
                        .gap_3()
                        .child(div().w(px(220.)).flex_none().truncate().text_color(muted).child(key.clone()))
                        .child(div().flex_1().min_w_0().font_family(mono(cx)).child(clip(value, 400)))
                }));
                body = body.child(section(title, cx).child(list));
            }
        }

        div().id("detail-overview").size_full().overflow_y_scroll().child(body)
    }

    /// Labels or annotations: a few chips, or the full two-column list when expanded. Clicking
    /// an entry copies `key=value`.
    fn render_pairs(&self, which: Pairs, pairs: &[(SharedString, SharedString)], cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if pairs.is_empty() {
            return div().text_color(theme.muted_foreground).child("-").into_any_element();
        }
        let expanded = match which {
            Pairs::Labels => self.labels_expanded,
            Pairs::Annotations => self.annotations_expanded,
        };
        let copy = |key: &SharedString, value: &SharedString| {
            let (text, what) = (format!("{key}={value}"), key.clone());
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| copy_text(text.clone(), &what, window, cx)
        };
        let toggle = (pairs.len() > INLINE_CHIPS || expanded).then(|| {
            let label: SharedString =
                if expanded { "Show fewer".into() } else { format!("View all ({})", pairs.len()).into() };
            Button::new((which.id(), usize::MAX)).label(label).xsmall().ghost().on_click(cx.listener(
                move |this, _, _, cx| {
                    match which {
                        Pairs::Labels => this.labels_expanded = !this.labels_expanded,
                        Pairs::Annotations => this.annotations_expanded = !this.annotations_expanded,
                    }
                    cx.notify();
                },
            ))
        });

        if !expanded {
            return h_flex()
                .flex_wrap()
                .gap_1()
                .children(pairs.iter().take(INLINE_CHIPS).enumerate().map(|(ix, (key, value))| {
                    div()
                        .id((which.id(), ix))
                        .cursor_pointer()
                        .child(kv_chip(key, value, CHIP_WIDTH, cx))
                        .tooltip(tooltip(clip(&format!("{key}={value}"), 600)))
                        .on_click(copy(key, value))
                }))
                .children(toggle)
                .into_any_element();
        }

        let hover = theme.list_hover;
        let rows = pairs.iter().enumerate().map(|(ix, (key, value))| {
            h_flex()
                .id((which.id(), ix))
                .items_start()
                .gap_3()
                .px_2()
                .py_0p5()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .font_family(mono(cx))
                .text_xs()
                .child(div().w(px(300.)).flex_none().text_color(theme.muted_foreground).child(key.clone()))
                .child(div().flex_1().min_w_0().child(clip(value, 2000)))
                .tooltip(tooltip("Click to copy key=value"))
                .on_click(copy(key, value))
        });
        v_flex()
            .gap_1()
            .child(
                v_flex()
                    .id((which.id(), usize::MAX - 1))
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.radius)
                    .p_1()
                    .children(rows),
            )
            .children(toggle.map(|toggle| h_flex().child(toggle)))
            .into_any_element()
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
            v_flex().size_full().px_2().child(table_header(EVENT_COLUMNS, cx)).child(
                uniform_list(
                    "detail-events",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.filter_map(|ix| this.render_event_row(ix, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.events_scroll)
                .flex_1()
                .min_h_0(),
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
                cell(&event.message),
            ],
            cx,
        )
        .h(EVENT_ROW_HEIGHT)
        .py_0()
        .items_center()
        .id(("detail-event", ix));
        Some(if event.message.is_empty() { row } else { row.tooltip(tooltip(clip(&event.message, 800))) })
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

impl DetailSelfTest for DetailView {
    fn selftest_snapshot(&self, _cx: &App) -> Option<DetailSnapshot> {
        Some(DetailSnapshot {
            tab: self.tab,
            loaded: self.object.is_some(),
            // Only a document that reflects the current object and options counts.
            yaml_bytes: self.yaml.editor.as_ref().filter(|_| !self.yaml.pending()).map(|_| self.yaml.text.len()),
            events: self.events.loaded.then_some(self.events.rows.len()),
            hide_managed: self.yaml.hide_managed,
        })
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
        let content = match &self.summary {
            None => self.render_unavailable(cx).into_any_element(),
            Some(summary) => v_flex()
                .size_full()
                .child(self.render_tabs(cx))
                .child(div().flex_1().min_h_0().child(match self.tab {
                    ObjectTab::Overview => self.render_overview(summary, cx).into_any_element(),
                    ObjectTab::Yaml => self.render_yaml(cx).into_any_element(),
                    ObjectTab::Events => self.render_events(cx).into_any_element(),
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

fn field(label: &'static str, value: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .items_start()
        .gap_3()
        .child(div().w(FIELD_LABEL_WIDTH).flex_none().text_color(cx.theme().muted_foreground).child(label))
        .child(div().flex_1().min_w_0().child(value))
}

fn section(title: &'static str, cx: &App) -> Div {
    v_flex().gap_1().child(section_label(title, cx).pb_1())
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
                kind: Badge { text: kind, tone },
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
