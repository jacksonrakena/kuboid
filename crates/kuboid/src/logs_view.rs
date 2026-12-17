// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! The Logs tab of a pod's object pane.
//!
//! The engine (`kuboid_core::logs`) streams, stores and filters; this view draws what is on
//! screen and turns clicks into engine calls. The pieces that decide what a row, a chip or
//! the status line say are in [`format`] and are tested without a window.
//!
//! # What a frame costs
//!
//! * The list is a `uniform_list`: it asks for the rows in the viewport and no others, so a
//!   frame costs the same with 200 lines held as with 200,000.
//! * A row is formatted (JSON taken apart, timestamp written, matches found) the first time
//!   it is shown and kept, by line id, for as long as it stays on screen: [`RowCache`] holds
//!   the rows of the last frame and nothing else. At most [`MAX_ROW_BYTES`] of a line go into
//!   its row, so a 64 KiB line costs what a short one does.
//! * The engine signals changes at most about 25 times a second; this view repaints at most
//!   once per [`NOTIFY_INTERVAL`] however many signals there are.
//! * Typing in the filter waits [`FILTER_DEBOUNCE`] and then hands the filter to the engine,
//!   which rebuilds the visible rows on its own threads; the old rows stay until it is done.
//! * Copying and saving read the lines on the background executor.
//!
//! # Wrap
//!
//! Rows are of uniform height. The variable-height virtual list of gpui-component wants the
//! size of every item up front and re-derives its layout when they change, which is work
//! proportional to the lines held on every flush. So Wrap gives every row [`WRAP_LINES`]
//! visual lines instead, and the detail panel (click a row, or `enter`) shows the whole
//! line, wrapped, pretty-printed and with the rest of its record.
//!
//! # Lifetime
//!
//! The view owns the engine's `LogSession`. The object pane keeps the view only while the
//! Logs tab is shown, so leaving the tab, the object or the pane drops the session and with
//! it every stream. What the toolbar was set to is kept per tab and pod in [`LogsStates`], so
//! a pane that is rebuilt (navigation, back and forward) comes back as it was left.

#[path = "logs_format.rs"]
mod format;
#[path = "logs_scroll.rs"]
mod scroll;

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, ClipboardItem, Context, Div, Entity, FocusHandle, Focusable, Global,
    HighlightStyle, Hsla, InteractiveElement as _, IntoElement, KeyBinding, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, NoAction, ParentElement as _, Pixels, Render, ScrollEvent, ScrollStrategy,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, StyledText, Subscription, Task,
    UniformListScrollHandle, Window, actions, div, hsla, point, px, uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{self, Editor, EditorState, Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::scroll::Scrollbar;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use kuboid_core::dashboard::Tone;
use kuboid_core::format::local_utc_offset;
use kuboid_core::logs::{
    ContainerSelection, ContainerStatus, ExportOptions, Level, LineId, LogFilter, LogOptions, LogProblem, LogRow,
    LogSession, LogSnapshot, LogStats, LogView, PodStatus, RowKind, StreamState, TextMode, TimestampStyle,
};
use kuboid_core::types::ObjectRef;

use self::format::{
    Blocker, Empty, LEVEL_CHOICES, MAX_ROW_BYTES, MAX_TAG_CHARS, Paint, Record, SpanKind, StatusInput, Tail, TimeMode,
    WRAP_LINES, blocker, chip_state, chip_tooltip, container_hue, container_notice, container_tag, detail_capped_note,
    detail_copied, empty_reason, export_file_name, full_time, level_filter_label, level_label, level_tone, paint_runs,
    record_at, row_text, selected_count, solo_container, status_parts, step_cursor, toggle_container, write_time,
};
use self::scroll::{Painted, Scroll, Viewport};
use crate::actions::{Cancel, Confirm, FocusSearch, SelectNext, SelectPrev, WORKSPACE_CONTEXT};
use crate::components::{
    empty_state, error_state, error_text, group_digits, kbd, loading_state, mono, now_unix, spinner, status_dot,
    tooltip,
};
use crate::nav::{Navigator, TabId};
use crate::session_state::ClusterSession;
use crate::stores::ui_stats;
use crate::theme::tone_color;

actions!(
    kuboid_logs,
    [
        /// Switch a pod's object pane to its Logs tab (`4`, `l`).
        ShowLogs,
        /// Follow new lines, or stop following (`f`).
        ToggleFollow,
        /// Give rows several visual lines (`w`).
        ToggleWrap,
        /// Show JSON lines as message and fields (`p`).
        TogglePretty,
        /// Local time, UTC, age, none (`t`).
        CycleTimestamps,
        /// Scroll to the newest line and follow (`end`, `shift-g`).
        JumpToLatest,
        /// Scroll to the oldest line held (`home`, `g`).
        JumpToOldest,
        /// Go to the next search match (`n`).
        NextMatch,
        /// Go to the previous search match (`shift-n`).
        PrevMatch,
        /// Copy the selected lines as they were written (`cmd-c`).
        CopyLines,
    ]
);

/// Key context of the Logs tab.
pub const LOGS_CONTEXT: &str = "LogsTab";

/// Least time between two repaints caused by new lines.
const NOTIFY_INTERVAL: Duration = Duration::from_millis(40);
/// How long typing in the filter has to pause before the filter is applied.
const FILTER_DEBOUNCE: Duration = Duration::from_millis(150);
const FONT_SIZE: Pixels = px(12.);
const LINE_HEIGHT: Pixels = px(18.);
const DETAIL_HEIGHT: Pixels = px(260.);
/// Pods whose toolbar state is remembered.
const MAX_SAVED: usize = 64;
/// Container notices shown before "and N more".
const MAX_NOTICES: usize = 3;

/// Installs the Logs tab's shortcuts. Call after `actions::bind_keys`.
pub fn bind_keys(cx: &mut App) {
    let logs = Some(LOGS_CONTEXT);
    let mut bindings = vec![
        KeyBinding::new("cmd-c", CopyLines, logs),
        KeyBinding::new("end", JumpToLatest, logs),
        KeyBinding::new("home", JumpToOldest, logs),
    ];
    // Single keys, each masked while typing (see `actions::bind_keys`).
    let mut single = |key: &'static str, binding: KeyBinding| {
        bindings.push(binding);
        bindings.push(KeyBinding::new(key, NoAction, Some("Input")));
    };
    single("4", KeyBinding::new("4", ShowLogs, Some(WORKSPACE_CONTEXT)));
    single("l", KeyBinding::new("l", ShowLogs, Some(WORKSPACE_CONTEXT)));
    single("f", KeyBinding::new("f", ToggleFollow, logs));
    single("w", KeyBinding::new("w", ToggleWrap, logs));
    single("p", KeyBinding::new("p", TogglePretty, logs));
    single("t", KeyBinding::new("t", CycleTimestamps, logs));
    single("n", KeyBinding::new("n", NextMatch, logs));
    single("shift-n", KeyBinding::new("shift-n", PrevMatch, logs));
    single("g", KeyBinding::new("g", JumpToOldest, logs));
    single("shift-g", KeyBinding::new("shift-g", JumpToLatest, logs));
    cx.bind_keys(bindings);
}

// ----- what is remembered -----

/// Everything the toolbar is set to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LogsPrefs {
    pub selection: ContainerSelection,
    pub text: String,
    pub mode: TextMode,
    pub regex: bool,
    pub case_sensitive: bool,
    pub min_level: Option<Level>,
    pub hide_unknown: bool,
    /// The user wants new lines followed (scrolling up only pauses that).
    pub follow: bool,
    pub wrap: bool,
    pub pretty: bool,
    pub time: TimeMode,
    /// Read what each container wrote before its last restart.
    pub previous: bool,
    pub tail: Tail,
}

impl Default for LogsPrefs {
    fn default() -> Self {
        Self {
            selection: ContainerSelection::All,
            text: String::new(),
            mode: TextMode::Filter,
            regex: false,
            case_sensitive: false,
            min_level: None,
            hide_unknown: false,
            follow: true,
            wrap: false,
            pretty: true,
            time: TimeMode::default(),
            previous: false,
            tail: Tail::default(),
        }
    }
}

impl LogsPrefs {
    fn filter(&self) -> LogFilter {
        LogFilter {
            text: self.text.clone(),
            mode: self.mode,
            regex: self.regex,
            case_sensitive: self.case_sensitive,
            min_level: self.min_level,
            hide_unknown_level: self.hide_unknown && self.min_level.is_some(),
        }
    }

    /// How the engine is asked to read: these cannot change while a session runs.
    fn options(&self) -> LogOptions {
        LogOptions {
            tail_lines: self.tail.lines(),
            previous: self.previous,
            containers: self.selection.clone(),
            deselect_grace: deselect_grace(),
            ..LogOptions::default()
        }
    }

    fn filter_active(&self) -> bool {
        !self.text.is_empty() || self.min_level.is_some()
    }

    /// What a pod opened for the first time starts with: how lines are shown carries over
    /// from the pod looked at last; what is about one pod (its containers, a search, its
    /// previous instance) does not.
    fn for_another_pod(&self) -> LogsPrefs {
        LogsPrefs { wrap: self.wrap, pretty: self.pretty, time: self.time, tail: self.tail, ..LogsPrefs::default() }
    }
}

/// How long a container that is no longer read (deselected, or its app tab in the
/// background) keeps its stream: `KUBOID_LOGS_GRACE_MS` when set, short in the self-test
/// (which waits for a background tab's streams to close), the engine's own otherwise.
fn deselect_grace() -> Duration {
    std::env::var("KUBOID_LOGS_GRACE_MS").ok().and_then(|value| value.parse().ok()).map_or_else(
        || if crate::selftest::enabled() { Duration::from_secs(1) } else { LogOptions::default().deselect_grace },
        Duration::from_millis,
    )
}

/// The toolbar state of every pod whose logs were shown, by tab: a pane rebuilt by
/// navigation restores from here. Kept for the run of the app, for the last
/// [`MAX_SAVED`] pods.
#[derive(Default)]
struct LogsStates {
    /// Oldest first.
    saved: VecDeque<(TabId, ObjectRef, LogsPrefs)>,
    /// What was set last, in any tab.
    last: Option<LogsPrefs>,
}

impl Global for LogsStates {}

impl LogsStates {
    fn get(&self, tab: TabId, pod: &ObjectRef) -> LogsPrefs {
        let saved = self.saved.iter().find(|(owner, r, _)| *owner == tab && r == pod).map(|(_, _, prefs)| prefs);
        match (saved, &self.last) {
            (Some(prefs), _) => prefs.clone(),
            (None, Some(last)) => last.for_another_pod(),
            (None, None) => LogsPrefs::default(),
        }
    }

    fn put(&mut self, tab: TabId, pod: &ObjectRef, prefs: &LogsPrefs) {
        self.saved.retain(|(owner, r, _)| !(*owner == tab && r == pod));
        self.saved.push_back((tab, pod.clone(), prefs.clone()));
        while self.saved.len() > MAX_SAVED {
            self.saved.pop_front();
        }
        self.last = Some(prefs.clone());
    }
}

/// The tab closed, or let go of its cluster: what its Logs tabs were set to goes with it (a pod
/// of the same namespace and name on the next cluster is another pod). The settings used last,
/// which every new Logs tab starts from, stay.
pub(crate) fn forget_tab(tab: TabId, cx: &mut App) {
    if cx.has_global::<LogsStates>() {
        cx.global_mut::<LogsStates>().saved.retain(|(owner, _, _)| *owner != tab);
    }
}

// ----- the engine session -----

static LIVE_SESSIONS: AtomicUsize = AtomicUsize::new(0);

/// Log sessions held by Logs tabs right now: one per tab showing logs, none once every such
/// tab has been left.
pub(crate) fn live_sessions() -> usize {
    LIVE_SESSIONS.load(Ordering::Relaxed)
}

/// One engine session and what belongs to it. Dropping it closes every stream.
struct Stream {
    logs: LogSession,
    view: LogView,
    /// Turns the engine's change signals into repaints.
    _pump: Task<()>,
}

impl Stream {
    fn open(session: &Entity<ClusterSession>, pod: &ObjectRef, prefs: &LogsPrefs, cx: &mut Context<LogsView>) -> Self {
        let logs = session.read(cx).session().pod_logs(pod, prefs.options());
        let view = logs.view();
        let mut updates = logs.updates();
        let pump = cx.spawn(async move |this, cx| {
            // Once before waiting: what the engine found out before `updates` was made is
            // not signalled again.
            loop {
                if this.update(cx, |this, cx| this.changed(cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(NOTIFY_INTERVAL).await;
                if !updates.changed().await {
                    break;
                }
            }
        });
        LIVE_SESSIONS.fetch_add(1, Ordering::Relaxed);
        Self { logs, view, _pump: pump }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        LIVE_SESSIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

// ----- rows -----

/// A line, findable again after the rows around it have changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    id: LineId,
    timestamp: i64,
}

impl Mark {
    fn of(row: &LogRow<'_>) -> Self {
        Self { id: row.id, timestamp: row.timestamp }
    }

    /// The row the line is at now, or where it would be by its time when it is no longer
    /// shown. Two binary searches. For where the viewport is and what counts as new; never
    /// for what the user picked (see [`selection_rows`]).
    fn locate(self, snapshot: &LogSnapshot<'_>) -> usize {
        let at = snapshot.find_row(self.id).unwrap_or_else(|| snapshot.row_at_time(self.timestamp));
        at.min(snapshot.len().saturating_sub(1))
    }

    /// The row the line is at now, if it is shown: that line and no other.
    fn find(self, snapshot: &LogSnapshot<'_>) -> Option<usize> {
        snapshot.find_row(self.id)
    }
}

/// The rows a selection from one line to another covers now, both included, in either
/// order. `None` when nothing of it is shown.
///
/// A selection is the lines the user picked. An end that is no longer shown (evicted, or
/// filtered out) is therefore not replaced by a neighbour: the range then starts at the first
/// row at or after that end's time, or stops at the last row at or before it, and is empty
/// when the two cross. A single line that is not shown selects nothing.
fn selection_rows(snapshot: &LogSnapshot<'_>, anchor: Mark, head: Mark) -> Option<(usize, usize)> {
    let (anchor_at, head_at) = (anchor.find(snapshot), head.find(snapshot));
    if let (Some(anchor_at), Some(head_at)) = (anchor_at, head_at) {
        return Some((anchor_at.min(head_at), anchor_at.max(head_at)));
    }
    if anchor == head {
        return None;
    }
    let (first, last) = if anchor.timestamp <= head.timestamp { (anchor, head) } else { (head, anchor) };
    let from = first.find(snapshot).unwrap_or_else(|| snapshot.row_at_time(first.timestamp));
    let to = match last.find(snapshot) {
        Some(at) => at,
        None => snapshot.row_at_time(last.timestamp.saturating_add(1)).checked_sub(1)?,
    };
    (from <= to).then_some((from, to))
}

/// What a row's element is called: the line, not its place in the list. GPUI keeps hover and
/// click state by element id, and a row's index changes under the cursor whenever older
/// lines are evicted.
fn row_key(id: LineId) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut hasher);
    hasher.finish()
}

/// A row as it is drawn: everything that takes work to derive from the line.
struct RowView {
    mark: Mark,
    /// See [`row_key`].
    key: u64,
    container: usize,
    level: Level,
    kind: RowKind,
    time: SharedString,
    text: SharedString,
    runs: Vec<(Range<usize>, Paint)>,
}

/// What formatting a row depends on besides the line itself.
#[derive(Clone, Copy)]
struct RowFormat {
    pretty: bool,
    time: TimeMode,
    local_offset: i32,
    now: i64,
}

impl RowView {
    fn build(row: &LogRow<'_>, snapshot: &LogSnapshot<'_>, format: RowFormat) -> Self {
        let mut time = String::new();
        if row.kind != RowKind::Marker {
            write_time(&mut time, row.timestamp, format.time, format.local_offset, format.now);
        }
        let shown = row_text(row.text, row.json, format.pretty, MAX_ROW_BYTES);
        // Only a line that matches has anything to highlight.
        let matches = if row.hit { snapshot.match_ranges(&shown.text) } else { Vec::new() };
        let runs = paint_runs(&shown.text, &shown.spans, &matches);
        let mut text = shown.text;
        if shown.clipped || row.truncated {
            text.push_str(" …");
        }
        Self {
            mark: Mark::of(row),
            key: row_key(row.id),
            container: row.container,
            level: row.level,
            kind: row.kind,
            time: time.into(),
            text: text.into(),
            runs,
        }
    }
}

/// The formatted rows of the last frame, by line. A row that stays on screen is formatted
/// once; a row that leaves the screen is forgotten a frame later.
#[derive(Default)]
struct RowCache {
    current: HashMap<LineId, Rc<RowView>>,
    previous: HashMap<LineId, Rc<RowView>>,
    /// The filter the cached rows' matches were found with.
    filter: LogFilter,
    /// Rows formatted so far.
    built: u64,
}

impl RowCache {
    /// A new frame: what the last one showed can be reused, what it did not show is gone.
    fn begin_frame(&mut self) {
        std::mem::swap(&mut self.current, &mut self.previous);
        self.current.clear();
    }

    /// Everything shown has to be formatted again.
    fn clear(&mut self) {
        self.current.clear();
        self.previous.clear();
    }

    fn get(&mut self, id: LineId, build: impl FnOnce() -> RowView) -> Rc<RowView> {
        if let Some(found) = self.current.get(&id) {
            return found.clone();
        }
        let row = match self.previous.remove(&id) {
            Some(kept) => kept,
            None => {
                self.built += 1;
                Rc::new(build())
            }
        };
        self.current.insert(id, row.clone());
        row
    }

    fn held(&self) -> usize {
        self.current.len()
    }
}

/// The detail panel: one record, in full.
struct Detail {
    mark: Mark,
    title: SharedString,
    /// The record as the container wrote it (JSON pretty-printed), and nothing else: this is
    /// what Copy puts on the clipboard.
    text: SharedString,
    /// Lines of the record that `text` holds.
    rows: usize,
    /// The record is longer than `text`: said beside the text, never in it.
    capped: bool,
    editor: Entity<EditorState>,
}

/// What an export covers.
#[derive(Clone, Copy)]
enum Span {
    All,
    /// From one line to another, both included, in either order.
    Between(Mark, Mark),
}

pub struct LogsView {
    session: Entity<ClusterSession>,
    nav: Navigator,
    pod: ObjectRef,
    focus_handle: FocusHandle,
    /// The object pane's own focus: where the workspace puts the keyboard when it shows the
    /// pane. This tab takes it from there (see `render`).
    pane_focus: FocusHandle,
    prefs: LogsPrefs,
    stream: Stream,

    input: Entity<InputState>,
    input_subscription: Subscription,
    /// Waiting out [`FILTER_DEBOUNCE`].
    debounce: Option<Task<()>>,
    /// The search text is not a valid pattern; the previous filter is still in effect.
    filter_error: Option<SharedString>,

    // What the engine said last (refreshed when it signals a change, not per frame).
    containers: Vec<ContainerStatus>,
    names: Vec<Arc<str>>,
    /// Container names padded to one width, by container index.
    tags: Vec<SharedString>,
    pod_status: PodStatus,
    stats: LogStats,
    paused: bool,
    /// The app tab this pane is in is the one its window shows (see [`Self::set_active`]).
    active: bool,

    // The list, as of the last frame.
    scroll: UniformListScrollHandle,
    len: usize,
    total: usize,
    hits: usize,
    filter_pending: bool,
    rows: RowCache,
    /// Following, and the line the viewport is anchored to while not following.
    viewport: Viewport<Mark>,
    /// The last row painted.
    bottom: Option<Mark>,
    /// The newest line when following stopped; lines after it are "new".
    left_at: Option<Mark>,
    new_lines: usize,

    /// The selection: from where it was started to where it was extended to.
    anchor: Option<Mark>,
    head: Option<Mark>,
    /// The rows of the selection that are shown, as of the last frame (see
    /// [`selection_rows`]). `None` with a selection whose lines are all hidden by the filter.
    selected: Option<(usize, usize)>,
    dragging: bool,
    detail: Option<Detail>,

    now: i64,
    local_offset: i32,
    /// Ticks once a second while ages are shown.
    clock: Option<Task<()>>,
}

/// The lines of `span` as text, and how many they are. Reads every one of them: not for
/// the UI thread.
fn export_lines(view: &LogView, span: Span, options: ExportOptions) -> (String, usize) {
    let snapshot = view.snapshot();
    let range = match span {
        Span::All => 0..snapshot.len(),
        // Resolved again here, at the moment of reading: lines may have gone since the key.
        Span::Between(from, to) => match selection_rows(&snapshot, from, to) {
            Some((first, last)) => first..last + 1,
            None => 0..0,
        },
    };
    (snapshot.export_text(range.clone(), &options), range.len())
}

fn now_nanos() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64)
}

impl LogsView {
    pub fn new(
        session: Entity<ClusterSession>,
        pod: ObjectRef,
        nav: Navigator,
        pane_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let prefs = cx.try_global::<LogsStates>().map(|states| states.get(nav.tab_id(), &pod)).unwrap_or_default();
        let stream = Stream::open(&session, &pod, &prefs, cx);
        let input = Self::new_input(&prefs.text, window, cx);
        let input_subscription = Self::follow_input(&input, cx);
        let viewport = Viewport::new(prefs.follow);
        let mut this = Self {
            session,
            nav,
            pod,
            focus_handle: cx.focus_handle(),
            pane_focus,
            prefs,
            stream,
            input,
            input_subscription,
            debounce: None,
            filter_error: None,
            containers: Vec::new(),
            names: Vec::new(),
            tags: Vec::new(),
            pod_status: PodStatus::Loading,
            stats: LogStats::default(),
            paused: false,
            active: true,
            scroll: UniformListScrollHandle::new(),
            len: 0,
            total: 0,
            hits: 0,
            filter_pending: false,
            rows: RowCache::default(),
            viewport,
            bottom: None,
            left_at: None,
            new_lines: 0,
            anchor: None,
            head: None,
            selected: None,
            dragging: false,
            detail: None,
            now: now_nanos(),
            local_offset: local_utc_offset(now_unix()),
            clock: None,
        };
        this.apply_filter(cx);
        this.sync_clock(cx);
        this
    }

    fn new_input(text: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        cx.new(|cx| InputState::new(window, cx).placeholder("Filter lines…").default_value(text.to_owned()))
    }

    fn follow_input(input: &Entity<InputState>, cx: &mut Context<Self>) -> Subscription {
        cx.subscribe(input, |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let text = input.read(cx).value().to_string();
                this.text_typed(text, cx);
            }
            // Enter does not wait for the pause in typing.
            InputEvent::PressEnter { .. } => {
                this.debounce = None;
                this.apply_filter(cx);
            }
            InputEvent::Focus | InputEvent::Blur => {}
        })
    }

    /// The tab was moved to `window`: the filter field and the detail panel's editor are
    /// bound to the window they were created in, so both are made anew with what they held.
    /// The session, its lines and the scroll position are untouched.
    pub fn rehome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input = Self::new_input(&self.prefs.text, window, cx);
        self.input_subscription = Self::follow_input(&self.input, cx);
        if let Some(detail) = &mut self.detail {
            let text = detail.text.clone();
            detail.editor = cx.new(|cx| Self::detail_editor(text, window, cx));
        }
        cx.notify();
    }

    /// Whether the app tab this pane is in is the one its window shows. A tab in the
    /// background reads nothing: its containers are deselected in the engine, which closes
    /// their streams after its grace period (so flipping between tabs costs nothing) and
    /// keeps the lines. Coming back selects them again; the streams resume after the last
    /// line held.
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.active, active) != active {
            self.apply_selection();
            cx.notify();
        }
    }

    /// Tells the engine which containers to read: the chosen ones, or none in the background.
    fn apply_selection(&mut self) {
        let selection = if self.active { self.prefs.selection.clone() } else { ContainerSelection::Only(Vec::new()) };
        self.stream.logs.set_containers(selection);
        // The chips show the new selection at once, before the engine's next signal.
        self.containers = self.stream.logs.containers();
    }

    /// `/`: type in the filter.
    pub fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn save_prefs(&self, cx: &mut App) {
        // A tab that closed or left its cluster keeps nothing (see [`forget_tab`]).
        if self.nav.retired() {
            return;
        }
        cx.default_global::<LogsStates>().put(self.nav.tab_id(), &self.pod, &self.prefs);
    }

    // ----- the engine -----

    /// The engine signalled a change: at most once per [`NOTIFY_INTERVAL`].
    fn changed(&mut self, cx: &mut Context<Self>) {
        let containers = self.stream.logs.containers();
        if containers.len() != self.names.len() {
            self.names = containers.iter().map(|container| container.info.name.clone()).collect();
            let width = self.names.iter().map(|name| name.chars().count()).max().unwrap_or(0).min(MAX_TAG_CHARS);
            self.tags = self.names.iter().map(|name| container_tag(name, width).into()).collect();
        }
        self.containers = containers;
        self.pod_status = self.stream.logs.pod_status();
        self.stats = self.stream.logs.stats();
        cx.notify();
    }

    /// A session with other options (history, previous instance) replaces the current one,
    /// whose streams close as it is dropped.
    fn restart(&mut self, cx: &mut Context<Self>) {
        self.stream = Stream::open(&self.session, &self.pod, &self.prefs, cx);
        if !self.active {
            self.apply_selection();
        }
        self.containers.clear();
        self.names.clear();
        self.tags.clear();
        self.pod_status = PodStatus::Loading;
        self.stats = LogStats::default();
        self.paused = false;
        self.rows.clear();
        (self.bottom, self.left_at, self.new_lines) = (None, None, 0);
        (self.anchor, self.head, self.selected, self.dragging, self.detail) = (None, None, None, false, None);
        // The list starts over with the session: at the newest line when following (wherever
        // the old session's list was scrolled to), else at the oldest.
        self.viewport = Viewport::new(self.prefs.follow);
        let handle = self.scroll.0.borrow().base_handle.clone();
        handle.set_offset(point(handle.offset().x, px(0.)));
        self.apply_filter(cx);
    }

    /// Hands the toolbar's filter to the engine, which applies it off this thread.
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        self.filter_error =
            self.stream.logs.set_filter(self.prefs.filter()).err().map(|error| error.to_string().into());
        self.save_prefs(cx);
        cx.notify();
    }

    fn text_typed(&mut self, text: String, cx: &mut Context<Self>) {
        if text == self.prefs.text {
            return;
        }
        self.prefs.text = text;
        self.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FILTER_DEBOUNCE).await;
            this.update(cx, |this, cx| {
                this.debounce = None;
                this.apply_filter(cx);
            })
            .ok();
        }));
    }

    fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        // `set_value` emits no change event, so the filter is told directly.
        self.input.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
        self.prefs.text = text.to_owned();
        self.debounce = None;
        self.apply_filter(cx);
    }

    fn set_selection(&mut self, selection: ContainerSelection, cx: &mut Context<Self>) {
        self.prefs.selection = selection;
        self.save_prefs(cx);
        self.apply_selection();
        cx.notify();
    }

    fn chip_clicked(&mut self, name: &str, alone: bool, cx: &mut Context<Self>) {
        let change = if alone { solo_container } else { toggle_container };
        self.set_selection(change(&self.prefs.selection, &self.names, name), cx);
    }

    fn set_min_level(&mut self, level: Option<Level>, cx: &mut Context<Self>) {
        self.prefs.min_level = level;
        self.apply_filter(cx);
    }

    fn toggle_hide_unknown(&mut self, cx: &mut Context<Self>) {
        self.prefs.hide_unknown = !self.prefs.hide_unknown;
        self.apply_filter(cx);
    }

    fn toggle_mode(&mut self, cx: &mut Context<Self>) {
        self.prefs.mode = match self.prefs.mode {
            TextMode::Filter => TextMode::Highlight,
            TextMode::Highlight => TextMode::Filter,
        };
        self.apply_filter(cx);
    }

    fn toggle_regex(&mut self, cx: &mut Context<Self>) {
        self.prefs.regex = !self.prefs.regex;
        self.apply_filter(cx);
    }

    fn toggle_case(&mut self, cx: &mut Context<Self>) {
        self.prefs.case_sensitive = !self.prefs.case_sensitive;
        self.apply_filter(cx);
    }

    fn toggle_previous(&mut self, cx: &mut Context<Self>) {
        self.prefs.previous = !self.prefs.previous;
        self.save_prefs(cx);
        self.restart(cx);
    }

    fn set_tail(&mut self, tail: Tail, cx: &mut Context<Self>) {
        if tail != self.prefs.tail {
            self.prefs.tail = tail;
            self.save_prefs(cx);
            self.restart(cx);
        }
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.paused = !self.paused;
        self.stream.logs.set_paused(self.paused);
        cx.notify();
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.stream.logs.clear();
        (self.anchor, self.head, self.selected, self.detail) = (None, None, None, None);
        (self.left_at, self.new_lines) = (None, 0);
        cx.notify();
    }

    // ----- how lines are shown -----

    fn row_format(&self) -> RowFormat {
        RowFormat { pretty: self.prefs.pretty, time: self.prefs.time, local_offset: self.local_offset, now: self.now }
    }

    fn row_height(&self) -> Pixels {
        if self.prefs.wrap { LINE_HEIGHT * WRAP_LINES as f32 } else { LINE_HEIGHT }
    }

    fn toggle_wrap(&mut self, cx: &mut Context<Self>) {
        self.prefs.wrap = !self.prefs.wrap;
        // Rows change height: keep the row that was at the top at the top.
        if let Some(top) = self.viewport.top().filter(|_| !self.viewport.following()) {
            let handle = self.scroll.0.borrow().base_handle.clone();
            handle.set_offset(point(handle.offset().x, -(self.row_height() * top.index as f32)));
        }
        self.save_prefs(cx);
        cx.notify();
    }

    fn toggle_pretty(&mut self, cx: &mut Context<Self>) {
        self.prefs.pretty = !self.prefs.pretty;
        self.rows.clear();
        self.save_prefs(cx);
        cx.notify();
    }

    fn set_time_mode(&mut self, mode: TimeMode, cx: &mut Context<Self>) {
        self.prefs.time = mode;
        self.rows.clear();
        self.save_prefs(cx);
        self.sync_clock(cx);
        cx.notify();
    }

    /// Ages change as time passes: while they are shown, the rows on screen are formatted
    /// again once a second. No other mode needs a clock.
    fn sync_clock(&mut self, cx: &mut Context<Self>) {
        self.now = now_nanos();
        self.local_offset = local_utc_offset(now_unix());
        if self.prefs.time != TimeMode::Relative {
            self.clock = None;
        } else if self.clock.is_none() {
            self.clock = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let ticked = this.update(cx, |this, cx| {
                        this.now = now_nanos();
                        this.rows.clear();
                        cx.notify();
                    });
                    if ticked.is_err() {
                        break;
                    }
                }
            }));
        }
    }

    // ----- following and the viewport -----

    /// There are more rows than fit (as of the last paint).
    fn can_scroll(&self) -> bool {
        self.scroll.0.borrow().base_handle.max_offset().y > px(0.)
    }

    fn handle_at_end(&self) -> bool {
        let handle = &self.scroll.0.borrow().base_handle;
        -handle.offset().y >= handle.max_offset().y - px(1.)
    }

    /// Brings the list's bookkeeping up to date with the engine's view, once per frame and
    /// before the list is built: the row count, whether the user has scrolled away from the
    /// newest line, where the viewport has to be so that it shows what it showed (both
    /// decided by [`Viewport::sync`]), and which rows the selection covers now.
    fn sync(&mut self) {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        self.len = snapshot.len();
        self.total = snapshot.total_lines();
        self.hits = snapshot.hit_count();
        self.filter_pending = snapshot.filter_pending();
        if *snapshot.filter() != self.rows.filter {
            self.rows.filter = snapshot.filter().clone();
            self.rows.clear();
        }

        // The list's position is that of the last paint plus whatever the user has scrolled
        // since.
        let handle = self.scroll.0.borrow().base_handle.clone();
        let offset = handle.offset();
        let painted = Painted { scroll_top: -f32::from(offset.y), max_scroll_top: f32::from(handle.max_offset().y) };
        let row_height = f32::from(self.row_height());
        let synced = self.viewport.sync(self.len, row_height, painted, |mark| mark.locate(&snapshot));
        if synced.stopped {
            self.left_at = Self::newest(&snapshot);
        }
        match synced.scroll {
            Scroll::Keep => {}
            Scroll::ToLatest => self.scroll.scroll_to_item_strict(self.len.saturating_sub(1), ScrollStrategy::Bottom),
            Scroll::To(top) => handle.set_offset(point(offset.x, px(-top))),
        }
        if self.viewport.following() {
            (self.left_at, self.new_lines) = (None, 0);
        } else {
            self.new_lines = match self.left_at {
                Some(mark) if self.len > 0 => self.len - 1 - mark.locate(&snapshot),
                _ => 0,
            };
        }

        // A selection whose lines are hidden stays (they come back with the filter); one
        // whose lines are gone for good is dropped rather than left pointing at nothing.
        self.selected = self.anchor.zip(self.head).and_then(|(anchor, head)| selection_rows(&snapshot, anchor, head));
        if let (None, Some(anchor), Some(head)) = (self.selected, self.anchor, self.head)
            && !snapshot.holds(anchor.id)
            && !snapshot.holds(head.id)
        {
            (self.anchor, self.head, self.dragging) = (None, None, false);
        }
    }

    fn newest(snapshot: &LogSnapshot<'_>) -> Option<Mark> {
        snapshot.len().checked_sub(1).and_then(|last| snapshot.row(last)).map(|row| Mark::of(&row))
    }

    /// Stops scrolling new lines into view until the user is back at the bottom.
    fn pause_following(&mut self, snapshot: &LogSnapshot<'_>) {
        if self.viewport.pause() {
            self.left_at = Self::newest(snapshot);
        }
    }

    fn pause_following_now(&mut self) {
        let view = self.stream.view.clone();
        self.pause_following(&view.snapshot());
    }

    /// The pill, `end`, `shift-g`, and Follow when it is off: from wherever the list is
    /// scrolled to, the next frame shows the newest line and following is on.
    fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        self.viewport.jump_to_latest();
        self.prefs.follow = true;
        (self.left_at, self.new_lines) = (None, 0);
        self.save_prefs(cx);
        cx.notify();
    }

    fn jump_to_oldest(&mut self, cx: &mut Context<Self>) {
        self.pause_following_now();
        self.viewport.forget_top();
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn toggle_follow(&mut self, cx: &mut Context<Self>) {
        if self.viewport.following() {
            self.pause_following_now();
            self.viewport.turn_off();
            self.prefs.follow = false;
            self.save_prefs(cx);
            cx.notify();
        } else {
            self.jump_to_latest(cx);
        }
    }

    /// The wheel or trackpad moved the list. Scrolling up stops following at once (a drag of
    /// the scrollbar is noticed by [`Self::sync`]); coming back down to the newest line
    /// resumes it.
    fn scrolled(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let moved = event.delta.pixel_delta(window.line_height()).y;
        if self.viewport.following() {
            if moved > px(0.) && self.can_scroll() {
                self.pause_following_now();
                cx.notify();
            }
        } else if moved < px(0.) && self.handle_at_end() && self.viewport.resume_at_end() {
            cx.notify();
        }
    }

    // ----- selection and the detail panel -----

    /// The selected rows as indices into `snapshot`.
    fn selected_rows(&self, snapshot: &LogSnapshot<'_>) -> Option<(usize, usize)> {
        selection_rows(snapshot, self.anchor?, self.head?)
    }

    fn row_pressed(&mut self, mark: Mark, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.pause_following_now();
        if event.modifiers.shift && self.anchor.is_some() {
            self.head = Some(mark);
        } else {
            (self.anchor, self.head) = (Some(mark), Some(mark));
            self.dragging = true;
        }
        cx.notify();
    }

    fn row_dragged(&mut self, mark: Mark, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.dragging && event.pressed_button == Some(MouseButton::Left) && self.head != Some(mark) {
            self.head = Some(mark);
            cx.notify();
        }
    }

    fn row_clicked(&mut self, mark: Mark, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A click that selected one row opens it; one that extended a selection does not.
        if !event.modifiers().shift && self.anchor == self.head {
            self.open_detail(mark, window, cx);
        }
    }

    fn detail_editor(text: SharedString, window: &mut Window, cx: &mut Context<EditorState>) -> EditorState {
        EditorState::new(window, cx).soft_wrap(true).line_number(false).default_value(text)
    }

    /// Shows the record of `mark` in the detail panel: the whole line (JSON pretty-printed)
    /// and the lines that continue it. False, with nothing changed, when that line is not
    /// shown any more: the row next to it is not what was asked for.
    fn open_detail(&mut self, mark: Mark, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        let Some(index) = mark.find(&snapshot) else { return false };
        let (Some(row), Some(record)) = (snapshot.row(index), record_at(&snapshot, index)) else { return false };
        let mut title =
            format!("{} · {}", snapshot.container_name(row.container), full_time(row.timestamp, self.local_offset));
        if !row.level.label().is_empty() {
            title.push_str(" · ");
            title.push_str(row.level.label());
        }
        if record.rows > 1 {
            title.push_str(&format!(" · {} lines", record.rows));
        }
        if row.truncated {
            title.push_str(" · cut at 64 KiB");
        }
        let Record { text, rows, capped } = record;
        let mark = Mark::of(&row);
        drop(snapshot);
        let (title, text) = (SharedString::from(title), SharedString::from(text));
        match &mut self.detail {
            Some(detail) => {
                detail.editor.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
                (detail.mark, detail.title, detail.text, detail.rows, detail.capped) =
                    (mark, title, text, rows, capped);
            }
            None => {
                let editor = cx.new(|cx| Self::detail_editor(text.clone(), window, cx));
                self.detail = Some(Detail { mark, title, text, rows, capped, editor });
            }
        }
        cx.notify();
        true
    }

    fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.detail = None;
        cx.notify();
    }

    /// `enter`: opens the cursor's row, or closes the panel when it already shows that row.
    /// False when there is no cursor, or its line is not shown.
    fn toggle_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(head) = self.head else { return false };
        if self.detail.as_ref().is_some_and(|detail| detail.mark == head) {
            self.close_detail(cx);
            true
        } else {
            self.open_detail(head, window, cx)
        }
    }

    /// `escape`: closes the panel, else drops the selection, else clears the search. False
    /// when there was nothing to do (the workspace then goes back).
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.detail.is_some() {
            self.close_detail(cx);
        } else if self.selected.is_some() {
            // (A selection hidden by the search is left: clearing the search is next.)
            (self.anchor, self.head, self.selected) = (None, None, None);
            cx.notify();
        } else if !self.prefs.text.is_empty() {
            self.set_text("", window, cx);
        } else {
            return false;
        }
        true
    }

    /// Moves the cursor to row `index`, scrolling it into view.
    fn select_row(&mut self, index: usize, strategy: ScrollStrategy, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        let Some(mark) = snapshot.row(index).map(|row| Mark::of(&row)) else { return };
        self.pause_following(&snapshot);
        drop(snapshot);
        (self.anchor, self.head) = (Some(mark), Some(mark));
        self.scroll.scroll_to_item(index, strategy);
        // The viewport is about to move on its own: the old top is no anchor for it.
        self.viewport.forget_top();
        if self.detail.is_some() {
            self.open_detail(mark, window, cx);
        }
        cx.notify();
    }

    /// `j`/`k`: the cursor goes one row down or up, starting from what is on screen.
    fn move_cursor(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        let current = self.head.and_then(|mark| mark.find(&snapshot));
        let start = match (delta > 0, self.viewport.top(), self.bottom) {
            (true, Some(top), _) => top.index,
            (false, _, Some(bottom)) => bottom.locate(&snapshot),
            _ => 0,
        };
        let next = step_cursor(current, delta, snapshot.len(), start);
        drop(snapshot);
        if let Some(next) = next {
            self.select_row(next, ScrollStrategy::Nearest, window, cx);
        }
    }

    /// `n`/`shift-n`: the next or previous line that matches the search text, wrapping
    /// around.
    fn step_match(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        let hits = snapshot.hit_count();
        if hits == 0 {
            return;
        }
        let from = self.head.and_then(|mark| mark.find(&snapshot)).or(self.viewport.top().map(|top| top.index));
        let hit = match (from, delta > 0) {
            (None, true) => 0,
            (None, false) => hits - 1,
            (Some(row), true) => snapshot.first_hit_from(row + 1) % hits,
            (Some(row), false) => (snapshot.first_hit_from(row) + hits - 1) % hits,
        };
        let row = snapshot.hit_row(hit);
        drop(snapshot);
        if let Some(row) = row {
            self.select_row(row, ScrollStrategy::Center, window, cx);
        }
    }

    // ----- copying and saving -----

    fn notify_user(&self, message: String, cx: &mut App) {
        // Through the window the tab is in by now, and not while that window is being updated.
        let home = self.nav.home().clone();
        cx.defer(move |cx| {
            home.update(cx, |window, cx| window.push_notification(message, cx));
        });
    }

    /// Copies lines as the containers wrote them.
    fn copy(&mut self, span: Span, cx: &mut Context<Self>) {
        let view = self.stream.view.clone();
        let export = cx.background_executor().spawn(async move { export_lines(&view, span, ExportOptions::default()) });
        cx.spawn(async move |this, cx| {
            let (text, lines) = export.await;
            this.update(cx, |this, cx| {
                if lines == 0 {
                    // The lines went (evicted, filtered out) between the key and the copy.
                    // The clipboard is left as it is rather than given lines nobody picked.
                    this.notify_user("Nothing copied: those lines are no longer shown".to_owned(), cx);
                    return;
                }
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                let lines = if lines == 1 { "1 line".to_owned() } else { format!("{} lines", group_digits(lines)) };
                this.notify_user(format!("Copied {lines}"), cx);
            })
            .ok();
        })
        .detach();
    }

    /// `cmd-c`. False when nothing is selected, or none of it is shown.
    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let (Some(anchor), Some(head), Some(_)) = (self.anchor, self.head, self.selected) else { return false };
        self.copy(Span::Between(anchor, head), cx);
        true
    }

    fn copy_visible(&mut self, cx: &mut Context<Self>) {
        if let (Some(top), Some(bottom)) = (self.viewport.top(), self.bottom) {
            self.copy(Span::Between(top.mark, bottom), cx);
        }
    }

    /// Copies the record in the detail panel: what the container wrote, and nothing of the
    /// panel's own notes about it.
    fn copy_detail(&mut self, cx: &mut Context<Self>) {
        if let Some(detail) = &self.detail {
            cx.write_to_clipboard(ClipboardItem::new_string(detail.text.to_string()));
            self.notify_user(detail_copied(detail.rows, detail.capped), cx);
        }
    }

    /// Asks where, then writes every line that passes the selection and filter, each with
    /// its timestamp (and its container when several are shown).
    fn save_to_file(&mut self, cx: &mut Context<Self>) {
        let name = export_file_name(self.pod.namespace.as_deref(), &self.pod.name, now_unix());
        let home_dir = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        let downloads = home_dir.join("Downloads");
        let directory = if downloads.is_dir() { downloads } else { home_dir };
        let chosen = cx.prompt_for_new_path(&directory, Some(&name));
        let options = ExportOptions {
            timestamps: Some(TimestampStyle::Rfc3339Millis),
            container_names: selected_count(&self.prefs.selection, &self.names) > 1,
        };
        let view = self.stream.view.clone();
        cx.spawn(async move |this, cx| {
            // Nothing is read before there is somewhere to write it.
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let (written, lines) = {
                let path = path.clone();
                let write = async move {
                    let (text, lines) = export_lines(&view, Span::All, options);
                    (std::fs::write(path, text), lines)
                };
                cx.background_executor().spawn(write).await
            };
            let message = match written {
                Ok(()) => format!("Saved {} lines to {}", group_digits(lines), path.display()),
                Err(error) => format!("Could not save the log: {error}"),
            };
            this.update(cx, |this, cx| this.notify_user(message, cx)).ok();
        })
        .detach();
    }

    // ----- rendering: toolbar -----

    fn toggle_button(id: &'static str, label: &'static str, on: bool, tip: &'static str) -> Button {
        Button::new(id).label(label).xsmall().ghost().selected(on).tooltip(tip)
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let prefs = &self.prefs;
        let highlight = prefs.mode == TextMode::Highlight;
        let searching = !prefs.text.is_empty();
        let matches = (highlight && searching).then(|| {
            let count =
                if self.hits == 1 { "1 match".to_owned() } else { format!("{} matches", group_digits(self.hits)) };
            h_flex()
                .gap_0p5()
                .child(div().px_1().text_xs().text_color(theme.muted_foreground).child(SharedString::from(count)))
                .child(
                    Button::new("logs-prev-match")
                        .icon(IconName::ArrowUp)
                        .xsmall()
                        .ghost()
                        .tooltip("Previous match (shift-n)")
                        .on_click(cx.listener(|this, _, window, cx| this.step_match(-1, window, cx))),
                )
                .child(
                    Button::new("logs-next-match")
                        .icon(IconName::ArrowDown)
                        .xsmall()
                        .ghost()
                        .tooltip("Next match (n)")
                        .on_click(cx.listener(|this, _, window, cx| this.step_match(1, window, cx))),
                )
        });
        let search = h_flex()
            .gap_1()
            .child(
                div().w(px(240.)).child(
                    Input::new(&self.input)
                        .small()
                        .cleanable(true)
                        .prefix(Icon::new(IconName::Search).small())
                        .when(!searching, |input| input.suffix(kbd("/"))),
                ),
            )
            .children(self.filter_pending.then(spinner))
            .child(
                Self::toggle_button(
                    "logs-mode",
                    "Highlight",
                    highlight,
                    "Keep every line and mark the matches, instead of hiding the lines that do not match",
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_mode(cx))),
            )
            .child(
                Self::toggle_button("logs-regex", ".*", prefs.regex, "Search with a regular expression")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_regex(cx))),
            )
            .child(
                Self::toggle_button("logs-case", "Aa", prefs.case_sensitive, "Match upper and lower case exactly")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_case(cx))),
            )
            .children(matches)
            .child(self.level_menu(cx));
        let view = h_flex()
            .gap_1()
            .child(
                Self::toggle_button(
                    "logs-follow",
                    "Follow",
                    self.viewport.following(),
                    "Keep the newest line in view (f). Scrolling up pauses; the bottom resumes.",
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_follow(cx))),
            )
            .child(
                Self::toggle_button("logs-wrap", "Wrap", prefs.wrap, "Show up to three visual lines per line (w)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_wrap(cx))),
            )
            .child(
                Self::toggle_button(
                    "logs-pretty",
                    "Pretty JSON",
                    prefs.pretty,
                    "Show JSON lines as their message followed by the other fields (p)",
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_pretty(cx))),
            )
            .child(self.time_menu(cx))
            .child(
                Self::toggle_button(
                    "logs-previous",
                    "Previous",
                    prefs.previous,
                    "Read what each container wrote before its last restart",
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_previous(cx))),
            )
            .child(self.tail_menu(cx))
            .child(
                Self::toggle_button(
                    "logs-pause",
                    "Pause",
                    self.paused,
                    "Freeze what is shown; lines keep being read and appear when resumed",
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx))),
            )
            .child(self.export_menu(cx))
            .child(
                Button::new("logs-clear")
                    .label("Clear")
                    .xsmall()
                    .ghost()
                    .tooltip("Drop every line held; new lines keep arriving")
                    .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
            );
        h_flex()
            .flex_none()
            .flex_wrap()
            .px_3()
            .py_1p5()
            .gap_x_4()
            .gap_y_1()
            .child(search)
            .child(div().flex_1())
            .child(view)
    }

    fn level_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let this = cx.weak_entity();
        let (min, hide_unknown) = (self.prefs.min_level, self.prefs.hide_unknown);
        Button::new("logs-level")
            .label(level_filter_label(min))
            .xsmall()
            .ghost()
            .selected(min.is_some())
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for (level, label) in LEVEL_CHOICES {
                    let this = this.clone();
                    menu = menu.item(PopupMenuItem::new(label).checked(level == min).on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| this.set_min_level(level, cx)).ok();
                    }));
                }
                let this = this.clone();
                menu.separator().item(
                    PopupMenuItem::new("Hide lines without a level")
                        .checked(hide_unknown && min.is_some())
                        .disabled(min.is_none())
                        .on_click(move |_, _, cx| {
                            this.update(cx, |this, cx| this.toggle_hide_unknown(cx)).ok();
                        }),
                )
            })
    }

    fn time_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let this = cx.weak_entity();
        let current = self.prefs.time;
        Button::new("logs-time")
            .label(current.short())
            .xsmall()
            .ghost()
            .dropdown_caret(true)
            .tooltip("How timestamps are shown (t)")
            .dropdown_menu(move |mut menu, _, _| {
                for mode in TimeMode::ALL {
                    let this = this.clone();
                    menu = menu.item(PopupMenuItem::new(mode.label()).checked(mode == current).on_click(
                        move |_, _, cx| {
                            this.update(cx, |this, cx| this.set_time_mode(mode, cx)).ok();
                        },
                    ));
                }
                menu
            })
    }

    fn tail_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let this = cx.weak_entity();
        let current = self.prefs.tail;
        Button::new("logs-tail")
            .label(current.short())
            .xsmall()
            .ghost()
            .dropdown_caret(true)
            .tooltip("How much history is read for each container before following")
            .dropdown_menu(move |mut menu, _, _| {
                for tail in Tail::CHOICES {
                    let this = this.clone();
                    menu = menu.item(PopupMenuItem::new(tail.label()).checked(tail == current).on_click(
                        move |_, _, cx| {
                            this.update(cx, |this, cx| this.set_tail(tail, cx)).ok();
                        },
                    ));
                }
                menu
            })
    }

    fn export_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let this = cx.weak_entity();
        let selected = self.selected.is_some();
        Button::new("logs-export").label("Copy").xsmall().ghost().dropdown_caret(true).dropdown_menu(
            move |menu, _, _| {
                let item = |label: &'static str, run: fn(&mut Self, &mut Context<Self>)| {
                    let this = this.clone();
                    PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        this.update(cx, run).ok();
                    })
                };
                menu.item(item("Copy visible lines", Self::copy_visible))
                    .item(
                        item("Copy selected lines", |this, cx| {
                            this.copy_selection(cx);
                        })
                        .disabled(!selected),
                    )
                    .separator()
                    .item(item("Save to file…", Self::save_to_file))
            },
        )
    }

    // ----- rendering: containers -----

    fn container_color(index: usize, cx: &App) -> Hsla {
        let lightness = if cx.theme().is_dark() { 0.68 } else { 0.40 };
        hsla(container_hue(index) / 360., 0.62, lightness, 1.)
    }

    fn render_chips(&self, cx: &Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let shown = selected_count(&self.prefs.selection, &self.names);
        let summary = format!("{shown} of {}", self.names.len());
        let chips = self.containers.iter().map(|container| self.render_chip(container, cx));
        h_flex()
            .id("logs-chips")
            .flex_none()
            .flex_wrap()
            .max_h(px(82.))
            .overflow_y_scroll()
            .px_3()
            .pb_1p5()
            .gap_1()
            .child(
                Button::new("logs-all")
                    .label("All")
                    .xsmall()
                    .ghost()
                    .selected(self.prefs.selection == ContainerSelection::All)
                    .tooltip("Show every container, including ones that start later")
                    .on_click(cx.listener(|this, _, _, cx| this.set_selection(ContainerSelection::All, cx))),
            )
            .child(
                Button::new("logs-none").label("None").xsmall().ghost().tooltip("Hide every container").on_click(
                    cx.listener(|this, _, _, cx| this.set_selection(ContainerSelection::Only(Vec::new()), cx)),
                ),
            )
            .children(chips)
            .children(
                (!self.names.is_empty()).then(|| {
                    div().px_1().text_xs().text_color(theme.muted_foreground).child(SharedString::from(summary))
                }),
            )
    }

    fn render_chip(&self, container: &ContainerStatus, cx: &Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let state = chip_state(container);
        let color = Self::container_color(container.index, cx);
        let selected = container.selected;
        let name = container.info.name.clone();
        let hover = theme.list_hover;
        let about = container.clone();
        h_flex()
            .id(("logs-chip", container.index))
            .flex_none()
            .h(px(22.))
            .px_2()
            .gap_1p5()
            .rounded(px(11.))
            .border_1()
            .border_color(if selected { color.opacity(0.55) } else { theme.border })
            .when(selected, |chip| chip.bg(color.opacity(0.10)))
            .hover(move |style| style.bg(hover))
            .cursor_pointer()
            .text_xs()
            .child(div().size(px(8.)).flex_none().rounded_full().bg(if selected { color } else { theme.border }))
            .child(
                div()
                    .font_family(mono(cx))
                    .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                    .child(SharedString::from(name.clone())),
            )
            .children(state.badge.map(|badge| {
                div().px_1().rounded(px(3.)).bg(theme.muted).text_color(theme.muted_foreground).child(badge)
            }))
            .children((!state.status.is_empty()).then(|| {
                let color = if selected { tone_color(state.tone, cx) } else { theme.muted_foreground };
                div().text_color(color).child(SharedString::from(state.status))
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.chip_clicked(&name, event.modifiers().alt, cx);
            }))
            .tooltip(move |window, cx| {
                let lines = chip_tooltip(&about);
                Tooltip::element(move |_, _| {
                    v_flex()
                        .text_xs()
                        .children(lines.clone().into_iter().map(|line| div().child(SharedString::from(line))))
                })
                .build(window, cx)
            })
    }

    /// Lines about selected containers whose logs are not simply being read.
    fn render_notices(&self, cx: &Context<Self>) -> Option<Div> {
        let theme = cx.theme();
        let notices: Vec<(Tone, String)> = self.containers.iter().filter_map(container_notice).collect();
        if notices.is_empty() && self.filter_error.is_none() {
            return None;
        }
        let more = notices.len().saturating_sub(MAX_NOTICES);
        let retryable = self.containers.iter().any(|container| {
            container.selected
                && matches!(
                    container.stream,
                    StreamState::Reconnecting { .. }
                        | StreamState::Unavailable { problem: LogProblem::Other | LogProblem::Unauthorized, .. }
                )
        });
        Some(
            v_flex()
                .flex_none()
                .px_3()
                .pb_1p5()
                .gap_0p5()
                .text_xs()
                .children(self.filter_error.clone().map(|error| error_text(error, cx)))
                .children(notices.into_iter().take(MAX_NOTICES).map(|(tone, text)| {
                    h_flex().gap_1p5().child(status_dot(tone, cx)).child(
                        div().min_w_0().truncate().text_color(theme.muted_foreground).child(SharedString::from(text)),
                    )
                }))
                .children((more > 0).then(|| {
                    div().text_color(theme.muted_foreground).child(SharedString::from(format!("and {more} more")))
                }))
                .children(retryable.then(|| {
                    h_flex().child(
                        Button::new("logs-retry")
                            .label("Try again now")
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, _| this.stream.logs.retry())),
                    )
                })),
        )
    }

    // ----- rendering: the list -----

    /// What is shown instead of the list while there can be none.
    fn render_blocker(&self, blocker: &Blocker, cx: &Context<Self>) -> Div {
        let pod = &self.pod.name;
        match blocker {
            Blocker::LoadingPod => loading_state(format!("Looking up the containers of {pod}…"), cx),
            Blocker::PodFailed(message) => error_state("Could not read the pod", message.clone(), None, cx),
            Blocker::PodGone => empty_state(IconName::Inbox, "The pod no longer exists", "Its logs went with it.", cx),
            Blocker::NoContainers => empty_state(IconName::Inbox, "This pod has no containers", "", cx),
            Blocker::NothingSelected => empty_state(
                IconName::Inbox,
                "No container is selected",
                "Pick one or more containers above to read their logs.",
                cx,
            ),
            Blocker::Forbidden => {
                let place = match &self.pod.namespace {
                    Some(namespace) => format!("in the namespace {namespace}"),
                    None => "here".to_owned(),
                };
                error_state(
                    "Your role cannot read logs",
                    format!("The cluster refused to show the logs of {pod}: reading pods/log is not allowed {place}."),
                    Some("Ask for the `get` verb on `pods/log`. Nothing is retried until you ask.".into()),
                    cx,
                )
                .child(
                    Button::new("logs-forbidden-retry")
                        .label("Check again")
                        .small()
                        .on_click(cx.listener(|this, _, _, _| this.stream.logs.retry())),
                )
            }
        }
    }

    /// What is shown over a list without rows.
    fn render_empty(&self, cx: &Context<Self>) -> Div {
        match empty_reason(self.total, self.prefs.filter_active(), &self.containers) {
            Empty::Filtered => empty_state(
                IconName::Search,
                "No line matches",
                format!("{} lines are held; none passes the search and level filter.", group_digits(self.total)),
                cx,
            )
            .child(Button::new("logs-clear-filter").label("Clear the filter").small().on_click(cx.listener(
                |this, _, window, cx| {
                    this.prefs.min_level = None;
                    this.set_text("", window, cx);
                },
            ))),
            Empty::Waiting => loading_state("Waiting for log lines…", cx),
            Empty::Nothing => empty_state(
                IconName::Inbox,
                "No log lines",
                if self.prefs.previous {
                    "The selected containers have no previous instance, or it wrote nothing."
                } else {
                    "The selected containers have written nothing."
                },
                cx,
            ),
        }
    }

    fn render_list(&self, cx: &Context<Self>) -> Div {
        let list = uniform_list(
            "logs-rows",
            self.len,
            cx.processor(|this: &mut Self, range: Range<usize>, _, cx| this.render_rows(range, cx)),
        )
        .track_scroll(&self.scroll)
        .size_full();
        let scrolled_away = self.new_lines > 0 || !self.viewport.at_end();
        let pill = (!self.viewport.following() && scrolled_away && self.len > 0).then(|| {
            let label = match self.new_lines {
                0 => "Jump to latest".to_owned(),
                1 => "1 new line".to_owned(),
                n => format!("{} new lines", group_digits(n)),
            };
            div().absolute().bottom_3().left_0().right_0().flex().justify_center().child(
                Button::new("logs-latest")
                    .label(label)
                    .icon(IconName::ArrowDown)
                    .small()
                    .primary()
                    .tooltip("Go to the newest line and follow (end)")
                    .on_click(cx.listener(|this, _, _, cx| this.jump_to_latest(cx))),
            )
        });
        div()
            .relative()
            .size_full()
            .border_t_1()
            .border_color(cx.theme().border)
            .on_scroll(cx.listener(Self::scrolled))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| this.dragging = false))
            .child(list)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(Scrollbar::width())
                    .child(Scrollbar::vertical(&self.scroll).viewport_from_layout()),
            )
            .children(
                (self.len == 0).then(|| div().absolute().top_0().left_0().size_full().child(self.render_empty(cx))),
            )
            .children(pill)
    }

    /// The rows of `range`: the only place lines are read for drawing.
    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        let selected = self.selected_rows(&snapshot);
        let format = self.row_format();
        let mut rows = Vec::with_capacity(range.len());
        let (mut first, mut last) = (None, None);
        for (offset, row) in snapshot.rows(range.clone()).enumerate() {
            let index = range.start + offset;
            let shown = self.rows.get(row.id, || RowView::build(&row, &snapshot, format));
            first.get_or_insert(shown.mark);
            last = Some(shown.mark);
            let is_selected = selected.is_some_and(|(from, to)| (from..=to).contains(&index));
            rows.push(self.render_row(&shown, is_selected, cx));
        }
        drop(snapshot);
        // The list measures its first item before it asks for the visible ones, so what is
        // recorded last is what is on screen.
        self.viewport.painted(first.map(|mark| (mark, range.start)));
        self.bottom = last;
        rows
    }

    fn highlight(paint: Paint, cx: &App) -> HighlightStyle {
        let theme = cx.theme();
        let chip = Some(theme.muted.opacity(0.6));
        let mut style = match paint.kind {
            Some(SpanKind::Key) => {
                HighlightStyle { color: Some(theme.muted_foreground), background_color: chip, ..Default::default() }
            }
            Some(SpanKind::Value) => HighlightStyle {
                color: Some(theme.foreground.opacity(0.82)),
                background_color: chip,
                ..Default::default()
            },
            Some(SpanKind::Error) => {
                HighlightStyle { color: Some(theme.danger), background_color: chip, ..Default::default() }
            }
            None => HighlightStyle::default(),
        };
        if paint.matched {
            style.background_color = Some(theme.warning.opacity(0.45));
        }
        style
    }

    fn render_row(&self, row: &RowView, selected: bool, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let height = self.row_height();
        let mark = row.mark;
        let base = h_flex()
            // By line, not by index: see `row_key`.
            .id(("logs-row", row.key))
            .w_full()
            .h(height)
            .items_start()
            .font_family(mono(cx))
            .text_size(FONT_SIZE)
            .line_height(LINE_HEIGHT);
        if row.kind == RowKind::Marker {
            return base
                .px_3()
                .text_color(theme.warning)
                .italic()
                .child(div().truncate().child(SharedString::from(format!("— {} —", row.text))))
                .into_any_element();
        }
        let level_color = match level_tone(row.level) {
            Tone::Neutral => theme.border.opacity(0.),
            tone => tone_color(tone, cx),
        };
        let several = selected_count(&self.prefs.selection, &self.names) > 1;
        let tag = self.tags.get(row.container).filter(|_| several).cloned();
        let highlights: Vec<(Range<usize>, HighlightStyle)> =
            row.runs.iter().map(|(range, paint)| (range.clone(), Self::highlight(*paint, cx))).collect();
        let message = div().flex_1().min_w_0().overflow_hidden();
        let message = if self.prefs.wrap { message.line_clamp(WRAP_LINES) } else { message.truncate() };
        let hover = theme.list_hover;
        base.when(selected, |row| row.bg(theme.list_active))
            .when(!selected, |row| row.hover(move |style| style.bg(hover)))
            .child(div().flex_none().w(px(3.)).h_full().mr_2().bg(level_color))
            .children(
                (!row.time.is_empty())
                    .then(|| div().flex_none().mr_2().text_color(theme.muted_foreground).child(row.time.clone())),
            )
            .children(
                tag.map(|tag| div().flex_none().mr_2().text_color(Self::container_color(row.container, cx)).child(tag)),
            )
            .children(self.prefs.pretty.then(|| {
                div().flex_none().mr_2().text_color(tone_color(level_tone(row.level), cx)).child(level_label(row.level))
            }))
            .child(message.child(StyledText::new(row.text.clone()).with_highlights(highlights)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| this.row_pressed(mark, event, cx)),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| this.row_dragged(mark, event, cx)))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.row_clicked(mark, event, window, cx);
            }))
            .into_any_element()
    }

    // ----- rendering: detail panel and status line -----

    fn render_detail(&self, cx: &Context<Self>) -> Option<Div> {
        let detail = self.detail.as_ref()?;
        let theme = cx.theme();
        Some(
            v_flex()
                .flex_none()
                .h(DETAIL_HEIGHT)
                .border_t_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .text_xs()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(mono(cx))
                                .text_color(theme.muted_foreground)
                                .child(detail.title.clone()),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("logs-detail-copy")
                                .label("Copy")
                                .xsmall()
                                .ghost()
                                .tooltip("Copy the record as shown here")
                                .on_click(cx.listener(|this, _, _, cx| this.copy_detail(cx))),
                        )
                        .child(
                            Button::new("logs-detail-close")
                                .icon(IconName::Close)
                                .xsmall()
                                .ghost()
                                .tooltip("Close (escape)")
                                .on_click(cx.listener(|this, _, _, cx| this.close_detail(cx))),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(Editor::new(&detail.editor).readonly(true).bordered(false).size_full()),
                )
                // Said beside the record, not in it: what is copied is only what was written.
                .children(detail.capped.then(|| {
                    div()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(SharedString::from(detail_capped_note(detail.rows)))
                })),
        )
    }

    fn status_input(&self) -> StatusInput {
        let rate = self.containers.iter().filter(|c| c.selected).map(|c| c.lines_per_second).sum();
        StatusInput {
            shown: self.len,
            held: self.total,
            rate,
            bytes: self.stats.bytes_held,
            skipped: self.stats.lines_skipped,
            evicted: self.stats.lines_evicted,
            pending: self.stats.lines_pending,
            paused: self.paused,
            filter_pending: self.filter_pending,
        }
    }

    fn render_status(&self, cx: &Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let parts = status_parts(&self.status_input());
        // Only what is shown counts: a selection hidden by the filter selects nothing now.
        let selection = self.selected.map(|(from, to)| {
            let text = match to - from + 1 {
                1 => "1 line selected".to_owned(),
                lines => format!("{} lines selected", group_digits(lines)),
            };
            div().text_color(theme.muted_foreground).child(SharedString::from(text))
        });
        h_flex()
            .id("logs-status")
            .flex_none()
            .px_3()
            .py_1()
            .gap_1p5()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .children(parts.into_iter().enumerate().flat_map(|(at, (text, tone))| {
                let color = if tone == Tone::Neutral { theme.muted_foreground } else { tone_color(tone, cx) };
                let separator = (at > 0).then(|| div().text_color(theme.muted_foreground).child("·"));
                separator.into_iter().chain([div().text_color(color).child(SharedString::from(text))])
            }))
            .child(div().flex_1())
            .children(selection)
            .tooltip(tooltip(
                "Lines shown and held · lines arriving per second · memory · lines skipped because they \
                 arrived faster than they could be shown · oldest lines dropped to stay within the budget",
            ))
    }
}

impl Focusable for LogsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for LogsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui_stats::count_render();
        // The workspace focuses the object pane, whose key context knows nothing of this tab:
        // while the tab is shown, the keyboard belongs here.
        if self.pane_focus.is_focused(window) {
            let focus = self.focus_handle.clone();
            window.defer(cx, move |window, cx| window.focus(&focus, cx));
        }
        self.rows.begin_frame();
        self.sync();
        let body = match blocker(&self.pod_status, &self.containers, self.total) {
            Some(blocker) => self.render_blocker(&blocker, cx),
            None => self.render_list(cx),
        };
        v_flex()
            .id("logs-tab")
            .track_focus(&self.focus_handle)
            .key_context(LOGS_CONTEXT)
            .size_full()
            .on_action(cx.listener(|this, _: &ToggleFollow, _, cx| this.toggle_follow(cx)))
            .on_action(cx.listener(|this, _: &ToggleWrap, _, cx| this.toggle_wrap(cx)))
            .on_action(cx.listener(|this, _: &TogglePretty, _, cx| this.toggle_pretty(cx)))
            .on_action(cx.listener(|this, _: &CycleTimestamps, _, cx| this.set_time_mode(this.prefs.time.next(), cx)))
            .on_action(cx.listener(|this, _: &JumpToLatest, _, cx| this.jump_to_latest(cx)))
            .on_action(cx.listener(|this, _: &JumpToOldest, _, cx| this.jump_to_oldest(cx)))
            .on_action(cx.listener(|this, _: &NextMatch, window, cx| this.step_match(1, window, cx)))
            .on_action(cx.listener(|this, _: &PrevMatch, window, cx| this.step_match(-1, window, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, window, cx| this.move_cursor(1, window, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, window, cx| this.move_cursor(-1, window, cx)))
            .on_action(cx.listener(|this, _: &CopyLines, _, cx| {
                if !this.copy_selection(cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                if !this.toggle_detail(window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                // With nothing to dismiss, escape is the workspace's "go back".
                if !this.cancel(window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| this.focus_filter(window, cx)))
            // The filter field and the detail panel's editor let `Escape` through when they
            // have nothing to dismiss: focus goes back to the tab, where the shortcuts work.
            .on_action(cx.listener(|this, _: &input::Escape, window, cx| window.focus(&this.focus_handle, cx)))
            .child(self.render_toolbar(cx))
            .child(self.render_chips(cx))
            .children(self.render_notices(cx))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.render_detail(cx))
            .child(self.render_status(cx))
    }
}

// ----- self-test hooks -----

/// What the Logs tab currently shows.
#[derive(Clone, Debug)]
pub(crate) struct LogsSnapshot {
    /// Name, selected, what the chip says, and the engine's sentence about the stream.
    pub containers: Vec<(String, bool, String, String)>,
    /// Rows that pass the selection and filter, and lines held in all.
    pub rows: usize,
    pub total: usize,
    pub hits: usize,
    pub filter_pending: bool,
    pub following: bool,
    pub paused: bool,
    /// Lines that arrived since following stopped.
    pub new_lines: usize,
    /// Why there is no list, if there is none.
    pub blocker: Option<String>,
    /// The status line as text.
    pub status: String,
    /// The detail panel's text, when it is open.
    pub detail: Option<String>,
    pub stats: LogStats,
    pub prefs: LogsPrefs,
    /// Rows formatted since the tab opened, and rows held formatted right now: the first
    /// grows with what was scrolled past, the second never exceeds what fits on screen.
    pub rows_formatted: u64,
    pub rows_cached: usize,
    /// The row at the top of the list as it was last painted: its index now and its line.
    pub top: Option<(usize, String)>,
    /// The filter field has keyboard focus.
    pub filter_focused: bool,
}

/// A row as the list shows it.
#[derive(Clone, Debug)]
pub(crate) struct ShownRow {
    pub container: String,
    pub level: Level,
    pub json: bool,
    pub marker: bool,
    /// A further line of the record above it (a stack frame): shown or hidden with it.
    pub continuation: bool,
    /// The row's text as drawn (pretty or raw, cut to what a row holds).
    pub text: String,
    /// The line as the container wrote it.
    pub raw: String,
}

pub(crate) trait LogsSelfTest: Sized + 'static {
    fn selftest_snapshot(&self, window: &Window, cx: &App) -> LogsSnapshot;
    /// The rows of `range` as they are drawn (clamped to the rows there are).
    fn selftest_rows(&self, range: Range<usize>) -> Vec<ShownRow>;
    /// `None` selects every container.
    fn selftest_select(&mut self, names: Option<&[&str]>, cx: &mut Context<Self>);
    fn selftest_set_filter(&mut self, text: &str, highlight: bool, window: &mut Window, cx: &mut Context<Self>);
    fn selftest_set_min_level(&mut self, level: Option<Level>, cx: &mut Context<Self>);
    /// `follow`, `wrap`, `pretty`, `time`, `previous`, `pause`, `latest`, `oldest` or `clear`,
    /// as the toolbar does it; false for anything else.
    fn selftest_press(&mut self, control: &str, cx: &mut Context<Self>) -> bool;
    /// Clicks row `index`; the detail panel's text.
    fn selftest_open_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> Option<String>;
}

impl LogsSelfTest for LogsView {
    fn selftest_snapshot(&self, window: &Window, cx: &App) -> LogsSnapshot {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        let containers = self.stream.logs.containers();
        let top = self.viewport.top().and_then(|top| {
            let index = top.mark.find(&snapshot)?;
            Some((index, snapshot.row(index)?.text.to_owned()))
        });
        let status: Vec<String> = status_parts(&self.status_input()).into_iter().map(|(text, _)| text).collect();
        LogsSnapshot {
            rows: snapshot.len(),
            total: snapshot.total_lines(),
            hits: snapshot.hit_count(),
            filter_pending: snapshot.filter_pending(),
            following: self.viewport.following(),
            paused: self.stream.logs.is_paused(),
            new_lines: self.new_lines,
            blocker: blocker(&self.stream.logs.pod_status(), &containers, snapshot.total_lines())
                .map(|blocker| format!("{blocker:?}")),
            containers: containers
                .iter()
                .map(|c| (c.info.name.to_string(), c.selected, chip_state(c).status, c.stream.describe()))
                .collect(),
            status: status.join(" · "),
            detail: self.detail.as_ref().map(|detail| detail.text.to_string()),
            stats: self.stream.logs.stats(),
            prefs: self.prefs.clone(),
            rows_formatted: self.rows.built,
            rows_cached: self.rows.held(),
            top,
            filter_focused: self.input.read(cx).focus_handle(cx).is_focused(window),
        }
    }

    fn selftest_rows(&self, range: Range<usize>) -> Vec<ShownRow> {
        let view = self.stream.view.clone();
        let snapshot = view.snapshot();
        let format = self.row_format();
        snapshot
            .rows(range)
            .map(|row| ShownRow {
                container: snapshot.container_name(row.container).to_owned(),
                level: row.level,
                json: row.json,
                marker: row.kind == RowKind::Marker,
                continuation: row.kind == RowKind::Continuation,
                text: RowView::build(&row, &snapshot, format).text.to_string(),
                raw: row.text.to_owned(),
            })
            .collect()
    }

    fn selftest_select(&mut self, names: Option<&[&str]>, cx: &mut Context<Self>) {
        let selection = match names {
            None => ContainerSelection::All,
            Some(names) => ContainerSelection::Only(names.iter().map(|name| Arc::from(*name)).collect()),
        };
        self.set_selection(selection, cx);
    }

    fn selftest_set_filter(&mut self, text: &str, highlight: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.prefs.mode = if highlight { TextMode::Highlight } else { TextMode::Filter };
        self.set_text(text, window, cx);
    }

    fn selftest_set_min_level(&mut self, level: Option<Level>, cx: &mut Context<Self>) {
        self.set_min_level(level, cx);
    }

    fn selftest_press(&mut self, control: &str, cx: &mut Context<Self>) -> bool {
        match control {
            "follow" => self.toggle_follow(cx),
            "wrap" => self.toggle_wrap(cx),
            "pretty" => self.toggle_pretty(cx),
            "time" => self.set_time_mode(self.prefs.time.next(), cx),
            "previous" => self.toggle_previous(cx),
            "pause" => self.toggle_pause(cx),
            "latest" => self.jump_to_latest(cx),
            "oldest" => self.jump_to_oldest(cx),
            "clear" => self.clear(cx),
            _ => return false,
        }
        true
    }

    fn selftest_open_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        self.select_row(index, ScrollStrategy::Center, window, cx);
        let head = self.head?;
        if !self.open_detail(head, window, cx) {
            return None;
        }
        self.detail.as_ref().map(|detail| detail.text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use kuboid_core::logs::{LogBuffer, LogLimits, format_timestamp};
    use kuboid_core::mock::{MockCluster, MockConfig};
    use kuboid_core::provider::Connection;
    use kuboid_core::session::Session;
    use kuboid_core::types::TypeKey;
    use tokio::runtime::Handle;

    use super::*;

    const T0: i64 = 1_797_382_923_000_000_000;

    fn stamped(ts: i64, text: &str) -> String {
        format!("{} {text}\n", format_timestamp(ts, TimestampStyle::Rfc3339Nanos))
    }

    fn pod(namespace: &str, name: &str) -> ObjectRef {
        ObjectRef { ty: TypeKey::new("", "v1", "pods"), namespace: Some(namespace.into()), name: name.into() }
    }

    fn format() -> RowFormat {
        RowFormat { pretty: true, time: TimeMode::Utc, local_offset: 0, now: T0 }
    }

    #[test]
    fn the_toolbar_state_is_kept_per_tab_and_pod() {
        let (first, second) = (TabId(1), TabId(2));
        let (a, b) = (pod("default", "a"), pod("default", "b"));
        let mut states = LogsStates::default();
        assert_eq!(states.get(first, &a), LogsPrefs::default(), "nothing saved yet");

        let set = LogsPrefs {
            selection: ContainerSelection::Only(vec!["opensearch".into()]),
            text: "timeout".into(),
            mode: TextMode::Highlight,
            min_level: Some(Level::Warn),
            follow: false,
            wrap: true,
            pretty: false,
            time: TimeMode::Relative,
            previous: true,
            tail: Tail::Lines(10_000),
            ..LogsPrefs::default()
        };
        states.put(first, &a, &set);
        assert_eq!(states.get(first, &a), set, "a rebuilt pane comes back as it was left");

        // Another pod, or the same pod in another tab, starts with the display choices only.
        let fresh = states.get(first, &b);
        assert_eq!(fresh, states.get(second, &a));
        assert_eq!(
            (fresh.wrap, fresh.pretty, fresh.time, fresh.tail),
            (true, false, TimeMode::Relative, Tail::Lines(10_000))
        );
        assert_eq!((&fresh.selection, fresh.text.as_str(), fresh.previous), (&ContainerSelection::All, "", false));
        assert_eq!((fresh.min_level, fresh.follow, fresh.mode), (None, true, TextMode::Filter));

        // Saving again replaces; the store stays bounded and forgets the oldest.
        states.put(first, &a, &LogsPrefs::default());
        assert_eq!(states.get(first, &a), LogsPrefs::default());
        assert_eq!(states.saved.len(), 1);
        for n in 0..MAX_SAVED + 5 {
            states.put(first, &pod("default", &format!("pod-{n}")), &set);
        }
        assert_eq!(states.saved.len(), MAX_SAVED);
        assert_ne!(states.get(first, &pod("default", "pod-0")), set, "the oldest was forgotten");
        assert_eq!(states.get(first, &pod("default", &format!("pod-{}", MAX_SAVED + 4))), set);
    }

    #[test]
    fn preferences_become_the_engine_filter_and_options() {
        let prefs = LogsPrefs {
            text: "boom".into(),
            mode: TextMode::Highlight,
            regex: true,
            case_sensitive: true,
            min_level: None,
            hide_unknown: true,
            previous: true,
            tail: Tail::All,
            selection: ContainerSelection::Only(vec!["app".into()]),
            ..LogsPrefs::default()
        };
        let filter = prefs.filter();
        assert_eq!(
            (filter.text.as_str(), filter.mode, filter.regex, filter.case_sensitive),
            ("boom", TextMode::Highlight, true, true)
        );
        assert!(!filter.hide_unknown_level, "hiding unknown levels means nothing without a minimum level");
        assert!(LogsPrefs { min_level: Some(Level::Info), ..prefs.clone() }.filter().hide_unknown_level);
        let options = prefs.options();
        assert_eq!((options.tail_lines, options.previous, options.follow), (None, true, true));
        assert_eq!(options.containers, ContainerSelection::Only(vec!["app".into()]));
        assert_eq!(LogsPrefs::default().options(), LogOptions::default());
        assert_eq!(LogsPrefs::default().filter(), LogFilter::default());
        assert!(prefs.filter_active() && !LogsPrefs::default().filter_active());
    }

    /// The performance contract of the list: a row that stays on screen is formatted once,
    /// and only what the last frame showed is kept.
    #[test]
    fn rows_are_formatted_once_while_they_stay_on_screen() {
        let mut buffer = LogBuffer::new(&["app"], LogLimits::default());
        let lines: String =
            (0..1000).map(|n| stamped(T0 + n, &format!("{{\"msg\":\"line {n}\",\"n\":{n}}}"))).collect();
        buffer.feed(0, lines.as_bytes());
        buffer.commit();
        let view = buffer.view();
        let snapshot = view.snapshot();
        let mut cache = RowCache::default();
        let frame = |cache: &mut RowCache, range: Range<usize>| -> Vec<String> {
            cache.begin_frame();
            // The list measures its first item, then asks for the visible ones.
            for rows in [0..1, range] {
                for row in snapshot.rows(rows) {
                    cache.get(row.id, || RowView::build(&row, &snapshot, format()));
                }
            }
            let mut texts: Vec<String> = cache.current.values().map(|row| row.text.to_string()).collect();
            texts.sort();
            texts
        };

        let shown = frame(&mut cache, 500..540);
        assert_eq!((cache.built, cache.held()), (41, 41), "40 visible rows and the measured one");
        assert!(shown.contains(&"line 500  n=500".to_owned()), "{:?}", &shown[..3]);
        // The same viewport again (a hover, a selection): nothing is formatted.
        frame(&mut cache, 500..540);
        assert_eq!((cache.built, cache.held()), (41, 41));
        // Scrolled by ten rows: ten new rows, and the ten that left are forgotten.
        frame(&mut cache, 510..550);
        assert_eq!((cache.built, cache.held()), (51, 41));
        frame(&mut cache, 510..550);
        assert_eq!(cache.current.len() + cache.previous.len(), 41, "nothing but the last frame is kept");
        // A change of how rows look formats what is on screen again, and only that.
        cache.clear();
        frame(&mut cache, 510..550);
        assert_eq!((cache.built, cache.held()), (92, 41));
    }

    #[test]
    fn a_row_is_built_for_drawing() {
        let mut buffer = LogBuffer::new(&["app"], LogLimits::default());
        let wide = format!("{{\"msg\":\"wide\",\"blob\":\"{}\"}}", "x".repeat(10_000));
        buffer.feed(
            0,
            [
                stamped(T0, "{\"level\":\"warn\",\"msg\":\"slow request\",\"took\":12}"),
                stamped(T0 + 1_000_000, "plain text line"),
                stamped(T0 + 2_000_000, &wide),
            ]
            .concat()
            .as_bytes(),
        );
        buffer.commit();
        buffer
            .set_filter(LogFilter { text: "slow".into(), mode: TextMode::Highlight, ..LogFilter::default() })
            .expect("valid");
        let view = buffer.view();
        let snapshot = view.snapshot();
        let rows: Vec<RowView> = snapshot.rows(0..3).map(|row| RowView::build(&row, &snapshot, format())).collect();

        assert_eq!(&*rows[0].text, "slow request  took=12");
        assert_eq!((rows[0].level, rows[0].kind, rows[0].time.len()), (Level::Warn, RowKind::Line, 12));
        assert_eq!(rows[0].runs[0], (0..4, Paint { kind: None, matched: true }), "the match is marked");
        assert!(rows[0].runs.iter().any(|(_, paint)| paint.kind == Some(SpanKind::Key)));
        assert_eq!((&*rows[1].text, rows[1].runs.len()), ("plain text line", 0));
        // A line longer than a row holds is cut and says so; its cost is bounded.
        assert!(rows[2].text.ends_with(" …") && rows[2].text.len() <= MAX_ROW_BYTES + 4, "{}", rows[2].text.len());
        // Raw mode shows the line as written; no timestamps means an empty column.
        let raw = RowView::build(
            &snapshot.row(0).expect("row"),
            &snapshot,
            RowFormat { pretty: false, time: TimeMode::Off, ..format() },
        );
        assert_eq!((&*raw.text, &*raw.time), ("{\"level\":\"warn\",\"msg\":\"slow request\",\"took\":12}", ""));
        assert_eq!(raw.runs, [(23..27, Paint { kind: None, matched: true })]);
    }

    #[test]
    fn a_line_is_found_again_after_the_rows_around_it_changed() {
        let limits = LogLimits { max_lines: 100, ..LogLimits::default() };
        let mut buffer = LogBuffer::new(&["app"], limits);
        let feed = |buffer: &mut LogBuffer, range: Range<i64>| {
            let lines: String = range.map(|n| stamped(T0 + n * 1000, &format!("line {n}"))).collect();
            buffer.feed(0, lines.as_bytes());
            buffer.commit();
        };
        feed(&mut buffer, 0..100);
        let view = buffer.view();
        let (early, late) = {
            let snapshot = view.snapshot();
            let mark = |index: usize| Mark::of(&snapshot.row(index).expect("row"));
            assert_eq!((mark(10).locate(&snapshot), mark(90).locate(&snapshot)), (10, 90));
            (mark(10), mark(90))
        };
        // Fifty more lines push at least the oldest fifty out.
        feed(&mut buffer, 100..150);
        let snapshot = view.snapshot();
        assert!(snapshot.len() <= 100 && snapshot.len() >= 60, "{}", snapshot.len());
        let moved = late.locate(&snapshot);
        assert!(moved < 90, "the line moved up with the rows above it: {moved}");
        assert_eq!(snapshot.row(moved).map(|row| row.text), Some("line 90"));
        assert_eq!(early.locate(&snapshot), 0, "a line that is gone resolves to where its time would be");
        drop(snapshot);
        // Filtered out: the nearest line by time.
        buffer.set_filter(LogFilter { text: "line 14".into(), ..LogFilter::default() }).expect("valid");
        let snapshot = view.snapshot();
        assert_eq!(snapshot.len(), 10);
        assert_eq!(late.locate(&snapshot), 0);
        let last = Mark::of(&snapshot.row(9).expect("row"));
        drop(snapshot);
        buffer.clear();
        assert_eq!(last.locate(&view.snapshot()), 0, "nothing held: no row, no panic");
    }

    /// Regression: a selection end that was no longer shown resolved to the nearest row by
    /// time, so the highlight, `cmd-c` and `enter` moved to a line the user never picked.
    #[test]
    fn a_selection_never_moves_to_a_line_that_was_not_picked() {
        let limits = LogLimits { max_lines: 100, ..LogLimits::default() };
        let mut buffer = LogBuffer::new(&["app"], limits);
        let feed = |buffer: &mut LogBuffer, range: Range<i64>| {
            let lines: String = range.map(|n| stamped(T0 + n * 1000, &format!("line {n}"))).collect();
            buffer.feed(0, lines.as_bytes());
            buffer.commit();
        };
        feed(&mut buffer, 0..100);
        let view = buffer.view();
        let mark = |index: usize| Mark::of(&view.snapshot().row(index).expect("row"));
        let (early, middle, late) = (mark(10), mark(75), mark(90));
        let copied = |from: Mark, to: Mark| export_lines(&view, Span::Between(from, to), ExportOptions::default());
        let texts = |rows: Option<(usize, usize)>| {
            let snapshot = view.snapshot();
            rows.map(|(from, to)| {
                let text = |at: usize| snapshot.row(at).expect("row").text.to_owned();
                (text(from), text(to), to - from + 1)
            })
        };
        let selected = |from: Mark, to: Mark| texts(selection_rows(&view.snapshot(), from, to));
        let range = |from: &str, to: &str, rows: usize| Some((from.to_owned(), to.to_owned(), rows));
        assert_eq!(selected(early, early), range("line 10", "line 10", 1));
        assert_eq!(selected(late, early), range("line 10", "line 90", 81));

        // Fifty more lines push the oldest ones out, `early` among them.
        feed(&mut buffer, 100..150);
        let oldest = view.snapshot().row(0).expect("row").text.to_owned();
        assert_ne!(oldest, "line 10");
        assert!(!view.snapshot().holds(early.id) && view.snapshot().holds(late.id));
        // One line that is gone selects nothing, and nothing is copied: not the oldest row.
        assert_eq!(selected(early, early), None);
        assert_eq!(copied(early, early), (String::new(), 0));
        assert_eq!(early.find(&view.snapshot()), None);
        assert_eq!(early.locate(&view.snapshot()), 0, "(the scroll anchor does fall back, by time)");
        // A range keeps what is left of it, in either order, and a line that is still there
        // is still that line.
        let rows = 91 - oldest[5..].parse::<usize>().expect("a number");
        assert_eq!(selected(early, late), range(&oldest, "line 90", rows));
        assert_eq!(selected(late, early), range(&oldest, "line 90", rows));
        assert_eq!(selected(late, late), range("line 90", "line 90", 1));
        assert_eq!(copied(late, late), ("line 90\n".to_owned(), 1));

        // Filtered out: hidden, but held. Nothing is selected while it is hidden.
        buffer.set_filter(LogFilter { text: "line 14".into(), ..LogFilter::default() }).expect("valid");
        assert_eq!(view.snapshot().len(), 10, "lines 140 to 149");
        assert!(view.snapshot().holds(late.id));
        assert_eq!((selected(late, late), copied(late, late).1), (None, 0));
        assert_eq!(selected(middle, late), None, "both ends hidden and nothing shown between them");
        // A range whose far end is hidden stops at the last row before it: no extra line.
        let shown = Mark::of(&view.snapshot().row(3).expect("row"));
        assert_eq!(selected(late, shown), range("line 140", "line 143", 4));
        assert_eq!(copied(shown, late).0, "line 140\nline 141\nline 142\nline 143\n");
        buffer.set_filter(LogFilter { text: "line 8".into(), ..LogFilter::default() }).expect("valid");
        assert_eq!(selected(middle, late), range("line 80", "line 89", 10));
        assert_eq!(selected(shown, late), None, "the ends cross: nothing of it is shown");
        // The filter goes: the selection is what it was.
        buffer.set_filter(LogFilter::default()).expect("valid");
        assert_eq!(selected(middle, late), range("line 75", "line 90", 16));

        buffer.clear();
        assert_eq!(selected(middle, late), None);
        assert!(!view.snapshot().holds(late.id));
    }

    /// Regression: rows were named by index, which changes under the cursor with every
    /// eviction, so a click (mouse down and up on the same element) was often not one.
    #[test]
    fn a_row_keeps_its_element_id_while_the_rows_above_it_are_evicted() {
        let limits = LogLimits { max_lines: 100, ..LogLimits::default() };
        let mut buffer = LogBuffer::new(&["app"], limits);
        let feed = |buffer: &mut LogBuffer, range: Range<i64>| {
            // Every other line empty, several per timestamp: ids still differ.
            let lines: String = range
                .map(|n| stamped(T0 + n / 4, &if n % 2 == 0 { format!("line {n}") } else { String::new() }))
                .collect();
            buffer.feed(0, lines.as_bytes());
            buffer.commit();
        };
        feed(&mut buffer, 0..100);
        let view = buffer.view();
        let keys = |view: &LogView| -> Vec<(String, u64)> {
            let snapshot = view.snapshot();
            snapshot
                .rows(0..snapshot.len())
                .map(|row| (row.text.to_owned(), RowView::build(&row, &snapshot, format()).key))
                .collect()
        };
        let before = keys(&view);
        let mut distinct: Vec<u64> = before.iter().map(|(_, key)| *key).collect();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), 100, "no two rows share an element id");

        feed(&mut buffer, 100..140);
        let after = keys(&view);
        let at = |rows: &[(String, u64)], text: &str| rows.iter().position(|(row, _)| row == text).expect("the row");
        let (was, is) = (at(&before, "line 90"), at(&after, "line 90"));
        assert!(is < was, "the row moved up: {was} to {is}");
        assert_eq!(before[was].1, after[is].1, "and is the same element");
    }

    #[test]
    fn lines_are_exported_between_two_marks_in_either_order() {
        let mut buffer = LogBuffer::new(&["app", "sidecar"], LogLimits::default());
        let lines: String = (0..10).map(|n| stamped(T0 + n * 1000, &format!("line {n}"))).collect();
        buffer.feed(0, lines.as_bytes());
        buffer.feed(1, stamped(T0 + 4500, "between").as_bytes());
        buffer.commit();
        let view = buffer.view();
        let (third, sixth) = {
            let snapshot = view.snapshot();
            (Mark::of(&snapshot.row(3).expect("row")), Mark::of(&snapshot.row(6).expect("row")))
        };
        let raw = "line 3\nline 4\nbetween\nline 5\n";
        assert_eq!(export_lines(&view, Span::Between(third, sixth), ExportOptions::default()), (raw.to_owned(), 4));
        assert_eq!(export_lines(&view, Span::Between(sixth, third), ExportOptions::default()).0, raw);
        assert_eq!(export_lines(&view, Span::Between(third, third), ExportOptions::default()), ("line 3\n".into(), 1));
        // A saved file names the time and, with several containers, the container.
        let options = ExportOptions { timestamps: Some(TimestampStyle::Rfc3339Millis), container_names: true };
        let (saved, count) = export_lines(&view, Span::All, options);
        assert_eq!(count, 11);
        assert!(
            saved.lines().nth(5).is_some_and(|line| line.contains("sidecar") && line.ends_with("between")),
            "{saved}"
        );
        assert!(saved.starts_with("20") && saved.lines().all(|line| line.contains('T')), "{saved}");
        buffer.clear();
        assert_eq!(export_lines(&view, Span::Between(third, sixth), ExportOptions::default()), (String::new(), 0));
    }

    async fn until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(found) = check() {
                return found;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    /// What the tab relies on, against the mock API server: the toolbar's choices reach the
    /// cluster as request parameters, and dropping the session (what leaving the tab does)
    /// closes every stream.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_session_asks_for_what_the_toolbar_says_and_closes_with_it() {
        let config = MockConfig { opensearch_clusters: 1, log_firehose_lines_per_second: 200, ..MockConfig::small() };
        let (namespace, name) = config.opensearch_cluster(0).expect("an OpenSearch cluster");
        let cluster = MockCluster::start(config, &Handle::current()).expect("start the mock cluster");
        let connection = Connection {
            config: cluster.kube_config(),
            display_name: "mock".into(),
            detail: "test".into(),
            default_namespace: None,
            cleanup: None,
        };
        let session = Session::connect(connection, Handle::current()).await.expect("connect");
        let target = pod(&namespace, &format!("{name}-nodes-green-0"));

        let prefs = LogsPrefs {
            selection: ContainerSelection::Only(vec!["opensearch".into(), "security-proxy".into()]),
            tail: Tail::Lines(100),
            min_level: Some(Level::Warn),
            ..LogsPrefs::default()
        };
        let options = LogOptions { deselect_grace: Duration::from_millis(200), ..prefs.options() };
        let logs = session.pod_logs(&target, options);
        logs.set_filter(prefs.filter()).expect("valid");
        until("two streams", || (cluster.active_log_streams() == 2).then_some(())).await;
        let view = logs.view();
        until("warnings to arrive", || (!view.snapshot().is_empty() && !view.filter_pending()).then_some(())).await;
        {
            let snapshot = view.snapshot();
            assert!(
                snapshot.rows(0..snapshot.len()).all(|row| row.level >= Level::Warn || row.level == Level::Unknown)
            );
            assert!(snapshot.total_lines() > snapshot.len(), "the other lines are held, not shown");
        }
        let requests = cluster.log_requests();
        let mut asked: Vec<&str> = requests.iter().map(|request| request.container.as_str()).collect();
        asked.sort_unstable();
        assert_eq!(asked, ["opensearch", "security-proxy"], "only the selected containers are read");
        assert!(requests.iter().all(|r| r.tail_lines == Some(100) && r.follow && !r.previous && r.timestamps));
        let containers = logs.containers();
        assert_eq!(containers.len(), 8);
        assert_eq!(
            selected_count(&prefs.selection, &containers.iter().map(|c| c.info.name.clone()).collect::<Vec<_>>()),
            2
        );

        // A tab in the background deselects everything: past the grace period nothing is
        // read, the lines stay, and coming back resumes without asking for history again.
        let held = view.snapshot().total_lines();
        logs.set_containers(ContainerSelection::Only(Vec::new()));
        until("the rows to be hidden", || view.snapshot().is_empty().then_some(())).await;
        assert!(view.snapshot().total_lines() >= held, "hidden, not dropped");
        until("the background streams to close", || (cluster.active_log_streams() == 0).then_some(())).await;
        let asked = cluster.log_requests().len();
        logs.set_containers(prefs.selection.clone());
        until("the streams to resume", || (cluster.active_log_streams() == 2).then_some(())).await;
        assert!(cluster.log_requests()[asked..].iter().all(|r| r.since_time.is_some()), "resumed after the last line");
        assert!(view.snapshot().total_lines() >= held);

        // Leaving the tab drops the session.
        drop(logs);
        until("the streams to close", || (cluster.active_log_streams() == 0).then_some(())).await;
        assert!(view.snapshot().total_lines() > 0, "a view outlives its session without streams");

        // Coming back with "previous instance" asks for that, without following anything new.
        let previous =
            LogsPrefs { previous: true, selection: ContainerSelection::Only(vec!["opensearch".into()]), ..prefs };
        let before = cluster.log_requests().len();
        let logs = session.pod_logs(&target, previous.options());
        until("the previous instance to be asked for", || (cluster.log_requests().len() > before).then_some(())).await;
        assert!(cluster.log_requests()[before..].iter().all(|r| r.previous && r.container == "opensearch"));
        drop(logs);
        until("the streams to close again", || (cluster.active_log_streams() == 0).then_some(())).await;
    }
}
