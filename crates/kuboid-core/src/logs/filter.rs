// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! Which lines of the store are shown: container set, minimum level and text search, kept as
//! an index of store positions that is extended as lines arrive.
//!
//! [`ViewIndex::extend`] looks only at lines it has not seen, so following a stream costs
//! O(new lines). When a flush merges lines into the tail or an eviction pass removes some,
//! the index is cut back ([`ViewIndex::truncate_from`]) or renumbered ([`ViewIndex::remap`])
//! and extended again; it is never rebuilt for that. A *changed* filter builds a second index
//! in slices off the UI thread (see `view.rs`) and swaps it in when it has caught up.
//!
//! Multi-line records: in [`TextMode::Filter`] a record is shown whole when any of its lines
//! matches, so a stack trace is never torn apart by a search for one of its frames.

use std::ops::Range;

use memchr::memmem;

use super::parse::{Level, META_CONT, META_LEVEL, META_MARKER};
use super::store::{Entry, Store};

/// What the text of a [`LogFilter`] does to the lines that do not match it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextMode {
    /// Only matching lines (and the rest of their multi-line record) are shown.
    #[default]
    Filter,
    /// Every line stays; matches are counted and can be stepped through.
    Highlight,
}

/// What to show of a pod's log, apart from the container selection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct LogFilter {
    /// Search text; empty for none. A substring unless `regex` is set.
    pub text: String,
    pub mode: TextMode,
    /// Treat `text` as a regular expression (Rust `regex` syntax).
    pub regex: bool,
    pub case_sensitive: bool,
    /// Hide lines whose level is known and below this.
    pub min_level: Option<Level>,
    /// With `min_level`: also hide lines whose level could not be recognised.
    pub hide_unknown_level: bool,
}

/// The search text of a [`LogFilter`] is not a valid regular expression.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid search pattern: {0}")]
pub struct FilterError(pub String);

/// A set of container indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContainerMask([u64; 4]);

impl ContainerMask {
    pub(crate) const ALL: Self = Self([u64::MAX; 4]);
    pub(crate) const NONE: Self = Self([0; 4]);

    pub(crate) fn insert(&mut self, container: u8) {
        self.0[usize::from(container >> 6)] |= 1 << (container & 63);
    }

    pub(crate) fn contains(&self, container: u8) -> bool {
        self.0[usize::from(container >> 6)] & (1 << (container & 63)) != 0
    }
}

/// A compiled text search.
enum Matcher {
    Literal(memmem::Finder<'static>),
    /// ASCII letters match in either case. `needle` is lower-case; candidates are found by
    /// looking for its (probably) rarest byte.
    Folded {
        needle: Box<[u8]>,
        anchor: usize,
        low: u8,
        high: u8,
    },
    Regex(regex::bytes::Regex),
}

/// How common a byte is in log text, roughly; lower is rarer.
fn commonness(byte: u8) -> u8 {
    match byte.to_ascii_lowercase() {
        b' ' => 255,
        b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b's' | b'r' => 200,
        b'0'..=b'9' | b'l' | b'd' | b'c' | b'u' | b'm' | b'h' | b'p' => 150,
        b'a'..=b'z' => 100,
        b'.' | b':' | b'-' | b'/' | b'"' | b'=' | b',' | b'_' | b'[' | b']' => 120,
        _ => 20,
    }
}

impl Matcher {
    fn new(filter: &LogFilter) -> Result<Option<Self>, FilterError> {
        if filter.text.is_empty() {
            return Ok(None);
        }
        let regex = |pattern: &str| {
            regex::bytes::RegexBuilder::new(pattern)
                .case_insensitive(!filter.case_sensitive)
                .build()
                .map(Matcher::Regex)
                .map_err(|e| FilterError(e.to_string()))
        };
        let matcher = if filter.regex {
            regex(&filter.text)?
        } else if filter.case_sensitive {
            Matcher::Literal(memmem::Finder::new(filter.text.as_bytes()).into_owned())
        } else if filter.text.is_ascii() {
            let needle: Box<[u8]> = filter.text.to_ascii_lowercase().into_bytes().into();
            let anchor = (0..needle.len()).min_by_key(|at| commonness(needle[*at])).unwrap_or(0);
            let low = needle[anchor];
            Matcher::Folded { anchor, low, high: low.to_ascii_uppercase(), needle }
        } else {
            // Case folding beyond ASCII is the regex engine's business.
            regex(&regex::escape(&filter.text))?
        };
        Ok(Some(matcher))
    }

    /// The first match at or after `from`, as a byte range.
    fn find(&self, haystack: &[u8], from: usize) -> Option<Range<usize>> {
        match self {
            Matcher::Literal(finder) => {
                let at = from + finder.find(haystack.get(from..)?)?;
                Some(at..at + finder.needle().len())
            }
            Matcher::Folded { needle, anchor, low, high } => {
                let last_start = haystack.len().checked_sub(needle.len())?;
                let mut search = from + anchor;
                while search <= last_start + anchor {
                    let window = &haystack[search..=last_start + anchor];
                    let hit =
                        if low == high { memchr::memchr(*low, window) } else { memchr::memchr2(*low, *high, window) }?;
                    let start = search + hit - anchor;
                    if haystack[start..start + needle.len()].eq_ignore_ascii_case(needle) {
                        return Some(start..start + needle.len());
                    }
                    search += hit + 1;
                }
                None
            }
            Matcher::Regex(regex) => regex.find_at(haystack, from.min(haystack.len())).map(|m| m.range()),
        }
    }

    fn is_match(&self, haystack: &[u8]) -> bool {
        match self {
            Matcher::Regex(regex) => regex.is_match(haystack),
            _ => self.find(haystack, 0).is_some(),
        }
    }
}

/// A [`LogFilter`] and a container set, ready to be applied to lines.
pub(crate) struct Compiled {
    pub(crate) filter: LogFilter,
    pub(crate) mask: ContainerMask,
    matcher: Option<Matcher>,
    min_level: u8,
}

impl Compiled {
    pub(crate) fn new(filter: LogFilter, mask: ContainerMask) -> Result<Self, FilterError> {
        let matcher = Matcher::new(&filter)?;
        let min_level = filter.min_level.map_or(0, |level| level as u8);
        Ok(Self { filter, mask, matcher, min_level })
    }

    /// Everything, with no search.
    pub(crate) fn show_all() -> Self {
        Self { filter: LogFilter::default(), mask: ContainerMask::ALL, matcher: None, min_level: 0 }
    }

    /// Whether the container and level of a line let it through (text aside).
    fn admits(&self, entry: &Entry) -> bool {
        if !self.mask.contains(entry.container) {
            return false;
        }
        if entry.meta & META_MARKER != 0 {
            return true;
        }
        match entry.meta & META_LEVEL {
            0 => !(self.filter.hide_unknown_level && self.min_level > 0),
            level => level >= self.min_level,
        }
    }

    pub(crate) fn has_text(&self) -> bool {
        self.matcher.is_some()
    }

    /// Byte ranges of `text` that match the search, in order and not overlapping (at most
    /// `max` of them). Empty without a search.
    pub(crate) fn match_ranges(&self, text: &str, max: usize) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let Some(matcher) = &self.matcher else { return ranges };
        let mut from = 0;
        while ranges.len() < max
            && let Some(found) = matcher.find(text.as_bytes(), from)
        {
            if found.is_empty() {
                // An empty regex match: step over one character and look again.
                from = (found.end + 1..=text.len()).find(|at| text.is_char_boundary(*at)).unwrap_or(text.len() + 1);
            } else {
                from = found.end;
                // A byte-oriented match is only reported when it is a clean slice of the text.
                if text.is_char_boundary(found.start) && text.is_char_boundary(found.end) {
                    ranges.push(found);
                }
            }
            if from > text.len() {
                break;
            }
        }
        ranges
    }
}

/// How far back from the point of extension the state of open multi-line records is
/// reconstructed. A record whose first line is further back is treated as starting afresh.
const GROUP_LOOKBACK: usize = 16_384;
/// Lines of a not-yet-matching record that are remembered in case a later line of it matches.
const MAX_PENDING: usize = 256;

/// The open multi-line record of one container while extending a text-filtered index.
#[derive(Default)]
struct Group {
    /// Some line of the record matched, so all of it is shown.
    matched: bool,
    /// Its lines so far, while none has matched.
    pending: Vec<u32>,
}

/// The visible lines under one filter, as ascending store positions.
pub(crate) struct ViewIndex {
    compiled: std::sync::Arc<Compiled>,
    rows: Vec<u32>,
    /// Positions of the lines whose own text matches the search (in filter mode a subset of
    /// `rows`; in highlight mode the matches among all admitted lines).
    hits: Vec<u32>,
    /// Store positions below this have been looked at.
    built: usize,
}

impl ViewIndex {
    pub(crate) fn new(compiled: std::sync::Arc<Compiled>) -> Self {
        Self { compiled, rows: Vec::new(), hits: Vec::new(), built: 0 }
    }

    pub(crate) fn compiled(&self) -> &std::sync::Arc<Compiled> {
        &self.compiled
    }

    pub(crate) fn rows(&self) -> &[u32] {
        &self.rows
    }

    pub(crate) fn hits(&self) -> &[u32] {
        &self.hits
    }

    pub(crate) fn built(&self) -> usize {
        self.built
    }

    /// Forgets everything at or after store position `position` (the lines there moved).
    pub(crate) fn truncate_from(&mut self, position: usize) {
        if position < self.built {
            let position = position as u32;
            self.rows.truncate(self.rows.partition_point(|row| *row < position));
            self.hits.truncate(self.hits.partition_point(|row| *row < position));
            self.built = position as usize;
        }
    }

    /// Renumbers after the lines at the (ascending) store positions `removed` were dropped.
    pub(crate) fn remap(&mut self, removed: &[u32]) {
        if removed.is_empty() {
            return;
        }
        let renumber = |positions: &mut Vec<u32>| {
            let mut gone = 0usize;
            positions.retain_mut(|position| {
                while gone < removed.len() && removed[gone] < *position {
                    gone += 1;
                }
                if removed.get(gone) == Some(position) {
                    return false;
                }
                *position -= gone as u32;
                true
            });
        };
        renumber(&mut self.rows);
        renumber(&mut self.hits);
        self.built -= removed.partition_point(|position| (*position as usize) < self.built);
    }

    /// Looks at up to `limit` further lines of `store`. Returns whether the index now covers
    /// all of it.
    pub(crate) fn extend(&mut self, store: &Store, limit: usize) -> bool {
        let end = store.len().min(self.built.saturating_add(limit));
        if self.built >= end {
            return self.built >= store.len();
        }
        let compiled = self.compiled.clone();
        let entries = &store.entries()[self.built..end];
        match &compiled.matcher {
            None => {
                let admitted = entries.iter().zip(self.built as u32..).filter(|(entry, _)| compiled.admits(entry));
                self.rows.extend(admitted.map(|(_, position)| position));
            }
            Some(matcher) if compiled.filter.mode == TextMode::Highlight => {
                for (entry, position) in entries.iter().zip(self.built as u32..) {
                    if compiled.admits(entry) {
                        self.rows.push(position);
                        if entry.meta & META_MARKER == 0 && matcher.is_match(store.text(entry)) {
                            self.hits.push(position);
                        }
                    }
                }
            }
            Some(matcher) => {
                let mut groups = self.open_groups(store, matcher);
                for (entry, position) in entries.iter().zip(self.built as u32..) {
                    if !compiled.admits(entry) {
                        continue;
                    }
                    if entry.meta & META_MARKER != 0 {
                        self.rows.push(position);
                        continue;
                    }
                    let own = matcher.is_match(store.text(entry));
                    let group = &mut groups[usize::from(entry.container)];
                    if entry.meta & META_CONT == 0 {
                        group.matched = own;
                        group.pending.clear();
                    } else if own && !group.matched {
                        // A later line of the record matched: its earlier lines come along.
                        group.matched = true;
                        for earlier in group.pending.drain(..) {
                            let at = self.rows.partition_point(|row| *row < earlier);
                            // Already there when the record was shown before a merge cut the
                            // index back to the middle of it.
                            if self.rows.get(at) != Some(&earlier) {
                                self.rows.insert(at, earlier);
                            }
                        }
                    }
                    if own {
                        self.hits.push(position);
                    }
                    if group.matched {
                        self.rows.push(position);
                    } else if group.pending.len() < MAX_PENDING {
                        group.pending.push(position);
                    }
                }
            }
        }
        self.built = end;
        self.built >= store.len()
    }

    /// The state of every container's open record just before position `built`, worked out
    /// from the lines before it.
    fn open_groups(&self, store: &Store, matcher: &Matcher) -> Vec<Group> {
        let containers = store.held().len();
        let mut groups: Vec<Group> = (0..containers).map(|_| Group::default()).collect();
        let mut head_found = vec![false; containers];
        let mut open = containers;
        let start = self.built.saturating_sub(GROUP_LOOKBACK);
        for position in (start..self.built).rev() {
            if open == 0 {
                break;
            }
            let entry = store.entry(position);
            let slot = usize::from(entry.container);
            if head_found[slot] || entry.meta & META_MARKER != 0 {
                continue;
            }
            if self.compiled.admits(entry) {
                let group = &mut groups[slot];
                group.pending.push(position as u32);
                group.matched |= matcher.is_match(store.text(entry));
            }
            if entry.meta & META_CONT == 0 {
                head_found[slot] = true;
                open -= 1;
            }
        }
        for group in &mut groups {
            if group.matched {
                group.pending.clear();
            } else {
                group.pending.reverse();
                group.pending.truncate(MAX_PENDING);
            }
        }
        groups
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::logs::parse::META_JSON;
    use crate::logs::store::testing::{Lcg, batch, block_with};
    use crate::logs::store::{Batch, Budget};

    const ROOMY: Budget = Budget { max_lines: usize::MAX, max_bytes: usize::MAX };

    fn text(text: &str) -> LogFilter {
        LogFilter { text: text.to_owned(), ..LogFilter::default() }
    }

    fn compiled(filter: LogFilter) -> Arc<Compiled> {
        Arc::new(Compiled::new(filter, ContainerMask::ALL).expect("valid filter"))
    }

    fn full(store: &Store, compiled: &Arc<Compiled>) -> ViewIndex {
        let mut index = ViewIndex::new(compiled.clone());
        assert!(index.extend(store, usize::MAX));
        index
    }

    fn shown(store: &Store, index: &ViewIndex) -> Vec<String> {
        index
            .rows()
            .iter()
            .map(|at| String::from_utf8(store.text(store.entry(*at as usize)).to_vec()).unwrap())
            .collect()
    }

    #[test]
    fn substring_search_ignores_case_unless_asked_not_to() {
        let find = |filter: LogFilter, haystack: &str| {
            Matcher::new(&filter).expect("valid").expect("has text").find(haystack.as_bytes(), 0)
        };
        assert_eq!(find(text("timeout"), "read TIMEOUT after 30s"), Some(5..12));
        assert_eq!(find(text("TimeOut"), "a timeout"), Some(2..9));
        assert_eq!(find(text("timeout"), "time out"), None);
        assert_eq!(find(text("x"), ""), None);
        assert_eq!(find(text("abc"), "ab"), None);
        assert_eq!(find(text("aab"), "aaab"), Some(1..4));
        assert_eq!(find(text("[x]"), "a [X] b"), Some(2..5));
        assert_eq!(find(text("zz"), "z z zZ"), Some(4..6));
        assert_eq!(find(LogFilter { case_sensitive: true, ..text("Timeout") }, "timeout Timeout"), Some(8..15));
        // Beyond ASCII the regex engine folds case.
        assert_eq!(find(text("stra\u{df}e \u{c9}t\u{e9}"), "STRA\u{df}E \u{e9}T\u{c9}"), Some(0..13));
        // Regex mode, and its errors.
        let regex = LogFilter { regex: true, ..text(r"took \d+ms") };
        assert_eq!(find(regex, "request TOOK 512ms"), Some(8..18));
        let error = Matcher::new(&LogFilter { regex: true, ..text("(unclosed") }).err().expect("an error");
        assert!(error.to_string().starts_with("invalid search pattern: "), "{error}");
        assert!(Matcher::new(&text("")).expect("valid").is_none());
        // A literal is never a pattern.
        assert_eq!(find(text("a.c"), "abc a.c"), Some(4..7));
    }

    #[test]
    fn match_ranges_are_ordered_and_on_character_boundaries() {
        let ranges = |filter: LogFilter, haystack: &str| compiled(filter).match_ranges(haystack, 8);
        assert_eq!(ranges(text("ab"), "ab AB xab"), [0..2, 3..5, 7..9]);
        assert_eq!(ranges(text("aa"), "aaaaa"), [0..2, 2..4]);
        assert_eq!(ranges(text(""), "anything"), Vec::<Range<usize>>::new());
        assert_eq!(ranges(LogFilter { regex: true, ..text("x*") }, "a\u{e9}xx"), vec![3..5]);
        assert_eq!(compiled(text("a")).match_ranges("aaaaaaaaaaaa", 3).len(), 3);
    }

    #[test]
    fn filters_by_container_level_and_text() {
        let mut store = Store::new(ROOMY);
        let info = Level::Info as u8;
        let warn = Level::Warn as u8;
        let error = Level::Error as u8;
        store.append(&[
            Batch {
                container: 0,
                skipped: 0,
                blocks: vec![block_with(&[
                    (10, info, "a info one"),
                    (30, error, "a error two"),
                    (50, 0, "a unknown three"),
                    (70, warn | META_JSON, "{\"msg\":\"a warn four\"}"),
                ])],
            },
            Batch {
                container: 1,
                skipped: 3,
                blocks: vec![block_with(&[
                    (20, info, "b info one"),
                    (40, warn, "b warn two"),
                    (60, error, "b error three"),
                ])],
            },
        ]);
        let view = |filter: LogFilter, containers: &[u8]| {
            let mut mask = ContainerMask::NONE;
            containers.iter().for_each(|c| mask.insert(*c));
            let compiled = Arc::new(Compiled::new(filter, mask).expect("valid"));
            let index = full(&store, &compiled);
            (shown(&store, &index), index.hits().len())
        };
        let marker = "3 lines skipped: they arrived faster than they could be shown";
        assert_eq!(
            view(LogFilter::default(), &[0, 1]).0,
            [
                "a info one",
                marker,
                "b info one",
                "a error two",
                "b warn two",
                "a unknown three",
                "b error three",
                "{\"msg\":\"a warn four\"}"
            ]
        );
        assert_eq!(
            view(LogFilter::default(), &[0]).0,
            ["a info one", "a error two", "a unknown three", "{\"msg\":\"a warn four\"}"]
        );
        assert_eq!(view(LogFilter::default(), &[]).0, Vec::<String>::new());
        let min_warn = LogFilter { min_level: Some(Level::Warn), ..LogFilter::default() };
        assert_eq!(
            view(min_warn.clone(), &[0, 1]).0,
            [marker, "a error two", "b warn two", "a unknown three", "b error three", "{\"msg\":\"a warn four\"}"]
        );
        assert_eq!(
            view(LogFilter { hide_unknown_level: true, ..min_warn }, &[0, 1]).0,
            [marker, "a error two", "b warn two", "b error three", "{\"msg\":\"a warn four\"}"]
        );
        // Text: filter mode keeps matches (and markers); highlight mode keeps everything.
        assert_eq!(view(text("TWO"), &[0, 1]), (vec![marker.to_owned(), "a error two".into(), "b warn two".into()], 2));
        let highlight = LogFilter { mode: TextMode::Highlight, ..text("two") };
        assert_eq!(view(highlight, &[0, 1]), (view(LogFilter::default(), &[0, 1]).0, 2));
        // A marker is never a hit, even when its text matches.
        assert_eq!(view(text("skipped"), &[0, 1]), (vec![marker.to_owned()], 0));
        assert_eq!(
            view(LogFilter { min_level: Some(Level::Error), ..text("b ") }, &[0, 1]).0,
            [marker, "b error three"]
        );
    }

    /// One container's stack trace, interleaved with another container's lines.
    fn trace_store() -> Store {
        let mut store = Store::new(ROOMY);
        let error = Level::Error as u8;
        let cont = error | META_CONT;
        store.append(&[
            Batch {
                container: 0,
                skipped: 0,
                blocks: vec![block_with(&[
                    (10, Level::Info as u8, "a started"),
                    (20, error, "a request failed"),
                    (22, cont, "java.lang.IllegalStateException: pool closed"),
                    (24, cont, "\tat com.example.Pool.take(Pool.java:42)"),
                    (26, cont, "Caused by: java.net.SocketTimeoutException: connect timed out"),
                    (28, cont, "\t... 12 more"),
                    (40, Level::Info as u8, "a recovered"),
                ])],
            },
            batch(1, &[(21, "b one"), (23, "b pool two"), (25, "b three"), (41, "b four")]),
        ]);
        store
    }

    #[test]
    fn a_multi_line_record_is_shown_whole_when_any_of_its_lines_matches() {
        let store = trace_store();
        let trace = [
            "a request failed",
            "java.lang.IllegalStateException: pool closed",
            "\tat com.example.Pool.take(Pool.java:42)",
            "Caused by: java.net.SocketTimeoutException: connect timed out",
            "\t... 12 more",
        ];
        // The first line matches.
        let index = full(&store, &compiled(text("request failed")));
        assert_eq!(shown(&store, &index), trace);
        assert_eq!(index.hits().len(), 1);
        // Only a line in the middle matches: the lines before it are pulled in, in order.
        let index = full(&store, &compiled(text("SocketTimeout")));
        assert_eq!(shown(&store, &index), trace);
        assert_eq!(index.hits().len(), 1);
        // A match in both containers: the other container's line sits where it belongs.
        let index = full(&store, &compiled(text("pool")));
        assert_eq!(shown(&store, &index), [trace[0], trace[1], "b pool two", trace[2], trace[3], trace[4]]);
        assert_eq!(index.hits().len(), 3);
        // No line of the record matches: none of it is shown.
        let index = full(&store, &compiled(text("recovered")));
        assert_eq!(shown(&store, &index), ["a recovered"]);
        // Highlight mode never groups.
        let index = full(&store, &compiled(LogFilter { mode: TextMode::Highlight, ..text("SocketTimeout") }));
        assert_eq!((index.rows().len(), index.hits().len()), (store.len(), 1));
    }

    #[test]
    fn extending_in_slices_equals_extending_at_once() {
        let store = trace_store();
        for needle in ["pool", "SocketTimeout", "request failed", "more", "b ", "nothing matches this"] {
            let compiled = compiled(text(needle));
            let whole = full(&store, &compiled);
            for slice in 1..=store.len() {
                let mut index = ViewIndex::new(compiled.clone());
                while !index.extend(&store, slice) {}
                assert_eq!(index.rows(), whole.rows(), "{needle:?} in slices of {slice}");
                assert_eq!(index.hits(), whole.hits(), "{needle:?} in slices of {slice}");
            }
        }
    }

    /// Random lines for several containers: plain records, some with continuations, with
    /// words drawn from a small vocabulary so that searches hit often.
    fn random_batches(rng: &mut Lcg, clocks: &mut [i64], open: &mut [bool]) -> Vec<Batch> {
        const WORDS: [&str; 8] = ["alpha", "beta", "gamma", "delta", "pool", "timeout", "error", "ok"];
        const LEVELS: [Level; 4] = [Level::Unknown, Level::Info, Level::Warn, Level::Error];
        let mut batches = Vec::new();
        for (container, clock) in clocks.iter_mut().enumerate() {
            if rng.below(4) == 0 {
                continue;
            }
            let mut lines: Vec<(i64, u8, String)> = Vec::new();
            for _ in 0..rng.below(9) {
                *clock += rng.below(5) as i64 * if rng.below(10) == 0 { 40 } else { 1 };
                let words = format!(
                    "{} {} {}",
                    WORDS[rng.below(8) as usize],
                    WORDS[rng.below(8) as usize],
                    WORDS[rng.below(8) as usize]
                );
                let continues = open[container] && rng.below(3) != 0;
                let meta = if continues { META_CONT } else { LEVELS[rng.below(4) as usize] as u8 };
                open[container] = true;
                lines.push((*clock, meta, format!("c{container} {words}")));
            }
            let borrowed: Vec<(i64, u8, &str)> =
                lines.iter().map(|(ts, meta, text)| (*ts, *meta, text.as_str())).collect();
            batches.push(Batch {
                container: container as u8,
                skipped: rng.below(12) / 11,
                blocks: vec![block_with(&borrowed)],
            });
        }
        batches
    }

    #[test]
    fn an_index_kept_up_to_date_equals_one_built_from_scratch() {
        let filters = [
            LogFilter::default(),
            text("pool"),
            text("TIMEOUT"),
            LogFilter { mode: TextMode::Highlight, ..text("error") },
            LogFilter { min_level: Some(Level::Warn), ..LogFilter::default() },
            LogFilter { min_level: Some(Level::Warn), hide_unknown_level: true, ..text("alpha") },
            LogFilter { regex: true, ..text("c[13] .*(beta|gamma)") },
        ];
        let mut rng = Lcg(42);
        let (mut merges, mut evictions) = (0, 0);
        for round in 0..30 {
            // Small budgets, so that eviction passes happen in most rounds.
            let budget = if round % 3 == 0 { ROOMY } else { Budget { max_lines: 40 + round, max_bytes: usize::MAX } };
            let mut store = Store::new(budget);
            let containers = 1 + rng.below(5) as usize;
            let mut mask = ContainerMask::ALL;
            if round % 4 == 1 {
                mask = ContainerMask::NONE;
                (0..containers as u8).filter(|c| c % 2 == 0).for_each(|c| mask.insert(c));
            }
            let compiled: Vec<Arc<Compiled>> =
                filters.iter().map(|f| Arc::new(Compiled::new(f.clone(), mask).expect("valid"))).collect();
            let mut live: Vec<ViewIndex> = compiled.iter().map(|c| ViewIndex::new(c.clone())).collect();
            let (mut clocks, mut open) = (vec![0i64; containers], vec![false; containers]);
            let mut removed = Vec::new();
            for flush in 0..60 {
                let before = store.len();
                let first_changed = store.append(&random_batches(&mut rng, &mut clocks, &mut open));
                merges += usize::from(first_changed.is_some_and(|at| at < before));
                let evicted = store.evict(&mut removed);
                evictions += usize::from(evicted);
                for (index, compiled) in live.iter_mut().zip(&compiled) {
                    if let Some(position) = first_changed {
                        index.truncate_from(position);
                    }
                    if evicted {
                        index.remap(&removed);
                    }
                    // Sometimes a slice at a time, as a rebuild running alongside would.
                    let slice = if flush % 2 == 0 { usize::MAX } else { 1 + rng.below(7) as usize };
                    while !index.extend(&store, slice) {}
                    let fresh = full(&store, compiled);
                    let label = format!("round {round}, flush {flush}, filter {:?}", compiled.filter);
                    assert_eq!(index.rows(), fresh.rows(), "rows: {label}");
                    assert_eq!(index.hits(), fresh.hits(), "hits: {label}");
                    assert_eq!(index.built(), store.len());
                }
            }
        }
        // The interesting paths were actually taken: merges into the middle, eviction passes.
        assert!(merges > 300, "{merges} merges");
        assert!(evictions > 100, "{evictions} eviction passes");
    }
}
