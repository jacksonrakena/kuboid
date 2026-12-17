// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! [`LogSession`]: the logs of one pod, live.
//!
//! A session watches the pod to learn its containers (init, regular, ephemeral; new ones are
//! picked up as they appear), runs one stream task per selected container, and flushes what
//! the streams produce into the shared view at most every [`FLUSH_INTERVAL`]. Everything
//! heavy happens on the session's tokio runtime; the methods here only flip switches and
//! read counters, so they are safe to call from the UI thread — also while it holds a
//! [`LogSnapshot`](super::LogSnapshot): nothing here, and nothing the session's own task does
//! while it holds the control lock, ever waits for the lock a snapshot holds.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};

use super::filter::{Compiled, ContainerMask, FilterError, LogFilter};
use super::pod::{ContainerInfo, containers_of};
use super::store::{Batch, MAX_CONTAINERS};
use super::stream::{self, Ctl, Slot, StreamState, StreamTask};
use super::view::{LogLimits, LogUpdates, LogView, ViewShared, flush};
use crate::object::{ObjectEvent, ObjectWatch};
use crate::session::{Core, Session, Task, closed_error};
use crate::types::{ApiError, ObjectRef, ResourceType, WatchStatus};

/// New lines become visible at most this often, however fast they arrive.
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(40);
/// How often the per-container rates are recomputed.
const RATE_INTERVAL: Duration = Duration::from_secs(1);

/// Where in time a log read starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Since {
    /// Only lines newer than this many seconds (`sinceSeconds`).
    Seconds(u32),
    /// Only lines at or after this unix time in seconds (`sinceTime`).
    Time(i64),
}

/// Which containers of the pod are read and shown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum ContainerSelection {
    /// Every container, including ones that appear later.
    #[default]
    All,
    /// The containers with these names.
    Only(Vec<Arc<str>>),
}

impl ContainerSelection {
    pub fn includes(&self, name: &str) -> bool {
        match self {
            ContainerSelection::All => true,
            ContainerSelection::Only(names) => names.iter().any(|n| &**n == name),
        }
    }
}

/// How to read a pod's logs.
///
/// Timestamps are always requested from the server (they order the merged view and make
/// resuming possible) and stripped from the text; whether to *show* them is up to the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogOptions {
    /// Lines of history fetched per container before following (`tailLines`). `None` asks
    /// for the whole log, which for a busy container is a lot to download only to evict.
    pub tail_lines: Option<u32>,
    pub since: Option<Since>,
    /// Read the previous instance of each container (what it wrote before its last restart)
    /// instead of the current one. Such a read does not follow.
    pub previous: bool,
    /// Keep the streams open and deliver lines as they are written.
    pub follow: bool,
    /// Stop each container's first read after this many bytes (`limitBytes`).
    pub limit_bytes: Option<u64>,
    /// The initial selection.
    pub containers: ContainerSelection,
    pub limits: LogLimits,
    /// How long a deselected container's stream is kept open. Within it, selecting the
    /// container again costs nothing; after it the stream is closed and a later selection
    /// resumes from the last line held (with a marker if lines in between were lost).
    pub deselect_grace: Duration,
}

impl Default for LogOptions {
    fn default() -> Self {
        Self {
            tail_lines: Some(1000),
            since: None,
            previous: false,
            follow: true,
            limit_bytes: None,
            containers: ContainerSelection::All,
            limits: LogLimits::default(),
            deselect_grace: Duration::from_secs(15),
        }
    }
}

/// One container of the pod and what its log stream is doing.
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerStatus {
    /// The container's index: what [`LogRow::container`](super::LogRow) refers to. Stable
    /// for the life of the session.
    pub index: usize,
    /// Name, kind and the container's state according to the pod.
    pub info: ContainerInfo,
    pub selected: bool,
    pub stream: StreamState,
    /// Lines taken from the stream so far.
    pub lines_received: u64,
    pub bytes_received: u64,
    /// Lines per second over the last second.
    pub lines_per_second: f32,
    /// Lines dropped because they arrived faster than they could be shown (each run of them
    /// is marked in the view).
    pub lines_skipped: u64,
    /// Lines cut at 64 KiB.
    pub lines_truncated: u64,
    /// Lines of this container currently held, and the bytes of their text.
    pub lines_held: usize,
    pub bytes_held: usize,
    /// Times the stream had to be re-opened.
    pub reconnects: u64,
    /// How long after the session started the first line arrived.
    pub first_line_after: Option<Duration>,
}

/// Totals of a log session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogStats {
    pub lines_held: usize,
    /// Bytes held by the store: text chunks plus index.
    pub bytes_held: usize,
    pub lines_received: u64,
    pub bytes_received: u64,
    pub lines_skipped: u64,
    /// Lines dropped from the store to stay within its budget.
    pub lines_evicted: u64,
    /// Lines that have arrived but are not visible yet (the view is paused, or a flush is due).
    pub lines_pending: usize,
}

/// What is known about the pod itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodStatus {
    /// The pod has not been fetched yet.
    Loading,
    Present,
    /// The pod does not exist (any more). Lines already read stay.
    Deleted,
    /// The pod cannot be read, so its containers are unknown.
    Failed(ApiError),
}

struct Container {
    slot: Arc<Slot>,
    info: ContainerInfo,
    selected: bool,
    /// When the container was deselected, while its stream is still kept open.
    deselected_at: Option<Instant>,
    ctl: watch::Sender<Ctl>,
    /// Lines received as of the last rate tick.
    lines_at_tick: u64,
}

struct Control {
    selection: ContainerSelection,
    filter: LogFilter,
    paused: bool,
    pod: PodStatus,
    containers: Vec<Container>,
}

impl Control {
    fn mask(&self) -> ContainerMask {
        match self.selection {
            ContainerSelection::All => ContainerMask::ALL,
            ContainerSelection::Only(_) => {
                let mut mask = ContainerMask::NONE;
                let selected = self.containers.iter().enumerate().filter(|(_, container)| container.selected);
                selected.for_each(|(index, _)| mask.insert(index as u8));
                mask
            }
        }
    }
}

struct Shared {
    view: Arc<ViewShared>,
    rt: Handle,
    control: Mutex<Control>,
    /// Lines are waiting in some inbox.
    data: Arc<Notify>,
    started: Instant,
    options: Arc<LogOptions>,
}

impl Shared {
    fn control(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts applying `filter` with the current selection. The work happens on a blocking
    /// thread; readers keep seeing the previous view until it is done.
    fn apply(&self, control: &Control, filter: &LogFilter) -> Result<(), FilterError> {
        let compiled = Compiled::new(filter.clone(), control.mask())?;
        let generation = self.view.request(compiled);
        let view = self.view.clone();
        self.rt.spawn_blocking(move || view.rebuild(generation));
        Ok(())
    }
}

/// The logs of one pod: streams, selection, filter and counters. Dropping it closes every
/// stream; a [`LogView`] taken from it stays readable.
pub struct LogSession {
    shared: Arc<Shared>,
    _task: Option<Task<()>>,
}

impl Session {
    /// Starts reading the logs of `pod` (an [`ObjectRef`] of type `v1/pods`).
    ///
    /// Returns at once; containers, lines and failures show up through the session's
    /// [`LogView`] and [`LogSession::containers`]. Callable from any thread.
    pub fn pod_logs(&self, pod: &ObjectRef, options: LogOptions) -> LogSession {
        let core = self.core().clone();
        let options = Arc::new(options);
        let shared = Arc::new(Shared {
            view: ViewShared::new(&options.limits),
            rt: core.rt.clone(),
            control: Mutex::new(Control {
                selection: options.containers.clone(),
                filter: LogFilter::default(),
                paused: false,
                pod: PodStatus::Loading,
                containers: Vec::new(),
            }),
            data: Arc::new(Notify::new()),
            started: Instant::now(),
            options,
        });
        let pod_type = ResourceType {
            key: pod.ty.clone(),
            kind: "Pod".into(),
            namespaced: pod.namespace.is_some(),
            verbs: Vec::new(),
            short_names: Vec::new(),
            categories: Vec::new(),
        };
        let supervisor = Supervisor {
            shared: shared.clone(),
            core,
            base_url: format!("{}/log", pod.url_path()),
            slots: Vec::new(),
            streams: JoinSet::new(),
        };
        let pod_watch = self.watch_object(&pod_type, pod);
        let task = self.spawn(supervisor.run(pod_watch));
        if task.is_none() {
            shared.control().pod = PodStatus::Failed(closed_error());
        }
        LogSession { shared, _task: task }
    }
}

impl LogSession {
    /// The readable side: rows by index, for the UI thread.
    pub fn view(&self) -> LogView {
        LogView { shared: self.shared.view.clone() }
    }

    /// Change notifications (same as [`LogView::updates`]).
    pub fn updates(&self) -> LogUpdates {
        self.shared.view.subscribe()
    }

    /// The pod's containers in index order: regular ones first, then init, then ephemeral,
    /// then any that appeared later.
    pub fn containers(&self) -> Vec<ContainerStatus> {
        let (held, ..) = self.shared.view.held();
        let control = self.shared.control();
        let started = self.shared.started;
        control
            .containers
            .iter()
            .enumerate()
            .map(|(index, container)| {
                let slot = &container.slot;
                let held = held.get(index).copied().unwrap_or_default();
                ContainerStatus {
                    index,
                    info: container.info.clone(),
                    selected: container.selected,
                    stream: slot.state(),
                    lines_received: slot.lines.load(Ordering::Relaxed),
                    bytes_received: slot.bytes.load(Ordering::Relaxed),
                    lines_per_second: f32::from_bits(slot.rate.load(Ordering::Relaxed)),
                    lines_skipped: slot.inbox.dropped(),
                    lines_truncated: slot.truncated.load(Ordering::Relaxed),
                    lines_held: held.lines,
                    bytes_held: held.bytes,
                    reconnects: slot.reconnects.load(Ordering::Relaxed),
                    first_line_after: slot.first_line.get().map(|at| at.saturating_duration_since(started)),
                }
            })
            .collect()
    }

    pub fn pod_status(&self) -> PodStatus {
        self.shared.control().pod.clone()
    }

    pub fn selection(&self) -> ContainerSelection {
        self.shared.control().selection.clone()
    }

    /// Chooses which containers are read and shown.
    ///
    /// Showing or hiding is immediate in effect: the lines of every container that has been
    /// read stay in the store, so a container that comes back brings its history with it.
    /// A deselected container's stream is closed after [`LogOptions::deselect_grace`].
    pub fn set_containers(&self, selection: ContainerSelection) {
        let mut control = self.shared.control();
        if control.selection == selection {
            return;
        }
        control.selection = selection;
        let now = Instant::now();
        let Control { selection, containers, .. } = &mut *control;
        for container in containers.iter_mut() {
            let selected = selection.includes(&container.info.name);
            if selected == container.selected {
                continue;
            }
            container.selected = selected;
            if selected {
                container.deselected_at = None;
                // Selecting a container again also tries a request again that was refused.
                container.ctl.send_modify(|ctl| {
                    ctl.active = true;
                    ctl.retry = ctl.retry.wrapping_add(1);
                });
            } else {
                container.deselected_at = Some(now);
            }
        }
        // The text of the current filter compiled before, so it does again.
        let filter = control.filter.clone();
        let _ = self.shared.apply(&control, &filter);
    }

    /// Tries again for every selected container whose log could not be read
    /// ([`StreamState::Unavailable`]), and at once for those waiting to reconnect. A log that
    /// has ended ([`StreamState::Ended`]) is asked for again from its last line held, in case
    /// the server ended it early; lines already held are not repeated.
    pub fn retry(&self) {
        for container in self.shared.control().containers.iter().filter(|container| container.selected) {
            container.ctl.send_modify(|ctl| {
                ctl.retry = ctl.retry.wrapping_add(1);
                ctl.reread = ctl.reread.wrapping_add(1);
            });
        }
    }

    pub fn filter(&self) -> LogFilter {
        self.shared.control().filter.clone()
    }

    /// Changes level and text filtering. The visible rows are rebuilt in the background
    /// ([`LogView::filter_pending`] tells while); an invalid regular expression is refused
    /// and leaves the current filter in place.
    pub fn set_filter(&self, filter: LogFilter) -> Result<(), FilterError> {
        let mut control = self.shared.control();
        if control.filter == filter {
            return Ok(());
        }
        self.shared.apply(&control, &filter)?;
        control.filter = filter;
        Ok(())
    }

    pub fn is_paused(&self) -> bool {
        self.shared.control().paused
    }

    /// Freezes (or thaws) the view. While paused the streams keep being read, but nothing
    /// new becomes visible and nothing visible is evicted. What arrives meanwhile waits in
    /// bounded per-container queues; on resuming, anything that did not fit shows up as an
    /// "N lines skipped" marker.
    pub fn set_paused(&self, paused: bool) {
        let was = std::mem::replace(&mut self.shared.control().paused, paused);
        if was != paused {
            self.shared.data.notify_one();
            self.shared.view.touch();
        }
    }

    /// Drops every line held so far. The streams carry on from where they are. Happens
    /// shortly after the call (off the calling thread, which may be holding a snapshot).
    pub fn clear(&self) {
        let view = self.shared.view.clone();
        self.shared.rt.spawn_blocking(move || view.clear());
    }

    pub fn stats(&self) -> LogStats {
        let (held, lines_evicted, bytes_held) = self.shared.view.held();
        let control = self.shared.control();
        let slots = || control.containers.iter().map(|container| &container.slot);
        LogStats {
            lines_held: held.iter().map(|held| held.lines).sum(),
            bytes_held,
            lines_received: slots().map(|slot| slot.lines.load(Ordering::Relaxed)).sum(),
            bytes_received: slots().map(|slot| slot.bytes.load(Ordering::Relaxed)).sum(),
            lines_skipped: slots().map(|slot| slot.inbox.dropped()).sum(),
            lines_evicted,
            lines_pending: slots().map(|slot| slot.inbox.pending_lines()).sum(),
        }
    }
}

impl Drop for LogSession {
    fn drop(&mut self) {
        self.shared.view.close();
    }
}

/// The session's own task: pod events in, flushes out.
struct Supervisor {
    shared: Arc<Shared>,
    core: Arc<Core>,
    base_url: String,
    /// The containers' slots by index (a copy of what `Control` holds, to flush without it).
    slots: Vec<Arc<Slot>>,
    /// Dropping the supervisor aborts every stream task.
    streams: JoinSet<()>,
}

impl Supervisor {
    async fn run(mut self, mut pod: ObjectWatch) {
        let mut pod_open = true;
        let mut batches: Vec<Batch> = Vec::new();
        let mut last_flush = Instant::now() - FLUSH_INTERVAL;
        let mut flush_at: Option<Instant> = None;
        let mut tick = tokio::time::interval(RATE_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_tick = Instant::now();
        loop {
            tokio::select! {
                event = pod.next(), if pod_open => match event {
                    Some(event) => self.pod_event(event),
                    None => pod_open = false,
                },
                () = self.shared.data.notified(), if flush_at.is_none() => {
                    flush_at = Some((last_flush + FLUSH_INTERVAL).max(Instant::now()));
                }
                () = tokio::time::sleep_until(flush_at.unwrap_or(last_flush)), if flush_at.is_some() => {
                    flush_at = None;
                    if !self.shared.control().paused {
                        let inboxes = self.slots.iter().enumerate().map(|(index, slot)| (index as u8, &slot.inbox));
                        flush(&self.shared.view, inboxes, &mut batches);
                        last_flush = Instant::now();
                    }
                }
                _ = tick.tick() => {
                    let elapsed = last_tick.elapsed();
                    last_tick = Instant::now();
                    self.tick(elapsed);
                }
                Some(_) = self.streams.join_next(), if !self.streams.is_empty() => {}
            }
        }
    }

    fn pod_event(&mut self, event: ObjectEvent) {
        let shared = self.shared.clone();
        let mut control = shared.control();
        match event {
            ObjectEvent::Updated(pod) => {
                control.pod = PodStatus::Present;
                let mut selection_grew = false;
                for info in containers_of(pod.value()) {
                    if let Some(container) = control.containers.iter_mut().find(|c| c.info.name == info.name) {
                        container.info = info.clone();
                        container.ctl.send_if_modified(|ctl| {
                            let changed = ctl.info != info || ctl.pod_gone;
                            ctl.info = info;
                            ctl.pod_gone = false;
                            changed
                        });
                        continue;
                    }
                    let index = control.containers.len();
                    if index >= MAX_CONTAINERS {
                        continue;
                    }
                    let selected = control.selection.includes(&info.name);
                    selection_grew |= selected;
                    let slot = Arc::new(Slot::new(info.name.clone(), &shared.options.limits));
                    let (ctl, ctl_rx) = watch::channel(Ctl {
                        active: selected,
                        info: info.clone(),
                        pod_gone: false,
                        retry: 0,
                        reread: 0,
                    });
                    shared.view.add_container(info.name.clone());
                    self.streams.spawn(stream::run(StreamTask {
                        core: self.core.clone(),
                        base_url: self.base_url.clone(),
                        options: shared.options.clone(),
                        slot: slot.clone(),
                        view: shared.view.clone(),
                        data: shared.data.clone(),
                        ctl: ctl_rx,
                    }));
                    self.slots.push(slot.clone());
                    control.containers.push(Container {
                        slot,
                        info,
                        selected,
                        deselected_at: None,
                        ctl,
                        lines_at_tick: 0,
                    });
                }
                // A named selection is a set of indices to the view: it has one more now.
                if selection_grew && control.selection != ContainerSelection::All {
                    let filter = control.filter.clone();
                    let _ = shared.apply(&control, &filter);
                }
            }
            ObjectEvent::Deleted => {
                control.pod = PodStatus::Deleted;
                for container in &control.containers {
                    container.ctl.send_if_modified(|ctl| !std::mem::replace(&mut ctl.pod_gone, true));
                }
            }
            ObjectEvent::Status(WatchStatus::Failed(error)) => {
                if control.pod == PodStatus::Loading {
                    control.pod = PodStatus::Failed(error);
                }
            }
            ObjectEvent::Status(_) => return,
        }
        drop(control);
        shared.view.touch();
    }

    /// Once a second: recompute the rates, and close the streams of containers that have
    /// been deselected for longer than the grace period.
    fn tick(&mut self, elapsed: Duration) {
        let grace = self.shared.options.deselect_grace;
        let mut changed = false;
        let mut control = self.shared.control();
        for container in &mut control.containers {
            let lines = container.slot.lines.load(Ordering::Relaxed);
            let rate = (lines - container.lines_at_tick) as f32 / elapsed.as_secs_f32().max(0.001);
            container.lines_at_tick = lines;
            changed |= container.slot.rate.swap(rate.to_bits(), Ordering::Relaxed) != rate.to_bits();
            if container.deselected_at.is_some_and(|at| at.elapsed() >= grace) {
                container.deselected_at = None;
                container.ctl.send_if_modified(|ctl| std::mem::replace(&mut ctl.active, false));
            }
        }
        drop(control);
        if changed {
            self.shared.view.touch();
        }
    }
}
