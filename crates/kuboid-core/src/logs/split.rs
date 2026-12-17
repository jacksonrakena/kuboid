// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! From the bytes of one container's log stream to classified lines, and the bounded hand-off
//! to the store.
//!
//! * [`Processor`] (one per container, owned by its stream task) splits chunks into lines
//!   wherever the chunk boundaries fall, caps over-long lines, parses and strips the
//!   Kubernetes timestamp, cleans the text (ANSI escapes, invalid UTF-8), sniffs level / JSON /
//!   continuation, and drops the lines a resumed stream sends a second time.
//! * [`Inbox`] is where finished [`Block`]s wait for the next flush. It is bounded in lines and
//!   bytes; when the flusher is behind (or the view is paused) the *oldest* blocks are dropped
//!   and counted, so a noisy container costs a fixed amount of memory and never delays the
//!   others — each container has its own inbox and its own connection.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::parse::{Level, META_CONT, META_JSON, META_MARKER, META_NO_TS, META_TRUNCATED, Sniff, sniff, strip_ansi};
use super::time::{now_nanos, parse_timestamp_prefix};

/// Bytes of one line that are kept (after the timestamp). The rest is counted and dropped.
pub const MAX_LINE_BYTES: usize = 64 * 1024;
/// Room for the timestamp prefix in front of a maximal line.
const MAX_RAW_LINE_BYTES: usize = MAX_LINE_BYTES + 64;
/// A block is handed over once it holds this much, even in the middle of a chunk.
const BLOCK_BYTES: usize = 256 * 1024;

/// One classified line inside a [`Block`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockLine {
    /// Unix nanoseconds; never decreases within one container.
    pub ts: i64,
    pub off: u32,
    pub len: u32,
    /// Level bits and `META_*` flags.
    pub meta: u8,
}

/// A run of consecutive lines of one container: their text back to back, and where each is.
#[derive(Debug, Default)]
pub(crate) struct Block {
    pub bytes: Vec<u8>,
    pub lines: Vec<BlockLine>,
}

impl Block {
    fn clear(&mut self) {
        self.bytes.clear();
        self.lines.clear();
    }

    pub(crate) fn text(&self, line: &BlockLine) -> &[u8] {
        &self.bytes[line.off as usize..(line.off + line.len) as usize]
    }

    fn push(&mut self, ts: i64, meta: u8, text: &[u8]) {
        self.lines.push(BlockLine { ts, off: self.bytes.len() as u32, len: text.len() as u32, meta });
        self.bytes.extend_from_slice(text);
    }
}

/// What the viewer itself has to say between two log lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Marker {
    /// The stream was re-opened and the server's answer did not overlap what was already
    /// here, so lines may be missing in between.
    Gap,
    /// The container was restarted; what follows is a new instance.
    Restarted,
}

impl Marker {
    fn text(self) -> &'static str {
        match self {
            Marker::Gap => "reconnected: some lines may be missing here",
            Marker::Restarted => "container restarted",
        }
    }
}

/// Text of the marker for `skipped` lines dropped under backpressure.
pub(crate) fn skipped_marker_text(skipped: u64) -> String {
    format!("{skipped} lines skipped: they arrived faster than they could be shown")
}

// ---------------------------------------------------------------------------------------------
// Inbox
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct InboxState {
    blocks: VecDeque<Block>,
    lines: usize,
    bytes: usize,
    /// Lines dropped from the front since the last [`Inbox::take`].
    skipped: u64,
    spare: Vec<Block>,
}

/// Bounded queue of blocks between one container's stream task and the flusher.
pub(crate) struct Inbox {
    state: Mutex<InboxState>,
    max_lines: usize,
    max_bytes: usize,
    /// Lines ever dropped here.
    dropped: AtomicU64,
}

impl Inbox {
    pub(crate) fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(InboxState::default()),
            max_lines: max_lines.max(1),
            max_bytes: max_bytes.max(1),
            dropped: AtomicU64::new(0),
        }
    }

    fn state(&self) -> MutexGuard<'_, InboxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `block` and returns an empty one to fill next. When the queue is over its
    /// limits the oldest blocks go, but never the one just pushed.
    pub(crate) fn push(&self, block: Block) -> Block {
        let mut state = self.state();
        state.lines += block.lines.len();
        state.bytes += block.bytes.len();
        state.blocks.push_back(block);
        let mut dropped = 0u64;
        while state.blocks.len() > 1 && (state.lines > self.max_lines || state.bytes > self.max_bytes) {
            let Some(mut oldest) = state.blocks.pop_front() else { break };
            state.lines -= oldest.lines.len();
            state.bytes -= oldest.bytes.len();
            dropped += oldest.lines.len() as u64;
            oldest.clear();
            state.spare.push(oldest);
        }
        if dropped > 0 {
            state.skipped += dropped;
            self.dropped.fetch_add(dropped, Ordering::Relaxed);
        }
        state.spare.pop().unwrap_or_default()
    }

    /// Moves everything queued into `out` and returns how many lines were dropped in front
    /// of it since the last call.
    pub(crate) fn take(&self, out: &mut Vec<Block>) -> u64 {
        let mut state = self.state();
        state.lines = 0;
        state.bytes = 0;
        out.extend(state.blocks.drain(..));
        std::mem::take(&mut state.skipped)
    }

    /// Hands emptied blocks back for reuse.
    pub(crate) fn recycle(&self, blocks: impl Iterator<Item = Block>) {
        let mut state = self.state();
        for mut block in blocks {
            // Keep a few; a burst must not pin its buffers forever.
            if state.spare.len() < 4 && block.bytes.capacity() <= 2 * BLOCK_BYTES {
                block.clear();
                state.spare.push(block);
            }
        }
    }

    /// Lines ever dropped because the consumer was behind.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Lines waiting for the next flush.
    pub(crate) fn pending_lines(&self) -> usize {
        self.state().lines
    }
}

// ---------------------------------------------------------------------------------------------
// Processor
// ---------------------------------------------------------------------------------------------

/// Counters a [`Processor`] keeps about what went through it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    /// Lines accepted (duplicates of a resumed stream not included).
    pub lines: u64,
    /// Bytes received, line terminators included.
    pub bytes: u64,
    /// Lines whose tail was cut at [`MAX_LINE_BYTES`].
    pub truncated: u64,
    /// Lines a resumed stream repeated and that were dropped.
    pub duplicates: u64,
}

/// Where a re-opened stream overlaps what was already taken.
///
/// A re-opened stream is asked for from the start of the second the last line was stamped
/// in, so it begins by repeating lines: a prefix of old lines, then only new ones. Which is
/// which is decided line by line from what was actually taken, not from the timestamps
/// alone: a container runtime stamps stdout and stderr separately, so a line that was never
/// received may well be stamped earlier than one that was.
struct Resume {
    /// The lines remembered as taken that the new stream has not repeated yet: how many
    /// times each identity ([`line_hash`]) was taken.
    taken: rustc_hash::FxHashMap<u64, u32>,
    /// Everything stamped at or before this was taken longer ago than is remembered.
    floor: Option<i64>,
    /// The time of the oldest line remembered. What is stamped before it is either that
    /// (taken longer ago than is remembered) or older than the first line ever taken: the
    /// first read asked for the last N lines, and a replayed second may reach back past them.
    oldest: Option<i64>,
    /// No line of the new stream has been looked at yet.
    first: bool,
    marker: Marker,
}

/// The last lines taken that are remembered, one by one, for telling repeated lines from new
/// ones after a reconnect. Only the lines around the break need to be told apart this
/// exactly (anything older is recognised by its timestamp), so this need not cover the whole
/// second a busy container replays.
const MAX_RECENT_LINES: usize = 1024;

/// What makes a line that line: its own timestamp (if it has one) and its text.
fn line_hash(timestamp: Option<i64>, text: &[u8]) -> u64 {
    use std::hash::Hasher as _;
    let mut hasher = rustc_hash::FxHasher::default();
    if let Some(timestamp) = timestamp {
        hasher.write_i64(timestamp);
    }
    hasher.write(text);
    hasher.finish()
}

/// Turns the bytes of one container's stream into [`Block`]s. Survives reconnects, which is
/// what lets it tell repeated lines from new ones.
pub(crate) struct Processor {
    /// Start of a line that has not ended yet.
    partial: Vec<u8>,
    /// Bytes of the unfinished line beyond the cap, counted but not kept.
    overflow: usize,
    scratch: Vec<u8>,
    block: Block,
    /// The latest timestamp taken: what the next line is stamped with at least.
    last_ts: i64,
    /// `(timestamp as stored, identity)` of the last [`MAX_RECENT_LINES`] lines taken.
    recent: VecDeque<(i64, u64)>,
    /// The stored timestamp of the newest line that has dropped out of `recent`.
    recent_floor: Option<i64>,
    /// Whether any line has been taken at all.
    started: bool,
    /// Level of the last line that was not a continuation; continuations inherit it.
    head_level: Level,
    resume: Option<Resume>,
    tally: Tally,
}

impl Default for Processor {
    fn default() -> Self {
        Self::new()
    }
}

impl Processor {
    pub(crate) fn new() -> Self {
        Self {
            partial: Vec::new(),
            overflow: 0,
            scratch: Vec::new(),
            block: Block::default(),
            last_ts: 0,
            recent: VecDeque::new(),
            recent_floor: None,
            started: false,
            head_level: Level::Unknown,
            resume: None,
            tally: Tally::default(),
        }
    }

    pub(crate) fn tally(&self) -> Tally {
        self.tally
    }

    /// Unix nanoseconds of the last line taken, if any: where a re-opened stream resumes.
    pub(crate) fn resume_point(&self) -> Option<i64> {
        self.started.then_some(self.last_ts)
    }

    /// Call when the stream has been re-opened from [`Self::resume_point`]. The lines it
    /// repeats are dropped, up to the first one that was not taken before; if the new stream
    /// turns out not to overlap what was taken at all, `marker` is recorded in front of its
    /// first line.
    pub(crate) fn begin_resume(&mut self, marker: Marker) {
        self.partial.clear();
        self.overflow = 0;
        if self.started {
            let mut taken = rustc_hash::FxHashMap::default();
            for (_, hash) in &self.recent {
                *taken.entry(*hash).or_insert(0) += 1;
            }
            let oldest = self.recent.front().map(|(ts, _)| *ts);
            self.resume = Some(Resume { taken, floor: self.recent_floor, oldest, first: true, marker });
        }
    }

    /// Feeds one chunk of the stream. Complete lines go to `inbox`, a block at a time.
    pub(crate) fn feed(&mut self, mut chunk: &[u8], inbox: &Inbox) {
        self.tally.bytes += chunk.len() as u64;
        while let Some(newline) = memchr::memchr(b'\n', chunk) {
            let (head, tail) = chunk.split_at(newline);
            chunk = &tail[1..];
            if self.partial.is_empty() && self.overflow == 0 {
                let (kept, cut) = cap(head);
                self.line(kept, cut);
            } else {
                self.extend_partial(head);
                let partial = std::mem::take(&mut self.partial);
                self.line(&partial, self.overflow > 0);
                self.partial = partial;
                self.partial.clear();
                self.overflow = 0;
            }
            if self.block.bytes.len() >= BLOCK_BYTES {
                self.hand_over(inbox);
            }
        }
        self.extend_partial(chunk);
        self.hand_over(inbox);
    }

    /// Call when the stream has ended. `complete` says the log itself is over (rather than
    /// the connection): then a last line without a terminator is taken as it is. Otherwise it
    /// is discarded, because the resumed stream will send it again in full.
    pub(crate) fn finish(&mut self, complete: bool, inbox: &Inbox) {
        if complete && (!self.partial.is_empty() || self.overflow > 0) {
            let partial = std::mem::take(&mut self.partial);
            self.line(&partial, self.overflow > 0);
            self.partial = partial;
        }
        self.partial.clear();
        self.overflow = 0;
        self.hand_over(inbox);
    }

    fn extend_partial(&mut self, bytes: &[u8]) {
        let room = MAX_RAW_LINE_BYTES.saturating_sub(self.partial.len());
        let take = bytes.len().min(room);
        self.partial.extend_from_slice(&bytes[..take]);
        self.overflow += bytes.len() - take;
    }

    fn hand_over(&mut self, inbox: &Inbox) {
        if !self.block.lines.is_empty() {
            self.block = inbox.push(std::mem::take(&mut self.block));
        }
    }

    /// One complete raw line (timestamp prefix included, terminator excluded).
    fn line(&mut self, raw: &[u8], mut truncated: bool) {
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let (parsed, mut text) = match parse_timestamp_prefix(raw) {
            Some((ts, len)) if raw.get(len).is_none_or(|c| *c == b' ') => (Some(ts), &raw[(len + 1).min(raw.len())..]),
            _ => (None, raw),
        };
        let hash = line_hash(parsed, text);
        if let Some(resume) = &mut self.resume {
            let first = std::mem::replace(&mut resume.first, false);
            // Repeated: that very line is remembered as taken (each one only as often as it
            // was taken), or it is older than anything remembered. A line that is neither was
            // never received, however it is stamped relative to the ones that were.
            let repeated = match resume.taken.get_mut(&hash) {
                Some(left) if *left > 0 => {
                    *left -= 1;
                    true
                }
                _ => parsed.is_some_and(|ts| {
                    resume.floor.is_some_and(|floor| ts <= floor) || resume.oldest.is_some_and(|oldest| ts < oldest)
                }),
            };
            if repeated {
                self.tally.duplicates += 1;
                return;
            }
            // The first line that is new ends the repeated prefix: every line after it is new
            // too. When the very first line is already new, nothing proves the two streams
            // join up.
            let marker = first.then_some(resume.marker);
            self.resume = None;
            if let Some(marker) = marker {
                self.marker(marker);
            }
        }
        if text.len() > MAX_LINE_BYTES {
            text = &text[..MAX_LINE_BYTES];
            truncated = true;
        }
        // Lines of one container are kept in arrival order: a clock that steps back, or a
        // line without a timestamp, takes the time of the line before it.
        let ts = match parsed {
            Some(ts) => ts.max(self.last_ts),
            None if self.started => self.last_ts,
            None => now_nanos(),
        };
        self.last_ts = ts;
        self.started = true;
        if self.recent.len() >= MAX_RECENT_LINES
            && let Some((dropped, _)) = self.recent.pop_front()
        {
            self.recent_floor = Some(dropped);
        }
        self.recent.push_back((ts, hash));

        let clean = strip_ansi(text, &mut self.scratch);
        let Sniff { level, json, continuation } = sniff(clean);
        let level = if continuation {
            self.head_level
        } else {
            self.head_level = level;
            level
        };
        let mut meta = level as u8;
        if json {
            meta |= META_JSON;
        }
        if continuation {
            meta |= META_CONT;
        }
        if truncated {
            meta |= META_TRUNCATED;
            self.tally.truncated += 1;
        }
        if parsed.is_none() {
            meta |= META_NO_TS;
        }
        match std::str::from_utf8(clean) {
            Ok(_) => self.block.push(ts, meta, clean),
            // Invalid UTF-8 (a binary dump, a cut multi-byte character): keep what reads.
            Err(_) => self.block.push(ts, meta, String::from_utf8_lossy(clean).as_bytes()),
        }
        self.tally.lines += 1;
    }

    /// Records a note from the viewer at the current position of the stream.
    pub(crate) fn marker(&mut self, marker: Marker) {
        let ts = if self.started { self.last_ts } else { now_nanos() };
        self.block.push(ts, META_MARKER, marker.text().as_bytes());
        self.head_level = Level::Unknown;
    }
}

/// The part of a whole line that is kept, and whether anything was cut.
fn cap(line: &[u8]) -> (&[u8], bool) {
    if line.len() > MAX_RAW_LINE_BYTES { (&line[..MAX_RAW_LINE_BYTES], true) } else { (line, false) }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// An inbox that never drops.
    pub(crate) fn roomy_inbox() -> Inbox {
        Inbox::new(usize::MAX, usize::MAX)
    }

    /// `(timestamp, meta, text)` of every line queued in `inbox`, draining it.
    pub(crate) fn drain(inbox: &Inbox) -> Vec<(i64, u8, String)> {
        let mut blocks = Vec::new();
        inbox.take(&mut blocks);
        blocks
            .iter()
            .flat_map(|block| {
                block
                    .lines
                    .iter()
                    .map(|line| (line.ts, line.meta, String::from_utf8(block.text(line).to_vec()).unwrap()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::logs::parse::META_LEVEL;
    use crate::logs::time::{NANOS, TimestampStyle, format_timestamp};

    const T0: i64 = 1_797_382_923 * NANOS;

    fn stamped(ts: i64, text: &str) -> String {
        format!("{} {text}\n", format_timestamp(ts, TimestampStyle::Rfc3339Nanos))
    }

    fn texts(lines: &[(i64, u8, String)]) -> Vec<&str> {
        lines.iter().map(|(_, _, text)| text.as_str()).collect()
    }

    #[test]
    fn splits_lines_wherever_the_chunks_break() {
        let input = [
            stamped(T0, "first line"),
            stamped(T0 + 1, "{\"level\":\"warn\",\"msg\":\"second\"}"),
            stamped(T0 + 2, ""),
            stamped(T0 + 3, "caf\u{e9} \u{1F600} unicode"),
            "2026-12-16T01:02:04.5Z crlf line\r\n".to_owned(),
            stamped(T0 + 2 * NANOS, "last"),
        ]
        .concat();
        let whole = {
            let (mut processor, inbox) = (Processor::new(), roomy_inbox());
            processor.feed(input.as_bytes(), &inbox);
            drain(&inbox)
        };
        assert_eq!(
            texts(&whole),
            [
                "first line",
                "{\"level\":\"warn\",\"msg\":\"second\"}",
                "",
                "caf\u{e9} \u{1F600} unicode",
                "crlf line",
                "last"
            ]
        );
        assert_eq!(whole[0].0, T0);
        assert_eq!(whole[1].1 & (META_LEVEL | META_JSON), Level::Warn as u8 | META_JSON);
        assert_eq!(whole[4].0, T0 + NANOS + NANOS / 2);
        // Every way of cutting the input into two chunks, and byte-at-a-time, gives the same lines.
        for cut in 0..=input.len() {
            let (mut processor, inbox) = (Processor::new(), roomy_inbox());
            processor.feed(&input.as_bytes()[..cut], &inbox);
            processor.feed(&input.as_bytes()[cut..], &inbox);
            assert_eq!(drain(&inbox), whole, "cut at {cut}");
            assert_eq!(processor.tally().lines, 6);
            assert_eq!(processor.tally().bytes, input.len() as u64);
        }
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        for byte in input.as_bytes() {
            processor.feed(std::slice::from_ref(byte), &inbox);
        }
        assert_eq!(drain(&inbox), whole);
    }

    #[test]
    fn an_unterminated_last_line_is_kept_only_when_the_log_is_over() {
        let input = format!("{}{}", stamped(T0, "whole"), stamped(T0 + 5, "cut off").trim_end());
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        processor.feed(input.as_bytes(), &inbox);
        processor.finish(false, &inbox);
        assert_eq!(texts(&drain(&inbox)), ["whole"]);
        // The connection is re-opened and sends the line again, in full.
        processor.begin_resume(Marker::Gap);
        processor.feed(input.as_bytes(), &inbox);
        processor.feed(b"\n", &inbox);
        assert_eq!(texts(&drain(&inbox)), ["cut off"]);

        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        processor.feed(input.as_bytes(), &inbox);
        processor.finish(true, &inbox);
        assert_eq!(texts(&drain(&inbox)), ["whole", "cut off"]);
    }

    #[test]
    fn caps_very_long_lines_and_tolerates_invalid_utf8() {
        let long = "x".repeat(MAX_LINE_BYTES + 5000);
        let input = [stamped(T0, &long), stamped(T0 + 1, "after")].concat();
        for chunk_size in [input.len(), 7919, 100] {
            let (mut processor, inbox) = (Processor::new(), roomy_inbox());
            for chunk in input.as_bytes().chunks(chunk_size) {
                processor.feed(chunk, &inbox);
            }
            let lines = drain(&inbox);
            assert_eq!(lines.len(), 2, "chunks of {chunk_size}");
            assert_eq!(lines[0].2.len(), MAX_LINE_BYTES);
            assert_ne!(lines[0].1 & META_TRUNCATED, 0);
            assert_eq!(lines[1], (T0 + 1, 0, "after".to_owned()));
            assert_eq!(processor.tally().truncated, 1);
            assert_eq!(processor.tally().bytes, input.len() as u64);
        }

        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        let mut raw = stamped(T0, "").trim_end().as_bytes().to_vec();
        raw.extend_from_slice(b" bad \xff\xfe bytes \xe2\x82\n");
        processor.feed(&raw, &inbox);
        assert_eq!(texts(&drain(&inbox)), ["bad \u{fffd}\u{fffd} bytes \u{fffd}"]);
    }

    #[test]
    fn lines_without_a_timestamp_and_clocks_that_step_back_keep_arrival_order() {
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        let input = [
            stamped(T0 + 10, "a"),
            "unable to retrieve container logs for containerd://abc\n".to_owned(),
            stamped(T0 + 4, "clock stepped back"),
            stamped(T0 + 20, "b"),
        ]
        .concat();
        processor.feed(input.as_bytes(), &inbox);
        let lines = drain(&inbox);
        assert_eq!(lines.iter().map(|l| l.0).collect::<Vec<_>>(), [T0 + 10, T0 + 10, T0 + 10, T0 + 20]);
        assert_ne!(lines[1].1 & META_NO_TS, 0);
        assert_eq!(lines[2].1 & META_NO_TS, 0);
        assert_eq!(processor.resume_point(), Some(T0 + 20));
    }

    #[test]
    fn continuations_inherit_the_level_of_their_parent() {
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        let input = [
            stamped(T0, "[2026-12-16T01:02:03,456][ERROR][o.o.t.TransportService] [n] failed"),
            stamped(T0 + 1, "org.opensearch.transport.RemoteTransportException: x"),
            stamped(T0 + 2, "\tat org.opensearch.Foo.bar(Foo.java:1)"),
            stamped(T0 + 3, "Caused by: java.lang.IllegalStateException"),
            stamped(T0 + 4, "\t... 12 more"),
            stamped(T0 + 5, "[2026-12-16T01:02:03,999][INFO ][o.o.n.Node] [n] fine"),
            stamped(T0 + 6, "\x1b[31mERROR\x1b[0m coloured"),
        ]
        .concat();
        processor.feed(input.as_bytes(), &inbox);
        let lines = drain(&inbox);
        let got: Vec<(Level, bool)> =
            lines.iter().map(|(_, meta, _)| (Level::from_bits(*meta), meta & META_CONT != 0)).collect();
        assert_eq!(
            got,
            [
                (Level::Error, false),
                (Level::Error, true),
                (Level::Error, true),
                (Level::Error, true),
                (Level::Error, true),
                (Level::Info, false),
                (Level::Error, false),
            ]
        );
        assert_eq!(lines[6].2, "ERROR coloured");
    }

    /// Lines `from..to`, ten per second, each tagged with its number.
    fn numbered(from: i64, to: i64) -> String {
        (from..to).map(|n| stamped(T0 + n * NANOS / 10, &format!("line {n}"))).collect()
    }

    #[test]
    fn a_resumed_stream_neither_repeats_nor_loses_lines() {
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        processor.feed(numbered(0, 25).as_bytes(), &inbox);
        assert_eq!(drain(&inbox).len(), 25);
        // The server replays from the start of the boundary second (lines 20..) and carries on.
        processor.begin_resume(Marker::Gap);
        processor.feed(numbered(20, 40).as_bytes(), &inbox);
        let lines = drain(&inbox);
        assert_eq!(texts(&lines), (25..40).map(|n| format!("line {n}")).collect::<Vec<_>>());
        assert_eq!(processor.tally().duplicates, 5);
        assert_eq!(processor.tally().lines, 40);

        // Several lines share the boundary timestamp: exactly the ones already taken are dropped.
        let same = |texts: &[&str]| texts.iter().map(|t| stamped(T0 + 100 * NANOS, t)).collect::<String>();
        processor.feed(same(&["a", "b"]).as_bytes(), &inbox);
        processor.begin_resume(Marker::Gap);
        processor.feed(same(&["a", "b", "c", "d"]).as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), ["a", "b", "c", "d"]);

        // The server's answer was cut by tailLines and starts inside the boundary run.
        processor.begin_resume(Marker::Gap);
        processor.feed(same(&["d", "e"]).as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), ["e"]);
    }

    /// Regression: every replayed line stamped before the latest one taken used to be
    /// dropped as a repeat. A runtime stamps stdout and stderr separately, so the line right
    /// after the break may carry an earlier stamp than the line right before it.
    #[test]
    fn a_resumed_stream_keeps_a_new_line_that_is_stamped_earlier_than_the_last_one_taken() {
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        // The log file: ..., "ahead" (stamped 10), "late" (stamped 8), "next" (stamped 12).
        let file =
            [stamped(T0 + 1, "old"), stamped(T0 + 10, "ahead"), stamped(T0 + 8, "late"), stamped(T0 + 12, "next")];
        // The connection breaks after "ahead".
        processor.feed(file[..2].concat().as_bytes(), &inbox);
        processor.finish(false, &inbox);
        assert_eq!(texts(&drain(&inbox)), ["old", "ahead"]);
        assert_eq!(processor.resume_point(), Some(T0 + 10));
        // The server replays the whole second.
        processor.begin_resume(Marker::Gap);
        processor.feed(file.concat().as_bytes(), &inbox);
        let lines = drain(&inbox);
        assert_eq!(texts(&lines), ["late", "next"], "no marker: the streams joined up");
        assert_eq!(lines[0].0, T0 + 10, "arrival order is kept by taking the previous line's time");
        assert_eq!(processor.tally().duplicates, 2);
        assert_eq!(processor.tally().lines, 4);

        // A second break right there: the same replay is now all repeats, also "late", whose
        // own stamp is what identifies it, not the time it was given.
        processor.begin_resume(Marker::Gap);
        processor.feed(file.concat().as_bytes(), &inbox);
        processor.feed(stamped(T0 + 11, "stepped back but new").as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), ["stepped back but new"]);
        assert_eq!(processor.tally().duplicates, 6);
    }

    /// The first read asks for the last N lines; a resumed one for everything since the start
    /// of a second. So the replay may begin with lines from before the first line ever
    /// taken: they are not news, and nothing is missing between them and what is held.
    #[test]
    fn a_resumed_stream_does_not_bring_lines_from_before_the_first_one_taken() {
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        // Ten lines a second; the tail began in the middle of a second, at line 34.
        processor.feed(numbered(34, 38).as_bytes(), &inbox);
        assert_eq!(drain(&inbox).len(), 4);
        // The server replays the second from its start (line 30) and carries on.
        processor.begin_resume(Marker::Gap);
        processor.feed(numbered(30, 42).as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), ["line 38", "line 39", "line 40", "line 41"], "no marker, nothing old");
        assert_eq!(processor.tally().duplicates, 8);
        assert_eq!(processor.tally().lines, 8);
    }

    #[test]
    fn a_resume_is_exact_for_identical_lines_and_far_beyond_what_is_remembered() {
        // The same text in the same nanosecond, three times, of which two were taken.
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        let tick = stamped(T0, "tick");
        processor.feed([tick.as_str(), tick.as_str()].concat().as_bytes(), &inbox);
        processor.begin_resume(Marker::Gap);
        processor.feed([tick.as_str(), tick.as_str(), tick.as_str()].concat().as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), ["tick", "tick", "tick"]);
        assert_eq!(processor.tally().duplicates, 2);

        // A busy container: the replayed second holds many times more lines than are
        // remembered one by one. The old ones are known by their time, the last ones exactly.
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        let total = MAX_RECENT_LINES as i64 * 5;
        let burst =
            |from: i64, to: i64| (from..to).map(|n| stamped(T0 + n / 3, &format!("line {n}"))).collect::<String>();
        processor.feed(burst(0, total).as_bytes(), &inbox);
        assert_eq!(drain(&inbox).len(), total as usize);
        processor.begin_resume(Marker::Gap);
        processor.feed(burst(0, total + 7).as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), (total..total + 7).map(|n| format!("line {n}")).collect::<Vec<_>>());
        assert_eq!(processor.tally().duplicates, total as u64);
        // What is remembered stays bounded.
        assert_eq!(processor.recent.len(), MAX_RECENT_LINES);
    }

    #[test]
    fn a_resume_that_does_not_overlap_is_marked() {
        let (mut processor, inbox) = (Processor::new(), roomy_inbox());
        processor.feed(numbered(0, 5).as_bytes(), &inbox);
        processor.begin_resume(Marker::Gap);
        processor.feed(numbered(50, 52).as_bytes(), &inbox);
        let lines = drain(&inbox);
        assert_eq!(texts(&lines)[5..], ["reconnected: some lines may be missing here", "line 50", "line 51"]);
        assert_eq!(lines[5].1, META_MARKER);
        assert_eq!(lines[5].0, lines[4].0, "the marker sits right after the last line taken");

        processor.begin_resume(Marker::Restarted);
        processor.feed(numbered(60, 61).as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), ["container restarted", "line 60"]);
        // Resuming before anything was taken is a plain start.
        let (mut fresh, inbox) = (Processor::new(), roomy_inbox());
        assert_eq!(fresh.resume_point(), None);
        fresh.begin_resume(Marker::Gap);
        fresh.feed(numbered(0, 2).as_bytes(), &inbox);
        assert_eq!(texts(&drain(&inbox)), ["line 0", "line 1"]);
    }

    #[test]
    fn a_full_inbox_drops_the_oldest_blocks_and_counts_them() {
        let inbox = Inbox::new(10, usize::MAX);
        let mut processor = Processor::new();
        // Five blocks of four lines: only the newest two fit under ten lines.
        for block in 0..5 {
            processor.feed(numbered(block * 4, block * 4 + 4).as_bytes(), &inbox);
        }
        assert_eq!(inbox.pending_lines(), 8);
        assert_eq!(inbox.dropped(), 12);
        let mut blocks = Vec::new();
        assert_eq!(inbox.take(&mut blocks), 12);
        let kept: Vec<String> = blocks
            .iter()
            .flat_map(|b| b.lines.iter().map(|l| String::from_utf8(b.text(l).to_vec()).unwrap()))
            .collect();
        assert_eq!(kept, (12..20).map(|n| format!("line {n}")).collect::<Vec<_>>());
        // The count is reported once.
        inbox.recycle(blocks.drain(..));
        assert_eq!(inbox.take(&mut blocks), 0);
        assert!(blocks.is_empty());

        // A byte limit works the same way, and one over-sized block is still accepted.
        let inbox = Inbox::new(usize::MAX, 64);
        processor.feed(numbered(100, 110).as_bytes(), &inbox);
        processor.feed(numbered(110, 120).as_bytes(), &inbox);
        assert_eq!(inbox.pending_lines(), 10);
        assert_eq!(inbox.dropped(), 10);
    }
}
