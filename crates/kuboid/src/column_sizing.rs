//! Auto-sizing of the resource table's columns: each column is as wide as its widest content
//! (header or cell, as drawn), between [`MIN_WIDTH`] and [`MAX_WIDTH`].
//!
//! Everything here is pure (no GPUI), so it can be tested and timed on its own. The work is
//! split so that a table of 20k+ rows never shapes text per cell:
//!
//! 1. [`scan`] walks every row of the view once. A cell costs one table lookup per byte to
//!    *estimate* its width from per-character advances ([`Advances`]), and most cells are
//!    skipped before that: a cell that cannot beat the column's current candidates even if every
//!    byte were the font's widest character, a repeat of the previous cell (interned
//!    namespaces), and every cell of a column that has already reached the cap.
//! 2. [`resolve`] shapes only the [`CANDIDATES`] widest strings per column with the real text
//!    system (passed in as a closure) and turns the result into a column width.
//! 3. [`Pacer`] decides when to do this: at once when the row set changes shape (first rows,
//!    list completion, namespaces, columns), at most every [`GROW_INTERVAL`] while rows merely
//!    churn, once typing in the search box has paused for [`SEARCH_SETTLE`], and never during a
//!    drag. [`merged`] makes the churn and typing passes grow-only, so widths only shrink at the
//!    moments a user expects the table to rearrange.

use std::time::{Duration, Instant};

use kuboid_core::types::{Cell, Row};

/// Narrowest automatic width: keeps a one-character column grabbable and its header readable.
pub(crate) const MIN_WIDTH: f32 = 48.;
/// Safety cap for an automatic width. Text beyond it is cut with an ellipsis (the full value is
/// in the tooltip and the clipboard); a user may still drag a column wider.
pub(crate) const MAX_WIDTH: f32 = 480.;
/// Strings per column whose real width is measured.
pub(crate) const CANDIDATES: usize = 3;
/// Rows that merely change (churn, pages of a list) re-fit the columns at most this often.
pub(crate) const GROW_INTERVAL: Duration = Duration::from_millis(400);
/// How long the search text must rest before the columns are fitted to what it matches: each
/// keystroke changes the matching rows, and narrowing columns at typing speed would shift
/// everything to their right ten times a second.
pub(crate) const SEARCH_SETTLE: Duration = Duration::from_millis(300);
/// How soon to look again while a drag is holding a re-fit back.
pub(crate) const DRAG_RETRY: Duration = Duration::from_millis(150);
/// Added to every fitted width: layout rounds to device pixels, and text even a fraction of a
/// pixel wider than its cell is truncated.
const SLACK: f32 = 1.;
/// A summed-advances estimate this far past the cap is taken to exceed it without measuring.
const SURELY_CAPPED: f32 = 1.1;
/// A fit narrows a column only by at least this much: a pixel or two less is not worth moving
/// every column to its right.
const SHRINK_STEP: f32 = 8.;
/// Fixed-point unit of the estimates: 1/64 px.
const UNIT: f32 = 64.;

const YEAR: i64 = 365 * 86_400;

/// The fonts a cell can be drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Face {
    /// The table's text.
    Ui,
    /// Names (monospace, medium weight).
    Mono,
    /// The smaller text inside a badge.
    Badge,
}

/// Advance widths of one font at one size, for estimating a string's width without shaping it.
pub(crate) struct Advances {
    /// 1/64 px per UTF-8 byte: the character's advance for ASCII, a generous one for the lead
    /// byte of anything else, zero for continuation bytes.
    by_byte: [u16; 256],
    widest: u32,
}

impl Advances {
    /// `advance` is asked for every printable ASCII character; `other` stands in for all
    /// non-ASCII characters (use about one em).
    pub(crate) fn new(mut advance: impl FnMut(char) -> f32, other: f32) -> Self {
        let units = |px: f32| (px.max(0.) * UNIT).ceil().min(f32::from(u16::MAX)) as u16;
        let mut by_byte = [0u16; 256];
        for byte in 0x20u8..0x7f {
            by_byte[byte as usize] = units(advance(byte as char));
        }
        // A tab is drawn as some spaces; anything else below 0x20 has no width.
        by_byte[b'\t' as usize] = by_byte[b' ' as usize].saturating_mul(4);
        by_byte[0xc0..].fill(units(other));
        let widest = by_byte.iter().copied().max().map_or(0, u32::from);
        Self { by_byte, widest }
    }

    /// Every character `px` wide.
    #[cfg(test)]
    pub(crate) fn fixed(px: f32) -> Self {
        Self::new(|_| px, px)
    }

    #[inline]
    fn units(&self, text: &str) -> u32 {
        text.as_bytes().iter().map(|&byte| u32::from(self.by_byte[byte as usize])).sum()
    }

    /// Estimated width of `text` in pixels: the sum of its characters' advances.
    pub(crate) fn estimate(&self, text: &str) -> f32 {
        self.units(text) as f32 / UNIT
    }

    /// The widest of the ASCII characters `among` (the first of equals).
    fn widest_of(&self, among: &str) -> char {
        let mut widest = (0u16, ' ');
        for byte in among.bytes() {
            let advance = self.by_byte[byte as usize];
            if advance > widest.0 || widest.1 == ' ' {
                widest = (advance, byte as char);
            }
        }
        widest.1
    }

    /// Estimated width of `n` printed in decimal, without printing it.
    fn int_units(&self, n: i64) -> u32 {
        let mut units = if n < 0 { u32::from(self.by_byte[b'-' as usize]) } else { 0 };
        let mut rest = n.unsigned_abs();
        loop {
            units += u32::from(self.by_byte[(b'0' + (rest % 10) as u8) as usize]);
            rest /= 10;
            if rest == 0 {
                return units;
            }
        }
    }
}

/// What the sizing needs to know about how the table draws its cells.
pub(crate) struct Metrics {
    pub ui: Advances,
    pub mono: Advances,
    pub badge: Advances,
    /// Left plus right padding of a table cell.
    pub cell_padding: f32,
    /// Left plus right padding inside a badge.
    pub badge_padding: f32,
    /// Room kept beside every header name for the sort arrow (gap and icon), whether or not the
    /// column is sorted: sorting must not move the columns.
    pub sort_reserve: f32,
}

impl Metrics {
    pub(crate) fn face(&self, face: Face) -> &Advances {
        match face {
            Face::Ui => &self.ui,
            Face::Mono => &self.mono,
            Face::Badge => &self.badge,
        }
    }

    /// Whether `text` drawn in `face` is likely cut off in a column `width` wide.
    pub(crate) fn overflows(&self, face: Face, text: &str, width: f32) -> bool {
        self.face(face).estimate(text) > width - self.cell_padding
    }
}

/// Where a column's value comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    Namespace,
    Name,
    Created,
    /// Index into the row's cells.
    Cell(usize),
}

/// How a column draws its text cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextStyle {
    Plain,
    Mono,
    /// Every value in a badge.
    Badge,
    /// `Warning` in a badge, everything else plain (event types).
    WarningBadge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Spec {
    pub pick: Pick,
    pub text: TextStyle,
}

/// The widest strings seen so far, by estimate, widest first.
#[derive(Clone, Copy, Default)]
struct Top<'a> {
    entries: [(u32, &'a str); CANDIDATES],
    len: usize,
}

impl<'a> Top<'a> {
    /// The estimate a string must beat to matter.
    #[inline]
    fn floor(&self) -> u32 {
        if self.len == CANDIDATES { self.entries[CANDIDATES - 1].0 } else { 0 }
    }

    fn insert(&mut self, units: u32, text: &'a str) {
        let filled = &self.entries[..self.len];
        if filled.iter().any(|&(seen, other)| seen == units && other == text) {
            return;
        }
        let at = filled.iter().position(|&(seen, _)| units > seen).unwrap_or(self.len);
        if at == CANDIDATES {
            return;
        }
        self.len = (self.len + 1).min(CANDIDATES);
        self.entries.copy_within(at..self.len - 1, at + 1);
        self.entries[at] = (units, text);
    }

    fn iter(&self) -> impl Iterator<Item = (u32, &'a str)> + '_ {
        self.entries[..self.len].iter().copied()
    }
}

/// What [`scan`] learned about one column.
#[derive(Default)]
pub(crate) struct Widest<'a> {
    /// Text drawn as is, in the column's face.
    text: Top<'a>,
    /// Text drawn inside a badge.
    badge: Top<'a>,
    /// The integer with the widest estimate.
    int: Option<(u32, i64)>,
    /// The widest printed float.
    num: Option<(u32, String)>,
    bools: [bool; 2],
    /// The earliest timestamp of an age cell.
    oldest: Option<i64>,
    /// The column is known to reach the cap: its remaining cells are not looked at.
    capped: bool,
    /// The previous text cell, to skip runs of one interned value.
    last: Option<(*const u8, usize)>,
}

impl<'a> Widest<'a> {
    #[inline]
    fn note_text(&mut self, text: &'a str, style: TextStyle, metrics: &Metrics, cap: u32) {
        let here = (text.as_ptr(), text.len());
        if self.last == Some(here) {
            return;
        }
        self.last = Some(here);
        let badge = match style {
            TextStyle::Badge => true,
            TextStyle::WarningBadge => text == "Warning",
            TextStyle::Plain | TextStyle::Mono => false,
        };
        let (advances, top) = match (badge, style) {
            (true, _) => (&metrics.badge, &mut self.badge),
            (false, TextStyle::Mono) => (&metrics.mono, &mut self.text),
            (false, _) => (&metrics.ui, &mut self.text),
        };
        // Cannot beat the candidates even if every byte were the font's widest character.
        if text.len() as u64 * u64::from(advances.widest) <= u64::from(top.floor()) {
            return;
        }
        let units = advances.units(text);
        if units > top.floor() {
            top.insert(units, text);
            self.capped |= units >= cap;
        }
    }

    fn note(&mut self, cell: &'a Cell, style: TextStyle, metrics: &Metrics, cap: u32, buffer: &mut String) {
        match cell {
            Cell::Empty => {}
            Cell::Text(text) => self.note_text(text, style, metrics, cap),
            Cell::Int(n) => {
                let units = metrics.ui.int_units(*n);
                if self.int.is_none_or(|(widest, _)| units > widest) {
                    self.int = Some((units, *n));
                }
            }
            Cell::Num(n) => {
                use std::fmt::Write as _;
                buffer.clear();
                let _ = write!(buffer, "{n}");
                let units = metrics.ui.units(buffer);
                if self.num.as_ref().is_none_or(|(widest, _)| units > *widest) {
                    self.num = Some((units, buffer.clone()));
                }
            }
            Cell::Bool(value) => self.bools[usize::from(*value)] = true,
            Cell::Time(time) => self.note_time(*time),
        }
    }

    fn note_time(&mut self, time: i64) {
        self.oldest = Some(self.oldest.map_or(time, |oldest| oldest.min(time)));
    }
}

/// One pass over `rows`, collecting for each column of `specs` the few values that can decide
/// its width. O(rows × columns) cheap steps; see the module docs for what is skipped.
pub(crate) fn scan<'a>(rows: impl Iterator<Item = &'a Row>, specs: &[Spec], metrics: &Metrics) -> Vec<Widest<'a>> {
    // The widest content that still fits under the cap, with a margin for the estimate's error.
    let cap = ((MAX_WIDTH - metrics.cell_padding).max(0.) * SURELY_CAPPED * UNIT) as u32;
    let mut found: Vec<Widest<'a>> = specs.iter().map(|_| Widest::default()).collect();
    let mut buffer = String::new();
    for row in rows {
        for (spec, widest) in specs.iter().zip(&mut found) {
            if widest.capped {
                continue;
            }
            match spec.pick {
                Pick::Namespace => {
                    if let Some(namespace) = &row.namespace {
                        widest.note_text(namespace, spec.text, metrics, cap);
                    }
                }
                Pick::Name => widest.note_text(&row.name, spec.text, metrics, cap),
                Pick::Created => {
                    if let Some(created) = row.created {
                        widest.note_time(created);
                    }
                }
                Pick::Cell(at) => {
                    if let Some(cell) = row.cells.get(at) {
                        widest.note(cell, spec.text, metrics, cap, &mut buffer);
                    }
                }
            }
        }
    }
    found
}

/// The width for a column: its widest content plus the cell's padding, within
/// [`MIN_WIDTH`]`..=`[`MAX_WIDTH`].
///
/// `header` is the measured width of the header's name. `measure` shapes a string for real;
/// it is called for at most [`CANDIDATES`] strings per kind of content.
pub(crate) fn resolve(
    widest: &Widest<'_>,
    spec: Spec,
    header: f32,
    metrics: &Metrics,
    now: i64,
    measure: &mut dyn FnMut(Face, &str) -> f32,
) -> f32 {
    let limit = MAX_WIDTH - metrics.cell_padding;
    let mut content = header + metrics.sort_reserve;
    if widest.capped {
        return clamp(MAX_WIDTH);
    }

    let face = if spec.text == TextStyle::Mono { Face::Mono } else { Face::Ui };
    content = content.max(top_width(&widest.text, face, limit, measure));
    if widest.badge.len > 0 {
        content = content.max(top_width(&widest.badge, Face::Badge, limit, measure) + metrics.badge_padding);
    }
    for (value, label) in [(false, "False"), (true, "True")] {
        if widest.bools[usize::from(value)] {
            content = content.max(measure(Face::Badge, label) + metrics.badge_padding);
        }
    }
    if let Some((units, n)) = widest.int {
        content = content.max(measure(Face::Ui, &n.to_string())).max(units as f32 / UNIT);
    }
    if let Some((_, text)) = &widest.num {
        content = content.max(measure(Face::Ui, text));
    }
    if let Some(oldest) = widest.oldest {
        // Ages tick, so the column is sized for the widest text an age of this magnitude can
        // become, not for what happens to be shown now: it never has to grow as time passes.
        for sample in age_samples(&metrics.ui, now.saturating_sub(oldest) / YEAR) {
            content = content.max(measure(Face::Ui, &sample));
        }
    }
    clamp(content + metrics.cell_padding + SLACK)
}

/// Texts at least as wide as anything [`kuboid_core::format::format_age`] prints for an age of
/// up to `years` whole years (and of any age below a year).
///
/// An age is its two most significant non-zero units, which need not be adjacent: `123d 45m`
/// is as possible as `123d 23h`, and in a proportional font `m` is wider than `h` and the
/// digits differ too. So each sample is built from the font's widest digit, repeated as often
/// as the unit has digits, and the widest suffix the second unit can have. Such a text may
/// never be printed (`888d 88m`), but nothing printed is wider.
pub(crate) fn age_samples(ui: &Advances, years: i64) -> Vec<String> {
    let digit = ui.widest_of("0123456789");
    let digits = |count: usize| std::iter::repeat_n(digit, count).collect::<String>();
    let (two, three) = (digits(2), digits(3));
    let mut samples = vec![
        format!("{two}m {two}s"),
        format!("{two}h {two}{}", ui.widest_of("ms")),
        format!("{three}d {two}{}", ui.widest_of("hms")),
    ];
    if years > 0 {
        let count = digits(years.to_string().len());
        samples.push(format!("{count}y {three}d"));
        samples.push(format!("{count}y {two}{}", ui.widest_of("hms")));
    }
    samples
}

/// The width of the widest of `top`'s strings: the candidates are measured, and the rest (all
/// estimated narrower than the last candidate) are covered by that candidate's estimate.
fn top_width(top: &Top<'_>, face: Face, limit: f32, measure: &mut dyn FnMut(Face, &str) -> f32) -> f32 {
    let mut width = top.floor() as f32 / UNIT;
    for (units, text) in top.iter() {
        let estimate = units as f32 / UNIT;
        width = width.max(if estimate > limit * SURELY_CAPPED || text.contains('\n') {
            // Past the cap whatever its exact width; and a line break cannot be shaped as a line.
            estimate
        } else {
            measure(face, text)
        });
    }
    width
}

fn clamp(width: f32) -> f32 {
    width.ceil().clamp(MIN_WIDTH, MAX_WIDTH)
}

/// How a newly fitted width replaces the current one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Mode {
    /// Rows came and went: only ever widen, so the columns do not jitter with the data.
    Grow,
    /// The row set changed shape (list completion, filter, columns): the column may also narrow.
    Fit,
}

/// The width of a column that is `current` wide and would fit its content at `fitted`.
pub(crate) fn merged(current: f32, fitted: f32, mode: Mode) -> f32 {
    match mode {
        Mode::Fit if current - fitted >= SHRINK_STEP => fitted,
        Mode::Fit | Mode::Grow => current.max(fitted),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Idle,
    /// Nothing now; ask again after this long.
    Wait(Duration),
    Run(Mode),
}

/// Decides when a requested re-fit runs.
#[derive(Debug, Default)]
pub(crate) struct Pacer {
    pending: Option<Mode>,
    last_run: Option<Instant>,
    /// When the search text has rested long enough for a fit.
    settle: Option<Instant>,
}

impl Pacer {
    pub(crate) fn request(&mut self, mode: Mode) {
        self.pending = self.pending.max(Some(mode));
    }

    /// The search text changed at `now`: columns may widen for the rows it matches as usual,
    /// and are fitted (narrowed too) once it has not changed for [`SEARCH_SETTLE`].
    pub(crate) fn request_after_typing(&mut self, now: Instant) {
        self.request(Mode::Grow);
        self.settle = Some(now + SEARCH_SETTLE);
    }

    /// Forgets every request (there is nothing to fit).
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
        self.settle = None;
    }

    /// How long until [`Pacer::poll`] has something to say although nothing is requested now:
    /// the fit that follows typing.
    pub(crate) fn wake(&self, now: Instant) -> Option<Duration> {
        self.settle.map(|at| at.saturating_duration_since(now))
    }

    /// `Run` hands the request over: the caller must act on it, and ask [`Pacer::wake`] when to
    /// poll again.
    pub(crate) fn poll(&mut self, now: Instant, dragging: bool) -> Step {
        if self.settle.is_some_and(|at| now >= at) {
            self.settle = None;
            self.request(Mode::Fit);
        }
        let Some(mode) = self.pending else { return self.wake(now).map_or(Step::Idle, Step::Wait) };
        if dragging {
            return Step::Wait(DRAG_RETRY);
        }
        if mode == Mode::Grow
            && let Some(last) = self.last_run
            && let Some(wait) = GROW_INTERVAL.checked_sub(now.saturating_duration_since(last))
            && !wait.is_zero()
        {
            return Step::Wait(self.wake(now).map_or(wait, |settle| wait.min(settle)));
        }
        self.pending = None;
        self.last_run = Some(now);
        if mode == Mode::Fit {
            // This fit is the one typing was waiting for.
            self.settle = None;
        }
        Step::Run(mode)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn metrics() -> Metrics {
        Metrics {
            ui: Advances::new(
                |ch| match ch {
                    'i' | 'l' | '.' | ' ' => 3.,
                    'W' | 'M' | 'm' => 11.,
                    _ => 7.,
                },
                14.,
            ),
            mono: Advances::fixed(8.),
            badge: Advances::fixed(6.),
            cell_padding: 12.,
            badge_padding: 12.,
            sort_reserve: 16.,
        }
    }

    /// A measurer that agrees with the estimates, and counts what it was asked.
    fn estimator<'a>(metrics: &'a Metrics, asked: &'a mut Vec<String>) -> impl FnMut(Face, &str) -> f32 + 'a {
        move |face, text| {
            asked.push(text.to_owned());
            metrics.face(face).estimate(text)
        }
    }

    fn row(namespace: &str, name: &str, cells: Vec<Cell>) -> Row {
        Row {
            uid: format!("{namespace}/{name}").into(),
            name: name.into(),
            namespace: Some(namespace.into()),
            created: Some(1_000),
            deleting: false,
            cells: cells.into(),
        }
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    const PLAIN: TextStyle = TextStyle::Plain;

    fn fit(rows: &[Row], spec: Spec, header: f32) -> f32 {
        let metrics = metrics();
        let found = scan(rows.iter(), &[spec], &metrics);
        resolve(&found[0], spec, header, &metrics, 2_000, &mut |face, text| metrics.face(face).estimate(text))
    }

    #[test]
    fn estimates_sum_the_advances() {
        let metrics = metrics();
        assert_eq!(metrics.ui.estimate("Will"), 11. + 3. + 3. + 3.);
        assert_eq!(metrics.mono.estimate("abcd"), 32.);
        // One advance per character, not per byte, for anything outside ASCII.
        assert_eq!(metrics.ui.estimate("aé日"), 7. + 14. + 14.);
        assert_eq!(metrics.ui.estimate(""), 0.);
        for n in [0, 7, 10, 999, -1, -120, i64::MAX, i64::MIN] {
            assert_eq!(metrics.ui.int_units(n), metrics.ui.units(&n.to_string()), "{n}");
        }
    }

    #[test]
    fn a_column_fits_its_widest_cell() {
        let rows = [
            row("a", "api", vec![text("Running")]),
            row("a", "worker-with-a-longer-name", vec![text("ContainerCreating")]),
            row("a", "db", vec![text("Pending")]),
        ];
        // Mono name: 25 characters of 8 px, plus padding and slack.
        let name = Spec { pick: Pick::Name, text: TextStyle::Mono };
        assert_eq!(fit(&rows, name, 28.), 25. * 8. + 12. + 1.);
        // Badge: 17 characters of 6 px plus the badge's own padding.
        let status = Spec { pick: Pick::Cell(0), text: TextStyle::Badge };
        assert_eq!(fit(&rows, status, 40.), 17. * 6. + 12. + 12. + 1.);
        // Missing cells are simply not there.
        assert_eq!(fit(&rows, Spec { pick: Pick::Cell(7), text: PLAIN }, 100.), 100. + 16. + 12. + 1.);
    }

    #[test]
    fn the_header_and_its_sort_arrow_always_fit() {
        let rows = [row("a", "x", vec![text("1/1")])];
        let spec = Spec { pick: Pick::Cell(0), text: PLAIN };
        assert_eq!(fit(&rows, spec, 90.), 90. + 16. + 12. + 1.);
        assert_eq!(fit(&[], spec, 90.), 90. + 16. + 12. + 1.);
    }

    #[test]
    fn widths_stay_between_the_minimum_and_the_cap() {
        let long = "x".repeat(4_000);
        let rows = [row("a", "x", vec![text("1"), text(&long), text("line one\nline two")])];
        assert_eq!(fit(&rows, Spec { pick: Pick::Cell(0), text: PLAIN }, 4.), MIN_WIDTH);
        assert_eq!(fit(&rows, Spec { pick: Pick::Cell(1), text: PLAIN }, 4.), MAX_WIDTH);
        // A header alone cannot exceed the cap either.
        assert_eq!(fit(&rows, Spec { pick: Pick::Cell(0), text: PLAIN }, 900.), MAX_WIDTH);
        // Text with a line break is estimated, never handed to the shaper.
        let metrics = metrics();
        let spec = Spec { pick: Pick::Cell(2), text: PLAIN };
        let found = scan(rows.iter(), &[spec], &metrics);
        let mut asked = Vec::new();
        let width = resolve(&found[0], spec, 4., &metrics, 0, &mut estimator(&metrics, &mut asked));
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(width, (metrics.ui.estimate("line one\nline two") + 13.).ceil());
    }

    #[test]
    fn a_capped_column_stops_looking_and_measures_nothing() {
        let long = "x".repeat(200);
        let mut rows = vec![row("a", "x", vec![text(&long)])];
        rows.extend((0..100).map(|n| row("a", "x", vec![text(&format!("{n}{long}"))])));
        let metrics = metrics();
        let spec = Spec { pick: Pick::Cell(0), text: PLAIN };
        let found = scan(rows.iter(), &[spec], &metrics);
        assert!(found[0].capped);
        assert_eq!(found[0].text.len, 1, "nothing after the first capping cell is considered");
        let mut asked = Vec::new();
        assert_eq!(resolve(&found[0], spec, 4., &metrics, 0, &mut estimator(&metrics, &mut asked)), MAX_WIDTH);
        assert!(asked.is_empty());
    }

    #[test]
    fn only_a_few_candidates_are_measured_whatever_the_row_count() {
        let rows: Vec<Row> =
            (0..5_000).map(|n| row("ns", &format!("pod-{n:05}-{}", "w".repeat(n % 17)), vec![])).collect();
        let metrics = metrics();
        let spec = Spec { pick: Pick::Name, text: TextStyle::Mono };
        let found = scan(rows.iter(), &[spec], &metrics);
        let mut asked = Vec::new();
        let width = resolve(&found[0], spec, 30., &metrics, 0, &mut estimator(&metrics, &mut asked));
        assert_eq!(asked.len(), CANDIDATES);
        assert_eq!(width, (10. + 16.) * 8. + 13.);
    }

    /// The estimate ranks by summed advances; the shaper may disagree slightly (kerning). The
    /// strings that were not measured are covered by the last candidate's estimate.
    #[test]
    fn unmeasured_strings_are_covered_by_the_last_candidates_estimate() {
        let names = ["aaaaaaaaaa", "bbbbbbbbbb", "cccccccccc", "dddddddddd", "eeeeeeeeee"];
        let rows: Vec<Row> = names.iter().map(|name| row("ns", name, vec![])).collect();
        let metrics = metrics();
        let spec = Spec { pick: Pick::Name, text: TextStyle::Mono };
        let found = scan(rows.iter(), &[spec], &metrics);
        // A shaper that draws everything it is asked about 10% narrower than estimated.
        let width =
            resolve(&found[0], spec, 0., &metrics, 0, &mut |face, text| metrics.face(face).estimate(text) * 0.9);
        assert_eq!(width, 80. + 13.);
    }

    #[test]
    fn duplicates_do_not_use_up_the_candidates() {
        let mut rows: Vec<Row> = (0..50).map(|_| row("ns", "x", vec![text("Running")])).collect();
        rows.push(row("ns", "x", vec![text("Init")]));
        rows.push(row("ns", "x", vec![text("Pending")]));
        let metrics = metrics();
        let found = scan(rows.iter(), &[Spec { pick: Pick::Cell(0), text: TextStyle::Badge }], &metrics);
        let mut seen: Vec<&str> = found[0].badge.iter().map(|(_, text)| text).collect();
        seen.sort_unstable();
        assert_eq!(seen, ["Init", "Pending", "Running"]);
    }

    #[test]
    fn interned_namespaces_are_looked_at_once_per_run() {
        let namespace: Arc<str> = "kube-system".into();
        let rows: Vec<Row> =
            (0..100).map(|n| Row { namespace: Some(namespace.clone()), ..row("", &n.to_string(), vec![]) }).collect();
        let spec = Spec { pick: Pick::Namespace, text: PLAIN };
        assert_eq!(fit(&rows, spec, 0.), metrics().ui.estimate("kube-system") + 13.);
    }

    #[test]
    fn typed_cells_are_sized_as_they_are_drawn() {
        let metrics = metrics();
        let fit = |cells: Vec<Cell>, style, now| {
            let rows: Vec<Row> = cells.into_iter().map(|cell| row("ns", "x", vec![cell])).collect();
            let spec = Spec { pick: Pick::Cell(0), text: style };
            let found = scan(rows.iter(), &[spec], &metrics);
            resolve(&found[0], spec, 0., &metrics, now, &mut |face, text| metrics.face(face).estimate(text))
        };
        // Integers and floats as printed.
        assert_eq!(fit(vec![Cell::Int(7), Cell::Int(-12_345_678), Cell::Int(99)], PLAIN, 0), 9. * 7. + 13.);
        assert_eq!(fit(vec![Cell::Num(0.5), Cell::Num(1234.25)], PLAIN, 0), 6. * 7. + 3. + 13.);
        // Booleans are badges.
        assert_eq!(fit(vec![Cell::Bool(true)], PLAIN, 0), MIN_WIDTH.max(4. * 6. + 12. + 13.));
        assert_eq!(fit(vec![Cell::Bool(true), Cell::Bool(false)], PLAIN, 0), 5. * 6. + 12. + 13.);
        // Only `Warning` is a badge among event types.
        let events = fit(vec![text("Normal"), text("Warning")], TextStyle::WarningBadge, 0);
        assert_eq!(events, (7.0f32 * 6. + 12. + 13.).max(metrics.ui.estimate("Normal") + 13.));
        // An age column has room for whatever its ages tick to, and for the years of its oldest.
        // (In this metric `m` is the widest suffix and every digit is as wide as another.)
        let day = 86_400;
        let young = fit(vec![Cell::Time(100)], PLAIN, 160);
        assert_eq!(young, metrics.ui.estimate("364d 59m") + 13.);
        assert_eq!(fit(vec![Cell::Time(100), Cell::Time(90)], PLAIN, 100 + 300 * day), young);
        // Twelve years print no wider than 364 days and 59 minutes; twelve hundred do.
        assert_eq!(fit(vec![Cell::Time(100), Cell::Time(50)], PLAIN, 50 + 12 * 365 * day), young);
        let old = fit(vec![Cell::Time(100), Cell::Time(50)], PLAIN, 50 + 1_200 * 365 * day);
        assert_eq!(old, metrics.ui.estimate("1200y 364d") + 13.);
        // The fallback age column (`metadata.creationTimestamp`) is sized the same way.
        let rows = [row("ns", "x", vec![])];
        let spec = Spec { pick: Pick::Created, text: PLAIN };
        let found = scan(rows.iter(), &[spec], &metrics);
        assert_eq!(resolve(&found[0], spec, 0., &metrics, 2_000, &mut |f, t| metrics.face(f).estimate(t)), young);
    }

    /// The regression: the age column was sized from "59m 59s", "23h 59m" and "364d 23h", but
    /// an age prints its two most significant non-zero units, which need not be adjacent
    /// ("123d 45m"), and in a proportional font `m` is wider than `h` and some digits wider
    /// than others. Such ages were cut off at the cell's edge.
    #[test]
    fn every_age_fits_its_column() {
        use kuboid_core::format::format_duration;
        // Proportional: `m` wider than `h`, `8` and `0` wider than the other digits.
        let ui = Advances::new(
            |ch| match ch {
                'm' => 11.,
                'h' | 'd' | 'y' => 7.,
                's' => 6.,
                '8' | '0' => 8.5,
                '1' => 5.,
                ' ' => 3.,
                _ => 7.,
            },
            14.,
        );
        let metrics = Metrics { ui, ..metrics() };
        let (minute, hour, day, year) = (60, 3_600, 86_400, 365 * 86_400);
        let width_for = |oldest_age: i64| {
            let now = 2_000_000_000;
            let rows = [row("ns", "x", vec![Cell::Time(now - oldest_age)])];
            let spec = Spec { pick: Pick::Cell(0), text: PLAIN };
            let found = scan(rows.iter(), &[spec], &metrics);
            resolve(&found[0], spec, 0., &metrics, now, &mut |face, text| metrics.face(face).estimate(text))
        };
        let mut checked = 0;
        for years in [0, 1, 8, 10, 88] {
            let width = width_for(years * year + 364 * day);
            let content = width - metrics.cell_padding;
            for days in [0, 1, 8, 88, 100, 123, 288, 364] {
                for hours in [0, 8, 10, 20, 23] {
                    for minutes in [0, 8, 45, 58, 59] {
                        for seconds in [0, 8, 58, 59] {
                            for with_years in [0, years] {
                                let age = with_years * year + days * day + hours * hour + minutes * minute + seconds;
                                let text = format_duration(age);
                                let needed = metrics.ui.estimate(&text);
                                assert!(needed <= content, "{text:?} needs {needed} px of {content}");
                                checked += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 5_000);
        // The case of the report: 123 days and 45 minutes, in a column of young objects.
        assert!(metrics.ui.estimate("123d 45m") > metrics.ui.estimate("364d 23h"));
        assert!(metrics.ui.estimate("123d 45m") <= width_for(60) - metrics.cell_padding);
    }

    #[test]
    fn overflow_is_judged_against_the_content_box() {
        let metrics = metrics();
        assert!(!metrics.overflows(Face::Mono, "abcdefghij", 92.));
        assert!(metrics.overflows(Face::Mono, "abcdefghij", 91.));
    }

    #[test]
    fn churn_only_widens_and_a_fit_may_shrink() {
        assert_eq!(merged(200., 180., Mode::Grow), 200.);
        assert_eq!(merged(200., 230., Mode::Grow), 230.);
        assert_eq!(merged(200., 180., Mode::Fit), 180.);
        assert_eq!(merged(200., 230., Mode::Fit), 230.);
        // Not for a pixel or two.
        assert_eq!(merged(200., 199., Mode::Fit), 200.);
        assert_eq!(merged(200., 200. - SHRINK_STEP, Mode::Fit), 200. - SHRINK_STEP);
    }

    #[test]
    fn the_pacer_fits_at_once_debounces_growth_and_waits_out_a_drag() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut pacer = Pacer::default();
        assert_eq!(pacer.poll(at(0), false), Step::Idle);

        // The first request runs at once, whatever it is.
        pacer.request(Mode::Grow);
        assert_eq!(pacer.poll(at(0), false), Step::Run(Mode::Grow));
        assert_eq!(pacer.poll(at(1), false), Step::Idle);

        // Churn right after is held back until the interval has passed, and stays pending.
        pacer.request(Mode::Grow);
        assert_eq!(pacer.poll(at(100), false), Step::Wait(GROW_INTERVAL - Duration::from_millis(100)));
        pacer.request(Mode::Grow);
        assert_eq!(pacer.poll(at(399), false), Step::Wait(Duration::from_millis(1)));
        assert_eq!(pacer.poll(at(400), false), Step::Run(Mode::Grow));

        // A fit is never delayed, and absorbs a pending grow.
        pacer.request(Mode::Grow);
        pacer.request(Mode::Fit);
        pacer.request(Mode::Grow);
        assert_eq!(pacer.poll(at(410), false), Step::Run(Mode::Fit));
        assert_eq!(pacer.poll(at(411), false), Step::Idle);

        // Nothing moves while the user drags; the request survives the drag.
        pacer.request(Mode::Fit);
        assert_eq!(pacer.poll(at(420), true), Step::Wait(DRAG_RETRY));
        assert_eq!(pacer.poll(at(900), true), Step::Wait(DRAG_RETRY));
        assert_eq!(pacer.poll(at(901), false), Step::Run(Mode::Fit));

        pacer.request(Mode::Grow);
        pacer.cancel();
        assert_eq!(pacer.poll(at(5_000), false), Step::Idle);
    }

    /// The regression: every keystroke in the search box ran an exact fit, so the columns of a
    /// large table narrowed and widened under the pointer at typing speed.
    #[test]
    fn typing_only_widens_until_the_search_rests() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let ms = Duration::from_millis;
        let mut pacer = Pacer::default();
        pacer.request(Mode::Fit);
        assert_eq!(pacer.poll(at(0), false), Step::Run(Mode::Fit));

        // Ten keystrokes, 80 ms apart: never a fit, growth at most every GROW_INTERVAL, and
        // always a time to come back at.
        let mut runs = Vec::new();
        for key in 0..10 {
            let now = at(1_000 + key * 80);
            pacer.request_after_typing(now);
            match pacer.poll(now, false) {
                Step::Run(mode) => {
                    runs.push(mode);
                    assert_eq!(pacer.wake(now), Some(SEARCH_SETTLE), "the caller is told when to return");
                }
                Step::Wait(wait) => assert!(wait <= SEARCH_SETTLE && !wait.is_zero(), "{wait:?}"),
                Step::Idle => panic!("typing must leave something pending"),
            }
        }
        assert_eq!(runs, [Mode::Grow, Mode::Grow], "at 1000 ms and 1400 ms");
        // The last key was at 1720 ms: the pending growth runs when its interval allows, and the
        // one fit follows 300 ms after the last key.
        assert_eq!(pacer.poll(at(1_800), false), Step::Run(Mode::Grow));
        assert_eq!(pacer.poll(at(1_900), false), Step::Wait(ms(120)));
        assert_eq!(pacer.poll(at(2_020), false), Step::Run(Mode::Fit));
        assert_eq!((pacer.poll(at(2_021), false), pacer.wake(at(2_021))), (Step::Idle, None));

        // A fit for another reason (namespaces, columns) in the meantime is that fit.
        pacer.request_after_typing(at(3_000));
        pacer.request(Mode::Fit);
        assert_eq!(pacer.poll(at(3_010), false), Step::Run(Mode::Fit));
        assert_eq!((pacer.poll(at(3_400), false), pacer.wake(at(3_400))), (Step::Idle, None));

        // A drag holds the fit back like any other.
        pacer.request_after_typing(at(4_000));
        assert_eq!(pacer.poll(at(4_000), false), Step::Run(Mode::Grow));
        assert_eq!(pacer.poll(at(4_300), true), Step::Wait(DRAG_RETRY));
        assert_eq!(pacer.poll(at(4_450), false), Step::Run(Mode::Fit));
    }

    /// Timing on the large demo cluster: 20,400 pods, the pod table's default columns.
    /// `cargo test -p kuboid --release column_sizing -- --nocapture` prints the numbers.
    #[test]
    fn sizing_20k_pods_is_cheap() {
        use kuboid_core::mock::MockProvider;
        use kuboid_core::model::{TableModel, ViewSpec};
        use kuboid_core::provider::{ClusterProvider as _, ConnectRequest};
        use kuboid_core::session::Session;
        use kuboid_core::types::{ColumnKind, Scope, TableQuery, TypeKey};

        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("rt");
        let model = runtime.block_on(async {
            let provider = MockProvider::new(tokio::runtime::Handle::current());
            let entries = provider.list().await.expect("list");
            let entry = entries.iter().find(|entry| &*entry.id == "demo-large").expect("demo-large");
            let connection = provider.connect(entry, &ConnectRequest::default()).await.expect("connect");
            let session = Session::connect(connection, tokio::runtime::Handle::current()).await.expect("session");
            let types = session.discover().await.expect("discover");
            let pods = types.iter().find(|ty| ty.key == TypeKey::new("", "v1", "pods")).expect("pods");
            let mut watch = session.watch_table(pods, Scope::All, TableQuery::default());
            let mut model = TableModel::new();
            while !(model.has_loaded() && !model.is_loading()) {
                let batch = tokio::time::timeout(Duration::from_secs(120), watch.next_batch()).await;
                model.apply(batch.expect("listing in time").expect("watch open"));
            }
            session.close().await;
            model
        });
        assert!(model.len() >= 20_000, "{}", model.len());

        // The pod table as shown: namespace, then every server column (wide mode).
        let mut specs = vec![Spec { pick: Pick::Namespace, text: PLAIN }];
        let mut headers = vec!["Namespace".to_owned()];
        for (at, def) in model.columns().iter().enumerate() {
            let style = match (&*def.name, def.kind) {
                ("Name", _) => TextStyle::Mono,
                ("Status", ColumnKind::Text) => TextStyle::Badge,
                _ => PLAIN,
            };
            specs.push(Spec { pick: Pick::Cell(at), text: style });
            headers.push(def.name.to_string());
        }
        let metrics = metrics();
        let view = model.compute_view(&ViewSpec::default());
        let rows = model.rows();
        let now = 1_900_000_000;

        let mut best = (Duration::MAX, Duration::MAX);
        let mut widths = Vec::new();
        let mut measured = 0;
        for _ in 0..20 {
            let started = Instant::now();
            let found = scan(view.iter().map(|&at| &rows[at as usize]), &specs, &metrics);
            let scanned = started.elapsed();
            measured = 0;
            let mut measure = |face: Face, text: &str| {
                measured += 1;
                metrics.face(face).estimate(text)
            };
            widths = found
                .iter()
                .zip(&specs)
                .zip(&headers)
                .map(|((widest, spec), header)| {
                    resolve(widest, *spec, metrics.ui.estimate(header), &metrics, now, &mut measure)
                })
                .collect();
            let total = started.elapsed();
            best = (best.0.min(scanned), best.1.min(total));
        }
        eprintln!(
            "column sizing, {} pods x {} columns: scan {:.3} ms, scan + resolve {:.3} ms, {measured} strings measured",
            view.len(),
            specs.len(),
            best.0.as_secs_f64() * 1e3,
            best.1.as_secs_f64() * 1e3,
        );
        for (header, width) in headers.iter().zip(&widths) {
            eprintln!("  {header:<16} {width:>5} px");
        }
        assert!(widths.iter().all(|width| (MIN_WIDTH..=MAX_WIDTH).contains(width)));
        assert!(measured <= specs.len() * (CANDIDATES + 4), "{measured} strings measured");
        // Generous even for an unoptimised build; a release build takes about a millisecond.
        assert!(best.1 < Duration::from_millis(250), "{best:?}");
    }
}
