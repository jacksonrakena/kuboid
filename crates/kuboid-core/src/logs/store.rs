// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! Bounded, compact storage for the lines of every container of one pod.
//!
//! * **Text** lives in per-container arenas: fixed-size chunks that lines are appended to back
//!   to back. There is no allocation per line.
//! * **The index** is one `Vec` of 24-byte [`Entry`]s ordered by timestamp across all
//!   containers (and by arrival within a container). A flush merges the newly arrived,
//!   already ordered runs into its tail; only the part of the index at or after the earliest
//!   new timestamp moves, and nothing is ever sorted.
//! * **The budget** is a number of lines and a number of bytes (chunks plus index). When it is
//!   exceeded, one pass drops the oldest lines of the containers that hold the most, down to
//!   an eighth below the limit, so passes are rare. A firehose therefore evicts its own
//!   history, not the few lines a quiet neighbour wrote an hour ago. Because a chunk belongs
//!   to one container and its lines die oldest-first, chunks are freed whole. Multi-line
//!   records are evicted whole too.

use super::parse::{META_CONT, META_MARKER};
use super::split::{Block, skipped_marker_text};

/// Bytes of one index entry.
pub(crate) const ENTRY_BYTES: usize = std::mem::size_of::<Entry>();
const MAX_CHUNK_BYTES: usize = 256 * 1024;
const MIN_CHUNK_BYTES: usize = 4 * 1024;
/// Continuation lines that are evicted along with the line they belong to.
const MAX_RECORD_LINES: usize = 4096;
/// Most containers one store distinguishes (a container is a `u8` in the index).
pub(crate) const MAX_CONTAINERS: usize = 255;

/// Where one line is and what it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// Unix nanoseconds.
    pub ts: i64,
    /// Slot of the chunk holding the text.
    pub chunk: u32,
    pub offset: u32,
    pub len: u32,
    pub container: u8,
    /// Level bits and `META_*` flags.
    pub meta: u8,
}

const _: () = assert!(ENTRY_BYTES == 24);

struct Chunk {
    data: Vec<u8>,
    /// Index entries pointing into this chunk.
    live: u32,
}

/// How much the store may hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    pub max_lines: usize,
    pub max_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Held {
    pub lines: usize,
    /// Text bytes of those lines.
    pub bytes: usize,
}

/// Lines of one container that a flush adds: what was dropped in front of them, then blocks.
pub(crate) struct Batch {
    pub container: u8,
    /// Lines dropped under backpressure right before `blocks`.
    pub skipped: u64,
    pub blocks: Vec<Block>,
}

pub(crate) struct Store {
    entries: Vec<Entry>,
    /// A slab: freed slots are reused, so its size follows what is held, not what went through.
    chunks: Vec<Option<Chunk>>,
    free_slots: Vec<u32>,
    /// Per container: the chunk new lines are appended to.
    open: Vec<Option<u32>>,
    held: Vec<Held>,
    chunk_bytes: usize,
    chunk_size: usize,
    budget: Budget,
    evicted: u64,
    /// Per container, reused between flushes.
    staged: Vec<Vec<Entry>>,
    tail: Vec<Entry>,
}

impl Store {
    pub(crate) fn new(budget: Budget) -> Self {
        let budget = Budget { max_lines: budget.max_lines.max(1), max_bytes: budget.max_bytes.max(1) };
        Self {
            entries: Vec::new(),
            chunks: Vec::new(),
            free_slots: Vec::new(),
            open: Vec::new(),
            held: Vec::new(),
            chunk_bytes: 0,
            // Small budgets get small chunks, so that a handful of containers cannot use the
            // budget up with half-empty ones.
            chunk_size: (budget.max_bytes / 64).clamp(MIN_CHUNK_BYTES, MAX_CHUNK_BYTES),
            budget,
            evicted: 0,
            staged: Vec::new(),
            tail: Vec::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub(crate) fn entry(&self, position: usize) -> &Entry {
        &self.entries[position]
    }

    /// The text of a line. Always valid UTF-8 (the processor guarantees it).
    pub(crate) fn text(&self, entry: &Entry) -> &[u8] {
        match self.chunks.get(entry.chunk as usize) {
            Some(Some(chunk)) => &chunk.data[entry.offset as usize..(entry.offset + entry.len) as usize],
            _ => &[],
        }
    }

    /// Bytes allocated: text chunks plus the index.
    pub(crate) fn bytes_held(&self) -> usize {
        self.chunk_bytes + self.entries.len() * ENTRY_BYTES
    }

    /// Lines and text bytes held per container (indexed by container; may be shorter than
    /// the number of containers when the last ones never wrote anything).
    pub(crate) fn held(&self) -> &[Held] {
        &self.held
    }

    /// Lines dropped to stay within the budget.
    pub(crate) fn evicted(&self) -> u64 {
        self.evicted
    }

    fn ensure_container(&mut self, container: u8) {
        let needed = usize::from(container) + 1;
        if self.held.len() < needed {
            self.held.resize(needed, Held::default());
            self.open.resize(needed, None);
            self.staged.resize_with(needed, Vec::new);
        }
    }

    /// Copies `text` into the container's arena and returns where it went.
    ///
    /// Where a line is doubles as its identity ([`LineId`](super::LineId)), so no two held
    /// lines may share a place: an empty line takes one byte of the arena all the same.
    fn alloc(&mut self, container: u8, text: &[u8]) -> (u32, u32) {
        let slot = usize::from(container);
        let padding: &[u8] = if text.is_empty() { &[0] } else { &[] };
        if let Some(id) = self.open[slot]
            && let Some(Some(chunk)) = self.chunks.get_mut(id as usize)
            && chunk.data.len() + text.len() + padding.len() <= chunk.data.capacity()
        {
            let offset = chunk.data.len() as u32;
            chunk.data.extend_from_slice(text);
            chunk.data.extend_from_slice(padding);
            chunk.live += 1;
            return (id, offset);
        }
        // The previous open chunk may have lost all its lines while it was still open.
        if let Some(id) = self.open[slot].take() {
            self.free_if_dead(id);
        }
        let capacity = self.chunk_size.max(text.len() + padding.len());
        let mut data = Vec::with_capacity(capacity);
        data.extend_from_slice(text);
        data.extend_from_slice(padding);
        self.chunk_bytes += data.capacity();
        let chunk = Some(Chunk { data, live: 1 });
        let id = match self.free_slots.pop() {
            Some(id) => {
                self.chunks[id as usize] = chunk;
                id
            }
            None => {
                self.chunks.push(chunk);
                (self.chunks.len() - 1) as u32
            }
        };
        self.open[slot] = Some(id);
        (id, 0)
    }

    fn free_if_dead(&mut self, id: u32) {
        if let Some(slot) = self.chunks.get_mut(id as usize)
            && slot.as_ref().is_some_and(|chunk| chunk.live == 0)
        {
            self.chunk_bytes -= slot.take().map_or(0, |chunk| chunk.data.capacity());
            self.free_slots.push(id);
        }
    }

    fn stage(&mut self, container: u8, ts: i64, meta: u8, text: &[u8]) {
        let (chunk, offset) = self.alloc(container, text);
        let slot = usize::from(container);
        self.held[slot].lines += 1;
        self.held[slot].bytes += text.len();
        self.staged[slot].push(Entry { ts, chunk, offset, len: text.len() as u32, container, meta });
    }

    /// Adds the lines of `batches` (each container's already in order) at their place in the
    /// timestamp order. Returns the first position whose content changed: everything before
    /// it is as it was, everything from it on is new or has moved. `None` when nothing was
    /// added.
    pub(crate) fn append(&mut self, batches: &[Batch]) -> Option<usize> {
        for batch in batches {
            self.ensure_container(batch.container);
            let first = batch.blocks.iter().find_map(|block| block.lines.first());
            if let (Some(first), true) = (first, batch.skipped > 0) {
                self.stage(batch.container, first.ts, META_MARKER, skipped_marker_text(batch.skipped).as_bytes());
            }
            for block in &batch.blocks {
                for line in &block.lines {
                    self.stage(batch.container, line.ts, line.meta, block.text(line));
                }
            }
        }
        let earliest = self.staged.iter().filter_map(|run| run.first()).map(|entry| entry.ts).min()?;
        // New lines go after the lines already here that carry the same timestamp.
        let first_changed = self.entries.partition_point(|entry| entry.ts <= earliest);
        let mut staged = std::mem::take(&mut self.staged);
        let mut tail = std::mem::take(&mut self.tail);
        tail.clear();
        tail.extend(self.entries.drain(first_changed..));
        {
            let mut runs: Vec<&[Entry]> = Vec::with_capacity(staged.len() + 1);
            runs.push(&tail);
            runs.extend(staged.iter().map(Vec::as_slice));
            merge_runs(&mut runs, &mut self.entries);
        }
        staged.iter_mut().for_each(Vec::clear);
        self.staged = staged;
        self.tail = tail;
        Some(first_changed)
    }

    /// Brings the store back within its budget if it is over. Returns whether anything was
    /// dropped; `removed` then lists, in ascending order, the positions (as they were before
    /// the call) of the lines that went.
    pub(crate) fn evict(&mut self, removed: &mut Vec<u32>) -> bool {
        removed.clear();
        let over_lines = self.entries.len() > self.budget.max_lines;
        let over_bytes = self.bytes_held() > self.budget.max_bytes;
        if !over_lines && !over_bytes {
            return false;
        }
        let containers = self.held.len();
        let mut drop_lines = vec![0usize; containers];
        let mut drop_bytes = vec![0usize; containers];
        if over_lines {
            let lines: Vec<usize> = self.held.iter().map(|held| held.lines).collect();
            let target = self.budget.max_lines - self.budget.max_lines / 8;
            for (drop, (have, keep)) in drop_lines.iter_mut().zip(lines.iter().zip(fair_shares(&lines, target))) {
                *drop = have - keep;
            }
        }
        if over_bytes {
            let bytes: Vec<usize> = self.held.iter().map(|held| held.bytes).collect();
            let excess = self.bytes_held() - self.budget.max_bytes;
            let target = bytes.iter().sum::<usize>().saturating_sub(excess + self.budget.max_bytes / 8);
            for (drop, (have, keep)) in drop_bytes.iter_mut().zip(bytes.iter().zip(fair_shares(&bytes, target))) {
                *drop = have - keep;
            }
        }
        let mut dead_chunks: Vec<u32> = Vec::new();
        let (chunks, held) = (&mut self.chunks, &mut self.held);
        // A multi-line record goes whole: the continuation lines of a dropped line follow it
        // out (up to a bound, for logs that are nothing but "continuations").
        let mut following = vec![0usize; containers];
        let mut position = 0u32;
        self.entries.retain(|entry| {
            let slot = usize::from(entry.container);
            let over = drop_lines[slot] > 0 || drop_bytes[slot] > 0;
            let drop = over || (following[slot] > 0 && entry.meta & META_CONT != 0);
            following[slot] = match (over, drop) {
                (true, _) => MAX_RECORD_LINES,
                (false, true) => following[slot] - 1,
                // A marker in the middle of a record does not end it.
                (false, false) if entry.meta & META_MARKER != 0 => following[slot],
                (false, false) => 0,
            };
            if drop {
                drop_lines[slot] = drop_lines[slot].saturating_sub(1);
                drop_bytes[slot] = drop_bytes[slot].saturating_sub(entry.len as usize);
                held[slot].lines -= 1;
                held[slot].bytes -= entry.len as usize;
                removed.push(position);
                if let Some(Some(chunk)) = chunks.get_mut(entry.chunk as usize) {
                    chunk.live -= 1;
                    if chunk.live == 0 {
                        dead_chunks.push(entry.chunk);
                    }
                }
            }
            position += 1;
            !drop
        });
        self.evicted += removed.len() as u64;
        for id in dead_chunks {
            if self.open.contains(&Some(id)) {
                // Still being written to: empty it in place instead of freeing it.
                if let Some(Some(chunk)) = self.chunks.get_mut(id as usize) {
                    chunk.data.clear();
                }
            } else {
                self.free_if_dead(id);
            }
        }
        !removed.is_empty()
    }

    /// Drops every line.
    pub(crate) fn clear(&mut self) {
        self.evicted += self.entries.len() as u64;
        self.entries.clear();
        self.chunks.clear();
        self.free_slots.clear();
        self.chunk_bytes = 0;
        self.open.iter_mut().for_each(|open| *open = None);
        self.held.iter_mut().for_each(|held| *held = Held::default());
    }
}

/// How much of each size to keep so that the total is at most `target` and the cut is taken
/// from the largest first (water-filling): everything at or below the water line is kept
/// whole, everything above it is cut down to it.
pub(crate) fn fair_shares(sizes: &[usize], target: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_unstable_by_key(|at| sizes[*at]);
    let mut keep = vec![0; sizes.len()];
    let mut remaining = target;
    for (rank, at) in order.iter().enumerate() {
        let share = remaining / (sizes.len() - rank);
        keep[*at] = sizes[*at].min(share);
        remaining -= keep[*at];
    }
    keep
}

/// Merges runs that are each ordered by timestamp into `out`, ordered by timestamp; equal
/// timestamps keep the order of the runs (and the order within a run).
///
/// A run is taken in whole stretches up to the head of the next-earliest run, so a batch
/// dominated by one container costs a few binary searches rather than a comparison per line.
fn merge_runs(runs: &mut Vec<&[Entry]>, out: &mut Vec<Entry>) {
    out.reserve(runs.iter().map(|run| run.len()).sum());
    loop {
        // The run whose head is earliest (the first such run on ties), and the earliest head
        // among the others.
        let mut best: Option<(usize, i64)> = None;
        let mut next: Option<(usize, i64)> = None;
        for (at, run) in runs.iter().enumerate() {
            let Some(head) = run.first() else { continue };
            match best {
                Some((_, ts)) if head.ts >= ts => {
                    if next.is_none_or(|(_, next_ts)| head.ts < next_ts) {
                        next = Some((at, head.ts));
                    }
                }
                _ => {
                    next = best;
                    best = Some((at, head.ts));
                }
            }
        }
        let Some((at, _)) = best else { return };
        let run = runs[at];
        let stretch = match next {
            None => run.len(),
            // An earlier run also wins ties against a later one.
            Some((other, limit)) if at < other => run.partition_point(|entry| entry.ts <= limit),
            Some((_, limit)) => run.partition_point(|entry| entry.ts < limit),
        };
        out.extend_from_slice(&run[..stretch]);
        runs[at] = &run[stretch..];
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::logs::parse::Level;
    use crate::logs::split::BlockLine;

    /// A block of `(timestamp, text)` lines with no flags.
    pub(crate) fn block(lines: &[(i64, &str)]) -> Block {
        block_with(&lines.iter().map(|(ts, text)| (*ts, Level::Unknown as u8, *text)).collect::<Vec<_>>())
    }

    /// A block of `(timestamp, meta, text)` lines.
    pub(crate) fn block_with(lines: &[(i64, u8, &str)]) -> Block {
        let mut block = Block::default();
        for (ts, meta, text) in lines {
            block.lines.push(BlockLine { ts: *ts, off: block.bytes.len() as u32, len: text.len() as u32, meta: *meta });
            block.bytes.extend_from_slice(text.as_bytes());
        }
        block
    }

    pub(crate) fn batch(container: u8, lines: &[(i64, &str)]) -> Batch {
        Batch { container, skipped: 0, blocks: vec![block(lines)] }
    }

    pub(crate) fn texts(store: &Store) -> Vec<String> {
        store.entries().iter().map(|entry| String::from_utf8(store.text(entry).to_vec()).unwrap()).collect()
    }

    /// A tiny deterministic generator for property-style tests.
    pub(crate) struct Lcg(pub u64);

    impl Lcg {
        pub(crate) fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }

        pub(crate) fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    const ROOMY: Budget = Budget { max_lines: usize::MAX, max_bytes: usize::MAX };

    #[test]
    fn merges_containers_by_timestamp_and_reports_what_moved() {
        let mut store = Store::new(ROOMY);
        assert_eq!(store.append(&[]), None);
        assert_eq!(store.append(&[batch(0, &[(10, "a10"), (20, "a20"), (30, "a30")])]), Some(0));
        // Entirely newer: a plain append.
        assert_eq!(store.append(&[batch(1, &[(40, "b40")])]), Some(3));
        // Reaches back between existing lines; equal timestamps go after what is there.
        assert_eq!(store.append(&[batch(2, &[(20, "c20"), (25, "c25"), (50, "c50")])]), Some(2));
        assert_eq!(texts(&store), ["a10", "a20", "c20", "c25", "a30", "b40", "c50"]);
        // Several containers at once, with ties: container order decides.
        assert_eq!(
            store.append(&[batch(1, &[(60, "b60"), (70, "b70")]), batch(0, &[(60, "a60"), (65, "a65"), (70, "a70")])]),
            Some(7)
        );
        assert_eq!(texts(&store)[7..], ["a60", "b60", "a65", "a70", "b70"]);
        // A whole history arriving late (a container selected again) lands in front.
        assert_eq!(store.append(&[batch(3, &[(1, "d1"), (15, "d15")])]), Some(0));
        assert_eq!(texts(&store)[..4], ["d1", "a10", "d15", "a20"]);
        assert_eq!(store.len(), 14);
        assert_eq!(store.held()[0], Held { lines: 6, bytes: 18 });
        assert!(store.entries().windows(2).all(|pair| pair[0].ts <= pair[1].ts));
    }

    #[test]
    fn a_skip_marker_precedes_the_lines_that_survived() {
        let mut store = Store::new(ROOMY);
        store.append(&[batch(0, &[(10, "a")])]);
        store.append(&[Batch { container: 0, skipped: 1234, blocks: vec![block(&[(20, "b"), (30, "c")])] }]);
        assert_eq!(texts(&store), ["a", "1234 lines skipped: they arrived faster than they could be shown", "b", "c"]);
        assert_eq!(store.entry(1).meta, META_MARKER);
        assert_eq!(store.entry(1).ts, 20);
        // Nothing survived to anchor it to: nothing is recorded.
        assert_eq!(store.append(&[Batch { container: 0, skipped: 5, blocks: Vec::new() }]), None);
    }

    #[test]
    fn merging_random_batches_equals_sorting_everything() {
        let mut rng = Lcg(7);
        for round in 0..40 {
            let mut store = Store::new(ROOMY);
            let containers = 1 + rng.below(6) as usize;
            let mut clocks = vec![0i64; containers];
            let mut expected: Vec<(i64, u8, u32, String)> = Vec::new();
            let mut flush = 0u32;
            for _ in 0..(5 + rng.below(30)) {
                flush += 1;
                let mut batches = Vec::new();
                for (container, clock) in clocks.iter_mut().enumerate() {
                    // Some containers lag far behind, some write nothing this time.
                    let count = if rng.below(3) == 0 { 0 } else { rng.below(12) };
                    let mut lines = Vec::new();
                    for n in 0..count {
                        *clock += rng.below(4) as i64 * if rng.below(8) == 0 { 50 } else { 1 };
                        lines.push((*clock, format!("c{container} f{flush} n{n}")));
                    }
                    for (order, (ts, text)) in lines.iter().enumerate() {
                        expected.push((*ts, container as u8, flush * 1000 + order as u32, text.clone()));
                    }
                    let borrowed: Vec<(i64, &str)> = lines.iter().map(|(ts, text)| (*ts, text.as_str())).collect();
                    batches.push(batch(container as u8, &borrowed));
                }
                let before = texts(&store);
                if let Some(first_changed) = store.append(&batches) {
                    assert_eq!(texts(&store)[..first_changed], before[..first_changed], "round {round}");
                }
            }
            // The store's order: timestamp, then (for equal timestamps) the flush a line came
            // in with, then its container, then its place in the batch.
            expected.sort_by_key(|(ts, container, order, _)| (*ts, order / 1000, *container, *order));
            let expected: Vec<String> = expected.into_iter().map(|(.., text)| text).collect();
            assert_eq!(texts(&store), expected, "round {round}");
        }
    }

    #[test]
    fn water_filling_cuts_the_largest_first() {
        assert_eq!(fair_shares(&[10, 1000, 20, 500], 400), [10, 185, 20, 185]);
        assert_eq!(fair_shares(&[10, 20, 30], 100), [10, 20, 30]);
        assert_eq!(fair_shares(&[10, 20, 30], 60), [10, 20, 30]);
        assert_eq!(fair_shares(&[100, 100, 100], 30), [10, 10, 10]);
        assert_eq!(fair_shares(&[5, 0, 100], 0), [0, 0, 0]);
        assert_eq!(fair_shares(&[], 10), Vec::<usize>::new());
        let shares = fair_shares(&[7, 7, 7], 20);
        assert!(shares.iter().sum::<usize>() <= 20 && shares.iter().all(|s| *s >= 6));
    }

    #[test]
    fn stays_within_the_line_budget_and_evicts_the_noisy_container_first() {
        let mut store = Store::new(Budget { max_lines: 1000, max_bytes: usize::MAX });
        let mut removed = Vec::new();
        // A quiet container writes 50 lines early on.
        let quiet: Vec<(i64, String)> = (0..50).map(|n| (n, format!("quiet {n}"))).collect();
        let quiet: Vec<(i64, &str)> = quiet.iter().map(|(ts, text)| (*ts, text.as_str())).collect();
        store.append(&[batch(0, &quiet)]);
        assert!(!store.evict(&mut removed));
        // Then a firehose writes 20,000 in flushes of 40.
        let mut passes = 0;
        for flush in 0..500i64 {
            let noisy: Vec<(i64, String)> =
                (0..40).map(|n| (100 + flush * 40 + n, format!("noisy {flush} {n}"))).collect();
            let noisy: Vec<(i64, &str)> = noisy.iter().map(|(ts, text)| (*ts, text.as_str())).collect();
            store.append(&[batch(1, &noisy)]);
            let before = texts(&store);
            if store.evict(&mut removed) {
                passes += 1;
                // `removed` names exactly the lines that went.
                let mut gone = removed.iter().map(|at| *at as usize).peekable();
                let survivors: Vec<String> = before
                    .into_iter()
                    .enumerate()
                    .filter(|(at, _)| gone.next_if_eq(at).is_none())
                    .map(|(_, text)| text)
                    .collect();
                assert_eq!(texts(&store), survivors);
                assert!(removed.windows(2).all(|pair| pair[0] < pair[1]));
            }
            assert!(store.len() <= 1000, "{} lines after flush {flush}", store.len());
        }
        // Hysteresis: a pass frees an eighth of the budget, so most flushes need none.
        assert!((80..200).contains(&passes), "{passes} eviction passes");
        // Every quiet line is still there, in front; the firehose kept its newest lines.
        let texts = texts(&store);
        assert_eq!(texts[..50], (0..50).map(|n| format!("quiet {n}")).collect::<Vec<_>>());
        assert_eq!(texts.last().map(String::as_str), Some("noisy 499 39"));
        assert_eq!(store.held()[0].lines, 50);
        assert_eq!(store.held()[1].lines, store.len() - 50);
        assert_eq!(store.evicted(), 20_050 - store.len() as u64);
        assert!(store.entries().windows(2).all(|pair| pair[0].ts <= pair[1].ts));
    }

    #[test]
    fn stays_within_the_byte_budget_and_frees_chunks() {
        let budget = Budget { max_lines: usize::MAX, max_bytes: 256 * 1024 };
        let mut store = Store::new(budget);
        let mut removed = Vec::new();
        let line = "x".repeat(100);
        let mut peak = 0;
        for flush in 0..400i64 {
            let lines: Vec<(i64, &str)> = (0..50).map(|n| (flush * 50 + n, line.as_str())).collect();
            // Three containers; the third writes a tenth as often.
            let mut batches = vec![batch(0, &lines), batch(1, &lines)];
            if flush % 10 == 0 {
                batches.push(batch(2, &lines[..5]));
            }
            store.append(&batches);
            store.evict(&mut removed);
            peak = peak.max(store.bytes_held());
            assert!(store.bytes_held() <= budget.max_bytes, "{} bytes after flush {flush}", store.bytes_held());
        }
        // 4 MB went through; what is held is close to the budget, not far below it.
        assert!(peak > budget.max_bytes * 3 / 4, "peak {peak}");
        assert!(store.bytes_held() > budget.max_bytes / 2);
        // The slow container kept all 200 of its lines; the two busy ones share the rest.
        assert_eq!(store.held()[2].lines, 200);
        let (a, b) = (store.held()[0].lines, store.held()[1].lines);
        assert!(a.abs_diff(b) <= 50, "{a} vs {b}");
        // Every surviving line still reads back intact.
        assert!(store.entries().iter().all(|entry| store.text(entry) == line.as_bytes()));
        // Chunk slots are reused: 4 MB went through about a thousand chunks.
        assert!(store.chunks.len() < 100, "{} chunk slots", store.chunks.len());

        store.clear();
        assert_eq!((store.len(), store.bytes_held()), (0, 0));
        store.append(&[batch(1, &[(1, "again")])]);
        assert_eq!(texts(&store), ["again"]);
    }

    /// Regression: an empty line used to take no room, so the line after it had the same
    /// place — and, stamped alike, the same [`LineId`](crate::logs::LineId).
    #[test]
    fn no_two_held_lines_share_a_place_even_when_they_are_empty() {
        let mut store = Store::new(Budget { max_lines: 64, max_bytes: usize::MAX });
        let mut removed = Vec::new();
        let mut rng = Lcg(11);
        for flush in 0..400i64 {
            // Mostly empty lines, several per timestamp, in two containers.
            let lines: Vec<(i64, &str)> =
                (0..8).map(|n| (flush * 4 + n / 2, if rng.below(3) == 0 { "text" } else { "" })).collect();
            store.append(&[batch(0, &lines), batch(1, &lines[..3])]);
            store.evict(&mut removed);
            let mut places: Vec<(u32, u32)> = store.entries().iter().map(|entry| (entry.chunk, entry.offset)).collect();
            places.sort_unstable();
            let held = places.len();
            places.dedup();
            assert_eq!(places.len(), held, "after flush {flush}");
            assert!(store.entries().iter().all(|entry| matches!(store.text(entry), b"" | b"text")));
        }
        assert!(store.evicted() > 3000);
        // The padding is not text: an empty line still counts for nothing.
        let text: usize = store.entries().iter().map(|entry| entry.len as usize).sum();
        assert_eq!(store.held().iter().map(|held| held.bytes).sum::<usize>(), text);
    }

    #[test]
    fn a_line_larger_than_a_chunk_gets_its_own() {
        let mut store = Store::new(Budget { max_lines: usize::MAX, max_bytes: 64 * 1024 });
        let big = "y".repeat(10_000);
        store.append(&[batch(0, &[(1, "small"), (2, &big), (3, "small again")])]);
        assert_eq!(texts(&store), ["small", big.as_str(), "small again"]);
    }
}
