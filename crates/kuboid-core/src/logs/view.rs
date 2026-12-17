// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! The shared, readable side of a log session: the store, the index of visible lines, and
//! the snapshot type the UI reads rows from.
//!
//! Locking: the store and the active index sit behind one `RwLock`. The UI takes it for
//! reading for as long as it paints a frame's rows ([`LogView::snapshot`]); the flusher takes
//! it for writing for one commit (a memcpy of the new text, a merge into the index tail, the
//! filter over the new lines). A filter change builds a second index under a separate mutex,
//! a slice at a time while holding only the *read* lock, so the UI keeps reading the old view
//! undisturbed until the new one is swapped in. Lock order is always state, then job, then
//! summary.
//!
//! Nothing a UI thread calls besides [`LogView::snapshot`] takes the state lock: counters come
//! from a summary kept beside it, "something changed" is an atomic. So a frame may hold a
//! snapshot while it asks the session for container states or totals, and (the lock being
//! taken recursively for reading) may even take a second snapshot, without ever waiting on
//! the flusher.
//!
//! The same goes for the session's own bookkeeping: nothing takes the state lock for writing
//! while it holds another lock that a UI thread may ask for. That is why the container names
//! are not part of the locked state but sit in a small mutex of their own (a leaf: nothing
//! else is taken while it is held) — registering a container must not wait for a frame that
//! is painting, because the session's control lock is held while it happens.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::sync::watch;

use super::filter::{Compiled, ContainerMask, FilterError, LogFilter, ViewIndex};
use super::parse::{
    Level, META_CONT, META_JSON, META_MARKER, META_NO_TS, META_TRUNCATED, ParsedLine, expand_line, parse_line,
};
use super::split::{Block, Inbox, Processor};
use super::store::{Batch, Budget, Entry, Held, Store};
use super::time::{TimestampStyle, write_timestamp};

/// Lines a filter rebuild looks at per slice (about a millisecond of work).
const REBUILD_SLICE: usize = 8192;
/// Most match ranges reported for one line.
const MAX_MATCH_RANGES: usize = 64;

/// Memory and pacing limits of a log view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogLimits {
    /// Most lines held across all containers; the oldest lines of the busiest containers go
    /// first.
    pub max_lines: usize,
    /// Most bytes held (text plus index), likewise.
    pub max_bytes: usize,
    /// Most lines of one container waiting to be shown; beyond it the oldest are skipped.
    pub inbox_lines: usize,
    /// Most bytes of one container waiting to be shown.
    pub inbox_bytes: usize,
}

impl Default for LogLimits {
    fn default() -> Self {
        Self { max_lines: 200_000, max_bytes: 64 * 1024 * 1024, inbox_lines: 32_768, inbox_bytes: 8 * 1024 * 1024 }
    }
}

/// Identifies one line for as long as it is held, whatever is filtered, merged or evicted
/// around it. Use it to keep a selection or a scroll anchor across updates.
///
/// No two lines held at the same time have the same id. Once a line is gone (evicted or
/// cleared) its id finds nothing ([`LogSnapshot::find_row`] gives `None`); do not keep an id
/// for longer than that, since a much later line may in principle come to carry it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LineId {
    timestamp: i64,
    location: u64,
}

/// What a row of the view is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKind {
    /// A log line (the first line of its record).
    Line,
    /// A further line of the record above it in the same container: a stack frame,
    /// `Caused by:`, an indented payload.
    Continuation,
    /// A note from the viewer, not from the container: lines skipped, reconnected, restarted.
    Marker,
}

/// One visible line, borrowed from a [`LogSnapshot`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogRow<'a> {
    pub id: LineId,
    /// Index into [`LogSession::containers`](super::LogSession::containers).
    pub container: usize,
    /// Unix nanoseconds, from the Kubernetes timestamp of the line.
    pub timestamp: i64,
    /// The line arrived without a timestamp of its own; `timestamp` is the previous line's.
    pub timestamp_inferred: bool,
    /// From a cheap look at the line when it arrived; a continuation has its record's level.
    pub level: Level,
    /// The line without its timestamp prefix, with terminal escapes removed.
    pub text: &'a str,
    pub kind: RowKind,
    /// The line is a JSON object ([`Self::parsed`] and [`Self::expanded`] make use of it).
    pub json: bool,
    /// The line was longer than 64 KiB and its tail was dropped.
    pub truncated: bool,
    /// The line's own text matches the search text.
    pub hit: bool,
}

impl<'a> LogRow<'a> {
    /// The line taken apart for display: level, message, remaining fields.
    pub fn parsed(&self) -> ParsedLine<'a> {
        parse_line(self.text)
    }

    /// The multi-line form for a detail view (pretty-printed JSON; other lines unchanged).
    pub fn expanded(&self) -> String {
        expand_line(self.text)
    }
}

/// How [`LogSnapshot::export_text`] writes lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportOptions {
    /// Prefix every line with its timestamp in this style.
    pub timestamps: Option<TimestampStyle>,
    /// Prefix every line with `[container]`.
    pub container_names: bool,
}

pub(crate) struct ViewState {
    store: Store,
    index: ViewIndex,
    removed: Vec<u32>,
}

struct Job {
    generation: u64,
    index: ViewIndex,
}

/// What the store holds, kept where reading it needs no state lock.
#[derive(Default)]
struct Summary {
    held: Vec<Held>,
    evicted: u64,
    bytes: usize,
}

/// State shared by the session, its tasks and every [`LogView`].
pub(crate) struct ViewShared {
    state: RwLock<ViewState>,
    job: Mutex<Option<Job>>,
    summary: Mutex<Summary>,
    /// Container names by index. Outside the state lock on purpose (see the module docs);
    /// replaced as a whole when a container is added, so a snapshot takes it with one clone.
    names: Mutex<Arc<[Arc<str>]>>,
    /// Bumped on every visible change (while the state lock is held, when the state changed).
    version: AtomicU64,
    /// Generation of the latest filter asked for.
    requested: AtomicU64,
    /// Generation of the filter the visible index was built for (written under the state lock).
    applied: AtomicU64,
    changed: watch::Sender<u64>,
    closed: AtomicBool,
}

impl ViewShared {
    pub(crate) fn new(limits: &LogLimits) -> Arc<Self> {
        let store = Store::new(Budget { max_lines: limits.max_lines, max_bytes: limits.max_bytes });
        Arc::new(Self {
            state: RwLock::new(ViewState {
                store,
                index: ViewIndex::new(Arc::new(Compiled::show_all())),
                removed: Vec::new(),
            }),
            job: Mutex::new(None),
            summary: Mutex::default(),
            names: Mutex::new(Arc::from(Vec::new())),
            version: AtomicU64::new(0),
            requested: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            changed: watch::Sender::new(0),
            closed: AtomicBool::new(false),
        })
    }

    /// Recursive, so that a thread which already reads never queues behind a waiting writer
    /// (which waits for that very thread).
    fn read(&self) -> RwLockReadGuard<'_, ViewState> {
        self.state.read_recursive()
    }

    fn write(&self) -> RwLockWriteGuard<'_, ViewState> {
        self.state.write()
    }

    fn job(&self) -> MutexGuard<'_, Option<Job>> {
        self.job.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Publishes a change of the state behind `state`: counters first, then the version,
    /// then (with the lock released) the wake-up.
    fn bump(&self, state: RwLockWriteGuard<'_, ViewState>) {
        {
            let mut summary = self.summary.lock().unwrap_or_else(PoisonError::into_inner);
            summary.held.clear();
            summary.held.extend_from_slice(state.store.held());
            summary.evicted = state.store.evicted();
            summary.bytes = state.store.bytes_held();
        }
        let version = self.version.fetch_add(1, Ordering::Relaxed) + 1;
        drop(state);
        self.changed.send_replace(version);
    }

    /// Registers the name of the next container (its index is the number registered before).
    /// Never takes the state lock, so it cannot wait for a reader: the session calls it with
    /// its control lock held. Call it before any line of that container is committed.
    pub(crate) fn add_container(&self, name: Arc<str>) {
        let mut names = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        *names = names.iter().cloned().chain(std::iter::once(name)).collect();
    }

    fn names(&self) -> Arc<[Arc<str>]> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Tells readers that something outside the store changed (a stream's state, say).
    /// Takes no lock.
    pub(crate) fn touch(&self) {
        let version = self.version.fetch_add(1, Ordering::Relaxed) + 1;
        self.changed.send_replace(version);
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.changed.send_modify(|version| *version += 1);
    }

    pub(crate) fn subscribe(self: &Arc<Self>) -> LogUpdates {
        LogUpdates { changed: self.changed.subscribe(), shared: self.clone() }
    }

    /// Adds newly arrived lines, evicts what no longer fits and brings the visible index up
    /// to date.
    pub(crate) fn commit(&self, batches: &[Batch]) {
        let mut guard = self.write();
        let state = &mut *guard;
        let first_changed = state.store.append(batches);
        let mut removed = std::mem::take(&mut state.removed);
        let evicted = state.store.evict(&mut removed);
        if first_changed.is_some() || evicted {
            let mut job = self.job();
            for index in std::iter::once(&mut state.index).chain(job.as_mut().map(|job| &mut job.index)) {
                if let Some(position) = first_changed {
                    index.truncate_from(position);
                }
                if evicted {
                    index.remap(&removed);
                }
            }
            drop(job);
            state.index.extend(&state.store, usize::MAX);
        }
        state.removed = removed;
        if first_changed.is_some() || evicted {
            self.bump(guard);
        }
    }

    /// Drops every held line.
    pub(crate) fn clear(&self) {
        let mut state = self.write();
        state.store.clear();
        state.index.truncate_from(0);
        if let Some(job) = self.job().as_mut() {
            job.index.truncate_from(0);
        }
        self.bump(state);
    }

    /// Asks for a different filter. The returned generation is what [`Self::rebuild`] needs.
    pub(crate) fn request(&self, compiled: Compiled) -> u64 {
        let mut job = self.job();
        let generation = self.requested.fetch_add(1, Ordering::Relaxed) + 1;
        *job = Some(Job { generation, index: ViewIndex::new(Arc::new(compiled)) });
        drop(job);
        // Readers learn that a rebuild is pending.
        self.changed.send_modify(|_| {});
        generation
    }

    /// Builds the index for filter `generation` and swaps it in. Returns early, having done
    /// nothing visible, when a newer filter has been asked for meanwhile. Blocking: run it
    /// off the UI thread.
    pub(crate) fn rebuild(&self, generation: u64) {
        loop {
            let caught_up = {
                // Not recursive: between slices a waiting flush (a writer) goes first.
                let state = self.state.read();
                let mut job = self.job();
                match job.as_mut() {
                    Some(job) if job.generation == generation => job.index.extend(&state.store, REBUILD_SLICE),
                    _ => return,
                }
            };
            if !caught_up {
                // Give a waiting flush (a writer) its turn between slices.
                std::thread::yield_now();
                continue;
            }
            let mut state = self.write();
            let mut job = self.job();
            // Lines may have arrived between the last slice and this lock: then go round again.
            let ready = match job.as_ref() {
                Some(pending) if pending.generation == generation => pending.index.built() == state.store.len(),
                _ => return,
            };
            if ready && let Some(done) = job.take() {
                drop(job);
                state.index = done.index;
                self.applied.store(generation, Ordering::Relaxed);
                self.bump(state);
                return;
            }
        }
    }

    /// Lines and text bytes held per container, lines evicted so far, bytes the store holds:
    /// as of the last commit, without the state lock.
    pub(crate) fn held(&self) -> (Vec<Held>, u64, usize) {
        let summary = self.summary.lock().unwrap_or_else(PoisonError::into_inner);
        (summary.held.clone(), summary.evicted, summary.bytes)
    }

    fn filter_pending(&self) -> bool {
        self.requested.load(Ordering::Relaxed) != self.applied.load(Ordering::Relaxed)
    }
}

/// Moves what waits in the inboxes into the view. `inboxes` yields `(container, inbox)`.
pub(crate) fn flush<'a>(view: &ViewShared, inboxes: impl Iterator<Item = (u8, &'a Inbox)>, batches: &mut Vec<Batch>) {
    let mut recycle: Vec<&'a Inbox> = Vec::new();
    for (container, inbox) in inboxes {
        let mut blocks: Vec<Block> = Vec::new();
        let skipped = inbox.take(&mut blocks);
        if !blocks.is_empty() {
            batches.push(Batch { container, skipped, blocks });
            recycle.push(inbox);
        }
    }
    if batches.is_empty() {
        return;
    }
    view.commit(batches);
    for (batch, inbox) in batches.drain(..).zip(recycle) {
        inbox.recycle(batch.blocks.into_iter());
    }
}

/// A cheap, clonable handle for reading a log view from the UI thread.
#[derive(Clone)]
pub struct LogView {
    pub(crate) shared: Arc<ViewShared>,
}

impl LogView {
    /// A consistent view of the visible lines. Holds a read lock: take it, paint, drop it.
    /// Never hold it across an `await` or keep it between frames: new lines wait for it.
    ///
    /// While holding one it is fine to call anything on the [`LogSession`](super::LogSession)
    /// or this view (including taking another snapshot) except
    /// [`LogBuffer`]'s `commit`, `clear`, `set_filter` and `set_containers`, which need the
    /// lock for themselves.
    pub fn snapshot(&self) -> LogSnapshot<'_> {
        let state = self.shared.read();
        // After the lock: a container is named before its first line is committed, so every
        // line this snapshot can see has its name here.
        let names = self.shared.names();
        let pending = self.shared.filter_pending();
        let version = self.shared.version.load(Ordering::Relaxed);
        LogSnapshot { state, names, pending, version }
    }

    /// Whether a filter or container-selection change is still being applied (the snapshot
    /// then still shows the previous one).
    pub fn filter_pending(&self) -> bool {
        self.shared.filter_pending()
    }

    /// Change notifications for this view.
    pub fn updates(&self) -> LogUpdates {
        self.shared.subscribe()
    }
}

/// Tells when a log view has changed. Changes are coalesced: however fast lines arrive, a
/// view changes at most about 25 times a second.
pub struct LogUpdates {
    changed: watch::Receiver<u64>,
    shared: Arc<ViewShared>,
}

impl LogUpdates {
    /// Waits for the next change: new or evicted lines, a filter taking effect, a container
    /// or stream changing state. `false` once the session is gone. Awaitable from any
    /// executor.
    pub async fn changed(&mut self) -> bool {
        if self.shared.closed.load(Ordering::Relaxed) {
            return false;
        }
        self.changed.changed().await.is_ok() && !self.shared.closed.load(Ordering::Relaxed)
    }
}

/// The visible lines at one moment. Rows are addressed by index `0..len()`, oldest first.
pub struct LogSnapshot<'a> {
    state: RwLockReadGuard<'a, ViewState>,
    names: Arc<[Arc<str>]>,
    pending: bool,
    version: u64,
}

impl LogSnapshot<'_> {
    /// Number of visible rows.
    pub fn len(&self) -> usize {
        self.state.index.rows().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Lines held, visible or not.
    pub fn total_lines(&self) -> usize {
        self.state.store.len()
    }

    /// Bytes held by the store: text chunks plus index.
    pub fn bytes_held(&self) -> usize {
        self.state.store.bytes_held()
    }

    /// Changes whenever anything a reader can see has changed.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// The filter these rows were selected with.
    pub fn filter(&self) -> &LogFilter {
        &self.state.index.compiled().filter
    }

    /// A newer filter or container selection is being applied; these rows still show the
    /// previous one.
    pub fn filter_pending(&self) -> bool {
        self.pending
    }

    /// Name of a container by index (empty for an unknown index).
    pub fn container_name(&self, container: usize) -> &str {
        self.names.get(container).map_or("", |name| name)
    }

    fn make_row(&self, position: u32) -> LogRow<'_> {
        let state = &*self.state;
        let entry = state.store.entry(position as usize);
        let kind = if entry.meta & META_MARKER != 0 {
            RowKind::Marker
        } else if entry.meta & META_CONT != 0 {
            RowKind::Continuation
        } else {
            RowKind::Line
        };
        LogRow {
            id: line_id(entry),
            container: usize::from(entry.container),
            timestamp: entry.ts,
            timestamp_inferred: entry.meta & (META_NO_TS | META_MARKER) != 0,
            level: Level::from_bits(entry.meta),
            // The processor only ever stores valid UTF-8.
            text: std::str::from_utf8(state.store.text(entry)).unwrap_or(""),
            kind,
            json: entry.meta & META_JSON != 0,
            truncated: entry.meta & META_TRUNCATED != 0,
            hit: state.index.compiled().has_text() && state.index.hits().binary_search(&position).is_ok(),
        }
    }

    /// Row `index`, if there is one.
    pub fn row(&self, index: usize) -> Option<LogRow<'_>> {
        self.state.index.rows().get(index).map(|position| self.make_row(*position))
    }

    /// The rows in `range` (clamped to what exists), oldest first.
    pub fn rows(&self, range: Range<usize>) -> impl ExactSizeIterator<Item = LogRow<'_>> + '_ {
        let rows = self.state.index.rows();
        let end = range.end.min(rows.len());
        rows[range.start.min(end)..end].iter().map(|position| self.make_row(*position))
    }

    /// Store positions of the held lines with this id (at most one: ids are unique).
    fn positions_of(&self, id: LineId) -> impl Iterator<Item = u32> + '_ {
        let entries = self.state.store.entries();
        let start = entries.partition_point(|entry| entry.ts < id.timestamp);
        let same_time = entries[start..].iter().take_while(move |entry| entry.ts == id.timestamp);
        same_time.enumerate().filter(move |(_, entry)| line_id(entry) == id).map(move |(at, _)| (start + at) as u32)
    }

    /// The row index of a line, if it is still held and visible.
    pub fn find_row(&self, id: LineId) -> Option<usize> {
        let rows = self.state.index.rows();
        // All the same, an entry that is filtered out never hides a visible one.
        self.positions_of(id).find_map(|position| rows.binary_search(&position).ok())
    }

    /// Whether a line is still held, visible or not: a line that is merely filtered out or
    /// belongs to a deselected container comes back, one that was evicted or cleared does not.
    pub fn holds(&self, id: LineId) -> bool {
        self.positions_of(id).next().is_some()
    }

    /// The first visible row at or after `timestamp` (unix nanoseconds); `len()` when every
    /// row is older.
    pub fn row_at_time(&self, timestamp: i64) -> usize {
        let store = &self.state.store;
        self.state.index.rows().partition_point(|position| store.entry(*position as usize).ts < timestamp)
    }

    /// Lines whose own text matches the search text (zero without one).
    pub fn hit_count(&self) -> usize {
        self.state.index.hits().len()
    }

    /// The row index of match number `hit` (`0..hit_count()`, oldest first).
    pub fn hit_row(&self, hit: usize) -> Option<usize> {
        let position = self.state.index.hits().get(hit)?;
        self.state.index.rows().binary_search(position).ok()
    }

    /// The number of the first match at or after row `row`; `hit_count()` when there is none.
    /// With [`Self::hit_row`] this gives "next match" and "previous match".
    pub fn first_hit_from(&self, row: usize) -> usize {
        let hits = self.state.index.hits();
        match self.state.index.rows().get(row) {
            Some(position) => hits.partition_point(|hit| hit < position),
            None => hits.len(),
        }
    }

    /// Byte ranges of `text` that match the search text, for highlighting.
    pub fn match_ranges(&self, text: &str) -> Vec<Range<usize>> {
        self.state.index.compiled().match_ranges(text, MAX_MATCH_RANGES)
    }

    /// The rows in `range` as text, one line each, for the clipboard or a file.
    pub fn export_text(&self, range: Range<usize>, options: &ExportOptions) -> String {
        let rows = self.rows(range);
        let mut out = String::with_capacity(rows.len() * 160);
        for row in rows {
            if let Some(style) = options.timestamps {
                write_timestamp(&mut out, row.timestamp, style);
                out.push(' ');
            }
            if options.container_names {
                out.push('[');
                out.push_str(self.container_name(row.container));
                out.push_str("] ");
            }
            out.push_str(row.text);
            out.push('\n');
        }
        out
    }
}

/// The line's timestamp and where its text is. The store gives every held line a place of
/// its own (an empty line too), which is what makes this unique.
fn line_id(entry: &Entry) -> LineId {
    LineId { timestamp: entry.ts, location: u64::from(entry.chunk) << 32 | u64::from(entry.offset) }
}

// ---------------------------------------------------------------------------------------------
// Offline pipeline
// ---------------------------------------------------------------------------------------------

/// The log pipeline without a cluster: feed it the bytes of each container's stream (as the
/// API server sends them with `timestamps=true`) and read the result through a [`LogView`].
///
/// This is exactly what a [`LogSession`](super::LogSession) runs behind its connections —
/// splitting, classification, bounded hand-off, merge, eviction, filtering — driven
/// synchronously. It exists for tests and benchmarks, and for showing logs that come from
/// somewhere other than a live pod.
pub struct LogBuffer {
    view: Arc<ViewShared>,
    feeds: Vec<(Processor, Inbox)>,
    filter: LogFilter,
    mask: ContainerMask,
    batches: Vec<Batch>,
}

impl LogBuffer {
    /// A buffer for containers with these names; container `i` is `containers[i]`.
    pub fn new(containers: &[&str], limits: LogLimits) -> Self {
        let view = ViewShared::new(&limits);
        let feeds = containers
            .iter()
            .take(super::store::MAX_CONTAINERS)
            .map(|name| {
                view.add_container(Arc::from(*name));
                (Processor::new(), Inbox::new(limits.inbox_lines, limits.inbox_bytes))
            })
            .collect();
        Self { view, feeds, filter: LogFilter::default(), mask: ContainerMask::ALL, batches: Vec::new() }
    }

    /// The next bytes of a container's stream; they may end anywhere, even inside a line.
    /// Lines wait (bounded: beyond the inbox limits the oldest are skipped) until
    /// [`Self::commit`].
    pub fn feed(&mut self, container: usize, chunk: &[u8]) {
        if let Some((processor, inbox)) = self.feeds.get_mut(container) {
            processor.feed(chunk, inbox);
        }
    }

    /// The container's stream is over: a last line without a terminator is taken as it is.
    pub fn finish(&mut self, container: usize) {
        if let Some((processor, inbox)) = self.feeds.get_mut(container) {
            processor.finish(true, inbox);
        }
    }

    /// Makes everything fed so far visible: what a session does every few tens of
    /// milliseconds.
    pub fn commit(&mut self) {
        let inboxes = self.feeds.iter().enumerate().map(|(container, (_, inbox))| (container as u8, inbox));
        flush(&self.view, inboxes, &mut self.batches);
    }

    pub fn view(&self) -> LogView {
        LogView { shared: self.view.clone() }
    }

    /// Applies a filter, rebuilding the visible index before returning.
    pub fn set_filter(&mut self, filter: LogFilter) -> Result<(), FilterError> {
        let compiled = Compiled::new(filter.clone(), self.mask)?;
        self.filter = filter;
        let generation = self.view.request(compiled);
        self.view.rebuild(generation);
        Ok(())
    }

    /// Shows only these containers (`None` for all), rebuilding the visible index before
    /// returning.
    pub fn set_containers(&mut self, containers: Option<&[usize]>) {
        self.mask = match containers {
            None => ContainerMask::ALL,
            Some(containers) => {
                let mut mask = ContainerMask::NONE;
                containers.iter().filter_map(|c| u8::try_from(*c).ok()).for_each(|c| mask.insert(c));
                mask
            }
        };
        // The text was accepted before, so it still compiles.
        if let Ok(compiled) = Compiled::new(self.filter.clone(), self.mask) {
            let generation = self.view.request(compiled);
            self.view.rebuild(generation);
        }
    }

    /// Drops every held line.
    pub fn clear(&mut self) {
        self.view.clear();
    }

    /// Lines accepted from a container's stream so far.
    pub fn lines_received(&self, container: usize) -> u64 {
        self.feeds.get(container).map_or(0, |(processor, _)| processor.tally().lines)
    }

    /// Lines of a container skipped because they were fed faster than they were committed.
    pub fn lines_skipped(&self, container: usize) -> u64 {
        self.feeds.get(container).map_or(0, |(_, inbox)| inbox.dropped())
    }

    /// Lines dropped from the store to stay within its budget.
    pub fn lines_evicted(&self) -> u64 {
        self.view.held().1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::filter::TextMode;
    use crate::logs::time::{NANOS, format_timestamp};

    const T0: i64 = 1_797_382_923 * NANOS;

    fn stamped(ts: i64, text: &str) -> String {
        format!("{} {text}\n", format_timestamp(ts, TimestampStyle::Rfc3339Nanos))
    }

    fn texts(view: &LogView) -> Vec<String> {
        let snapshot = view.snapshot();
        snapshot.rows(0..snapshot.len()).map(|row| row.text.to_owned()).collect()
    }

    #[test]
    fn rows_carry_everything_a_renderer_needs() {
        let mut buffer = LogBuffer::new(&["app", "sidecar"], LogLimits::default());
        buffer.feed(
            0,
            [
                stamped(T0, "[2026-12-16T01:02:03,000][ERROR][o.o.Foo] [n1] failed"),
                stamped(T0 + 2, "\tat org.opensearch.Foo.bar(Foo.java:1)"),
                stamped(T0 + 4, "{\"level\":\"warn\",\"msg\":\"slow\",\"took\":12}"),
            ]
            .concat()
            .as_bytes(),
        );
        buffer.feed(1, stamped(T0 + 1, "\x1b[32mINFO\x1b[0m ready").as_bytes());
        buffer.feed(1, b"no timestamp here\n");
        buffer.commit();
        let view = buffer.view();
        let snapshot = view.snapshot();
        assert_eq!((snapshot.len(), snapshot.total_lines()), (5, 5));
        let rows: Vec<LogRow<'_>> = snapshot.rows(0..usize::MAX).collect();
        let summary: Vec<(usize, Level, RowKind, bool, &str)> =
            rows.iter().map(|r| (r.container, r.level, r.kind, r.json, r.text)).collect();
        assert_eq!(
            summary,
            [
                (0, Level::Error, RowKind::Line, false, "[2026-12-16T01:02:03,000][ERROR][o.o.Foo] [n1] failed"),
                (1, Level::Info, RowKind::Line, false, "INFO ready"),
                (1, Level::Unknown, RowKind::Line, false, "no timestamp here"),
                (0, Level::Error, RowKind::Continuation, false, "\tat org.opensearch.Foo.bar(Foo.java:1)"),
                (0, Level::Warn, RowKind::Line, true, "{\"level\":\"warn\",\"msg\":\"slow\",\"took\":12}"),
            ]
        );
        assert_eq!(rows[0].timestamp, T0);
        assert!(rows[2].timestamp_inferred && !rows[1].timestamp_inferred);
        assert_eq!(rows[2].timestamp, T0 + 1);
        assert_eq!(rows[4].parsed().compact(), "slow took=12");
        assert_eq!(rows[4].expanded(), "{\n  \"level\": \"warn\",\n  \"msg\": \"slow\",\n  \"took\": 12\n}");
        assert_eq!(rows[0].parsed().message, "failed");
        assert_eq!(snapshot.container_name(1), "sidecar");
        assert_eq!(snapshot.container_name(9), "");
        // Ids find their rows again; out-of-range reads are empty, not panics.
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(snapshot.find_row(row.id), Some(index));
        }
        assert!(snapshot.row(5).is_none());
        assert_eq!(snapshot.rows(3..99).len(), 2);
        assert_eq!(snapshot.rows(7..9).len(), 0);
        assert_eq!(snapshot.row_at_time(T0 + 2), 3);
        assert_eq!(snapshot.row_at_time(T0 + 99), 5);

        assert_eq!(
            snapshot.export_text(0..2, &ExportOptions::default()),
            "[2026-12-16T01:02:03,000][ERROR][o.o.Foo] [n1] failed\nINFO ready\n"
        );
        assert_eq!(
            snapshot.export_text(
                1..2,
                &ExportOptions { timestamps: Some(TimestampStyle::Rfc3339Nanos), container_names: true }
            ),
            "2026-12-16T01:02:03.000000001Z [sidecar] INFO ready\n"
        );
    }

    /// Regression: an empty line and the line after it, stamped alike, had the same id, and
    /// `find_row` gave up at the first of the two even when that one was filtered out.
    #[test]
    fn every_held_line_has_an_id_of_its_own() {
        let mut buffer = LogBuffer::new(&["a", "b"], LogLimits::default());
        // Same instant: an empty line, a line, two more empty ones, a line without a
        // timestamp (which takes the previous line's), and a second container doing the same.
        let same = "2026-12-16T01:02:03.5Z \n2026-12-16T01:02:03.5Z second\n2026-12-16T01:02:03.5Z \n\nlast\n";
        buffer.feed(0, same.as_bytes());
        buffer.feed(1, same.as_bytes());
        buffer.commit();
        let view = buffer.view();
        let ids: Vec<LineId> = {
            let snapshot = view.snapshot();
            assert_eq!(snapshot.len(), 10);
            let rows: Vec<LogRow<'_>> = snapshot.rows(0..10).collect();
            assert!(rows.iter().all(|row| row.timestamp == rows[0].timestamp));
            for (index, row) in rows.iter().enumerate() {
                assert_eq!(snapshot.find_row(row.id), Some(index), "row {index} {:?}", row.text);
            }
            rows.iter().map(|row| row.id).collect()
        };
        let mut distinct = ids.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), ids.len(), "{ids:?}");

        // With the empty lines filtered out, the others are still found by their ids.
        buffer.set_filter(LogFilter { text: "s".to_owned(), ..LogFilter::default() }).expect("valid");
        let snapshot = view.snapshot();
        let found: Vec<Option<usize>> = ids.iter().map(|id| snapshot.find_row(*id)).collect();
        assert_eq!(found, [None, Some(0), None, None, Some(1), None, Some(2), None, None, Some(3)]);
        assert_eq!(snapshot.row(2).map(|row| (row.container, row.text)), Some((1, "second")));
        // Hidden is not gone: every one of them is still held, until the store is cleared.
        assert!(ids.iter().all(|id| snapshot.holds(*id)));
        drop(snapshot);
        buffer.clear();
        let snapshot = view.snapshot();
        assert!(ids.iter().all(|id| !snapshot.holds(*id) && snapshot.find_row(*id).is_none()));
    }

    #[test]
    fn filters_apply_to_what_is_there_and_to_what_arrives() {
        let mut buffer = LogBuffer::new(&["a", "b"], LogLimits::default());
        let lines = |from: i64, to: i64, tag: &str| -> String {
            (from..to)
                .map(|n| stamped(T0 + n * 10, &format!("{tag} line {n} {}", if n % 3 == 0 { "fizz" } else { "" })))
                .collect()
        };
        buffer.feed(0, lines(0, 10, "a").as_bytes());
        buffer.feed(1, lines(0, 10, "b").as_bytes());
        buffer.commit();
        let view = buffer.view();
        assert_eq!(view.snapshot().len(), 20);
        let version = view.snapshot().version();

        buffer.set_filter(LogFilter { text: "FIZZ".to_owned(), ..LogFilter::default() }).expect("valid");
        assert_eq!(view.snapshot().len(), 8);
        assert!(view.snapshot().version() > version);
        assert!(!view.filter_pending());
        // New lines are filtered as they arrive, without a rebuild.
        buffer.feed(0, lines(10, 16, "a").as_bytes());
        buffer.commit();
        assert_eq!(view.snapshot().len(), 10);
        assert_eq!(texts(&view).last().map(String::as_str), Some("a line 15 fizz"));

        buffer.set_containers(Some(&[1]));
        assert_eq!(texts(&view), ["b line 0 fizz", "b line 3 fizz", "b line 6 fizz", "b line 9 fizz"]);
        // The other container's lines are still held and come back at once.
        assert_eq!(view.snapshot().total_lines(), 26);
        buffer.set_containers(None);
        assert_eq!(view.snapshot().len(), 10);

        // Highlight mode: everything stays, matches can be stepped through.
        buffer
            .set_filter(LogFilter { text: "fizz".to_owned(), mode: TextMode::Highlight, ..LogFilter::default() })
            .expect("valid");
        let snapshot = view.snapshot();
        assert_eq!((snapshot.len(), snapshot.hit_count()), (26, 10));
        let hit_rows: Vec<usize> = (0..snapshot.hit_count()).filter_map(|hit| snapshot.hit_row(hit)).collect();
        assert_eq!(hit_rows.len(), 10);
        assert!(hit_rows.iter().all(|row| snapshot.row(*row).is_some_and(|r| r.hit && r.text.ends_with("fizz"))));
        assert_eq!(snapshot.rows(0..26).filter(|row| row.hit).count(), 10);
        // "Next match" from a row between two matches, and from past the last one.
        let after = hit_rows[1] + 1;
        assert_eq!(snapshot.hit_row(snapshot.first_hit_from(after)), Some(hit_rows[2]));
        assert_eq!(snapshot.first_hit_from(hit_rows[9] + 1), 10);
        assert_eq!(snapshot.first_hit_from(999), 10);
        assert_eq!(snapshot.match_ranges("a line 3 fizz").first(), Some(&(9..13)));
        drop(snapshot);

        // A bad pattern is refused and leaves the current filter alone.
        let bad = LogFilter { text: "(".to_owned(), regex: true, ..LogFilter::default() };
        assert!(buffer.set_filter(bad).is_err());
        assert_eq!(view.snapshot().filter().text, "fizz");

        buffer.clear();
        assert_eq!((view.snapshot().len(), view.snapshot().total_lines()), (0, 0));
        buffer.feed(1, lines(20, 22, "b").as_bytes());
        buffer.commit();
        assert_eq!(view.snapshot().len(), 2);
    }

    #[test]
    fn a_firehose_is_bounded_and_does_not_push_out_a_quiet_container() {
        let limits =
            LogLimits { max_lines: 5_000, max_bytes: 1024 * 1024, inbox_lines: 2_000, inbox_bytes: usize::MAX };
        let mut buffer = LogBuffer::new(&["quiet", "firehose"], limits);
        let view = buffer.view();
        buffer.feed(0, (0..100).map(|n| stamped(T0 + n, &format!("quiet {n}"))).collect::<String>().as_bytes());
        buffer.commit();
        let mut peak = 0;
        for burst in 0..200i64 {
            let chunk: String =
                (0..500).map(|n| stamped(T0 + 1000 + burst * 500 + n, &format!("firehose {burst} {n}"))).collect();
            buffer.feed(1, chunk.as_bytes());
            // The consumer keeps up for the first half, then falls behind: it commits only
            // every tenth burst.
            if burst < 100 || burst % 10 == 9 {
                buffer.commit();
            }
            let snapshot = view.snapshot();
            peak = peak.max(snapshot.bytes_held());
            assert!(snapshot.total_lines() <= limits.max_lines);
        }
        buffer.commit();
        assert!(peak <= limits.max_bytes, "peak {peak}");
        assert_eq!(buffer.lines_received(1), 100_000);
        // Falling behind cost 3,000 lines per ten bursts, and says so.
        assert_eq!(buffer.lines_skipped(1), 30_000);
        let snapshot = view.snapshot();
        let rows: Vec<LogRow<'_>> = snapshot.rows(0..snapshot.len()).collect();
        let markers = rows.iter().filter(|row| row.kind == RowKind::Marker).count();
        assert!(markers >= 1, "the skipped lines left a marker");
        assert!(
            rows.iter().any(|r| r.kind == RowKind::Marker && r.text.starts_with("3000 lines skipped")),
            "a marker says how many"
        );
        // The quiet container's hundred lines are all still there, at the top.
        assert_eq!(rows.iter().filter(|row| row.container == 0).count(), 100);
        assert_eq!(rows[99].text, "quiet 99");
        assert_eq!(rows.last().map(|row| row.text), Some("firehose 199 499"));
        // Everything that reached the store is either still held or was evicted: the quiet
        // lines, the firehose lines that were not skipped, and one marker for each of the ten
        // commits that followed a skip.
        assert_eq!(buffer.lines_evicted() + snapshot.total_lines() as u64, 100 + 70_000 + 10);
    }

    #[test]
    fn updates_are_signalled_and_end_with_the_session() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().expect("runtime");
        runtime.block_on(async {
            let mut buffer = LogBuffer::new(&["a"], LogLimits::default());
            let mut updates = buffer.view().updates();
            buffer.feed(0, stamped(T0, "one").as_bytes());
            buffer.commit();
            assert!(updates.changed().await);
            buffer.view.close();
            assert!(!updates.changed().await);
            assert!(!updates.changed().await);
        });
    }
}
