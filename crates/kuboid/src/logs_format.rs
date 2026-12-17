// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! Presentation logic of the Logs tab that needs no GPUI: what a row, a container chip, a
//! timestamp and the status line say, and how a click on a container changes the selection.
//! Everything here is a function of engine data only, so it is tested without a window.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use kuboid_core::dashboard::Tone;
use kuboid_core::logs::{
    ContainerKind, ContainerSelection, ContainerStatus, EndReason, Level, LineFormat, LogProblem, LogSnapshot,
    ParsedLine, PodStatus, RowKind, StreamState, TimestampStyle, format_timestamp, parse_line, write_timestamp,
};

use crate::components::group_digits;

/// Most bytes of one line that go into its row. A row is shaped as text on every frame it is
/// visible, so this bounds the cost of a frame whatever the lines are (they can be 64 KiB);
/// the detail panel shows the whole line.
pub(super) const MAX_ROW_BYTES: usize = 2048;
/// Visual lines a row gets with Wrap on (rows are of uniform height; see the view).
pub(super) const WRAP_LINES: usize = 3;
/// How far the detail panel looks around a row for the other lines of its record.
const RECORD_SCAN: usize = 4096;
const RECORD_MAX_LINES: usize = 2000;
const RECORD_MAX_BYTES: usize = 1024 * 1024;

const NANOS: i64 = 1_000_000_000;

// ----- timestamps -----

/// How the timestamp column shows a line's time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum TimeMode {
    Off,
    /// `01:02:03.123` on the system's clock.
    #[default]
    Local,
    Utc,
    /// How long ago the line was written (`42s`, `3m07s`).
    Relative,
}

impl TimeMode {
    pub(super) const ALL: [TimeMode; 4] = [TimeMode::Local, TimeMode::Utc, TimeMode::Relative, TimeMode::Off];

    pub(super) fn label(self) -> &'static str {
        match self {
            TimeMode::Off => "No timestamps",
            TimeMode::Local => "Local time",
            TimeMode::Utc => "UTC",
            TimeMode::Relative => "Age",
        }
    }

    /// What the toolbar button says.
    pub(super) fn short(self) -> &'static str {
        match self {
            TimeMode::Off => "Time: off",
            TimeMode::Local => "Time: local",
            TimeMode::Utc => "Time: UTC",
            TimeMode::Relative => "Time: age",
        }
    }

    pub(super) fn next(self) -> TimeMode {
        let at = Self::ALL.iter().position(|mode| *mode == self).unwrap_or(0);
        Self::ALL[(at + 1) % Self::ALL.len()]
    }
}

/// Appends the timestamp column of a row: always the same number of characters for a mode,
/// so a monospace column lines up without measuring anything.
pub(super) fn write_time(out: &mut String, timestamp: i64, mode: TimeMode, local_offset_secs: i32, now: i64) {
    match mode {
        TimeMode::Off => {}
        TimeMode::Local => write_timestamp(out, timestamp, TimestampStyle::Time { utc_offset_secs: local_offset_secs }),
        TimeMode::Utc => write_timestamp(out, timestamp, TimestampStyle::Time { utc_offset_secs: 0 }),
        TimeMode::Relative => {
            let age = relative_age(now.saturating_sub(timestamp));
            for _ in age.len()..7 {
                out.push(' ');
            }
            out.push_str(&age);
        }
    }
}

/// `42s`, `3m07s`, `2h05m`, `12d03h`; a line from the future (clock skew) is `0s`.
pub(super) fn relative_age(nanos: i64) -> String {
    let secs = (nanos / NANOS).max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        3600..86_400 => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
        _ => format!("{}d{:02}h", secs / 86_400, secs / 3600 % 24),
    }
}

/// The full local date and time of a line, for the detail panel.
pub(super) fn full_time(timestamp: i64, local_offset_secs: i32) -> String {
    format_timestamp(timestamp, TimestampStyle::DateTime { utc_offset_secs: local_offset_secs })
}

// ----- levels -----

pub(super) fn level_tone(level: Level) -> Tone {
    match level {
        Level::Fatal | Level::Error => Tone::Bad,
        Level::Warn => Tone::Warn,
        Level::Info => Tone::Info,
        Level::Debug | Level::Trace | Level::Unknown => Tone::Neutral,
    }
}

/// The level column: five characters, blank when the level is not known.
pub(super) fn level_label(level: Level) -> &'static str {
    match level {
        Level::Unknown => "     ",
        Level::Trace => "TRACE",
        Level::Debug => "DEBUG",
        Level::Info => "INFO ",
        Level::Warn => "WARN ",
        Level::Error => "ERROR",
        Level::Fatal => "FATAL",
    }
}

/// The choices of the level filter, least severe first.
pub(super) const LEVEL_CHOICES: [(Option<Level>, &str); 5] = [
    (None, "All levels"),
    (Some(Level::Debug), "Debug and above"),
    (Some(Level::Info), "Info and above"),
    (Some(Level::Warn), "Warnings and errors"),
    (Some(Level::Error), "Errors only"),
];

/// What the level filter's button says.
pub(super) fn level_filter_label(min: Option<Level>) -> String {
    match min {
        None => "Level: all".to_owned(),
        Some(level) => format!("Level: {}+", level.label()),
    }
}

// ----- how much history -----

/// Lines of history fetched per container before following.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Tail {
    Lines(u32),
    /// The whole log of each container.
    All,
}

impl Default for Tail {
    fn default() -> Self {
        Tail::Lines(1000)
    }
}

impl Tail {
    pub(super) const CHOICES: [Tail; 4] = [Tail::Lines(100), Tail::Lines(1000), Tail::Lines(10_000), Tail::All];

    pub(super) fn lines(self) -> Option<u32> {
        match self {
            Tail::Lines(lines) => Some(lines),
            Tail::All => None,
        }
    }

    pub(super) fn label(self) -> String {
        match self {
            Tail::Lines(lines) => format!("Last {} lines", group_digits(lines as usize)),
            Tail::All => "Whole log".to_owned(),
        }
    }

    pub(super) fn short(self) -> String {
        match self {
            Tail::Lines(lines) if lines >= 1000 && lines.is_multiple_of(1000) => format!("Tail: {}k", lines / 1000),
            Tail::Lines(lines) => format!("Tail: {lines}"),
            Tail::All => "Tail: all".to_owned(),
        }
    }
}

// ----- numbers -----

/// `0/s`, `0.2/s`, `20/s`, `2.0k/s`.
pub(super) fn format_rate(lines_per_second: f32) -> String {
    match lines_per_second {
        rate if rate.is_nan() || rate < 0.05 => "0/s".to_owned(),
        rate if rate < 10. => format!("{rate:.1}/s"),
        rate if rate < 1000. => format!("{rate:.0}/s"),
        rate => format!("{:.1}k/s", rate / 1000.),
    }
}

pub(super) fn format_bytes(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.0} KiB", bytes as f64 / 1024.),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.),
    }
}

// ----- containers -----

/// Hue, in degrees, of the colour a container's tag and dot are drawn in. Successive
/// containers are a golden angle apart, so any number of them stay as far apart as they can;
/// the index is the container's position in the pod, which does not change.
pub(super) fn container_hue(index: usize) -> f32 {
    (205. + index as f32 * 137.508) % 360.
}

/// `name` padded or cut to exactly `width` characters, for the container column.
pub(super) fn container_tag(name: &str, width: usize) -> String {
    let count = name.chars().count();
    if count <= width {
        let mut tag = String::with_capacity(width);
        tag.push_str(name);
        (count..width).for_each(|_| tag.push(' '));
        tag
    } else {
        let mut tag: String = name.chars().take(width.saturating_sub(1)).collect();
        tag.push('…');
        tag
    }
}

/// Widest container column, in characters.
pub(super) const MAX_TAG_CHARS: usize = 18;

/// What a container's chip shows next to its name.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ChipState {
    /// A rate while streaming, otherwise a word or two; empty when there is nothing to say.
    pub status: String,
    pub tone: Tone,
    /// `init` or `debug` for containers that are not regular ones.
    pub badge: Option<&'static str>,
}

pub(super) fn chip_state(container: &ContainerStatus) -> ChipState {
    let (status, tone) = match &container.stream {
        StreamState::Idle => (String::new(), Tone::Neutral),
        StreamState::Waiting { reason } if reason.is_empty() => ("waiting".to_owned(), Tone::Warn),
        StreamState::Waiting { reason } => (reason.to_string(), Tone::Warn),
        StreamState::Connecting => ("connecting".to_owned(), Tone::Neutral),
        StreamState::Streaming => (format_rate(container.lines_per_second), Tone::Good),
        StreamState::Reconnecting { .. } => ("reconnecting".to_owned(), Tone::Warn),
        StreamState::Ended(EndReason::Terminated { exit_code, .. }) => {
            (format!("exited {exit_code}"), if *exit_code == 0 { Tone::Neutral } else { Tone::Bad })
        }
        StreamState::Ended(EndReason::Complete) => ("complete".to_owned(), Tone::Neutral),
        StreamState::Ended(EndReason::PodDeleted) => ("pod deleted".to_owned(), Tone::Neutral),
        StreamState::Unavailable { problem, .. } => match problem {
            LogProblem::Forbidden => ("forbidden".to_owned(), Tone::Bad),
            LogProblem::Unauthorized => ("unauthorized".to_owned(), Tone::Bad),
            LogProblem::NoPreviousInstance => ("no previous".to_owned(), Tone::Neutral),
            LogProblem::PodNotFound => ("pod gone".to_owned(), Tone::Neutral),
            LogProblem::ContainerNotFound => ("not found".to_owned(), Tone::Bad),
            LogProblem::Other => ("error".to_owned(), Tone::Bad),
        },
    };
    let badge = match container.info.kind {
        ContainerKind::Regular => None,
        ContainerKind::Init => Some("init"),
        ContainerKind::Ephemeral => Some("debug"),
    };
    ChipState { status, tone, badge }
}

/// The chip's tooltip, one line per fact. Built when the tooltip is shown, not per frame.
pub(super) fn chip_tooltip(container: &ContainerStatus) -> Vec<String> {
    let mut tooltip = vec![container.stream.describe()];
    tooltip.push(format!(
        "{} lines received, {} held ({})",
        group_digits(container.lines_received as usize),
        group_digits(container.lines_held),
        format_bytes(container.bytes_held)
    ));
    if container.info.restart_count > 0 {
        tooltip.push(format!("Restarted {} times", container.info.restart_count));
    }
    if container.lines_skipped > 0 {
        tooltip.push(format!("{} lines skipped (too fast to show)", group_digits(container.lines_skipped as usize)));
    }
    if container.lines_truncated > 0 {
        tooltip.push(format!("{} lines cut at 64 KiB", group_digits(container.lines_truncated as usize)));
    }
    if container.reconnects > 0 {
        tooltip.push(format!("Reconnected {} times", container.reconnects));
    }
    tooltip.push("Click to show or hide · alt-click to show only this one".to_owned());
    tooltip
}

/// What to say inline about a selected container whose log is not simply being read; `None`
/// when its chip says enough (streaming, connecting, finished normally).
pub(super) fn container_notice(container: &ContainerStatus) -> Option<(Tone, String)> {
    if !container.selected {
        return None;
    }
    let tone = match &container.stream {
        StreamState::Waiting { .. } | StreamState::Reconnecting { .. } => Tone::Warn,
        StreamState::Ended(EndReason::Terminated { exit_code, .. }) if *exit_code != 0 => Tone::Bad,
        StreamState::Ended(EndReason::PodDeleted) => Tone::Neutral,
        StreamState::Unavailable { problem: LogProblem::NoPreviousInstance | LogProblem::PodNotFound, .. } => {
            Tone::Neutral
        }
        StreamState::Unavailable { .. } => Tone::Bad,
        _ => return None,
    };
    Some((tone, format!("{}: {}", container.info.name, container.stream.describe())))
}

/// Why the tab cannot show a list at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Blocker {
    LoadingPod,
    PodFailed(String),
    PodGone,
    NoContainers,
    NothingSelected,
    /// RBAC does not allow `get` on `pods/log`: nothing will ever arrive, and nothing is
    /// retried.
    Forbidden,
}

pub(super) fn blocker(pod: &PodStatus, containers: &[ContainerStatus], total_lines: usize) -> Option<Blocker> {
    if containers.is_empty() {
        return Some(match pod {
            PodStatus::Loading => Blocker::LoadingPod,
            PodStatus::Failed(error) => Blocker::PodFailed(error.message.clone()),
            PodStatus::Deleted => Blocker::PodGone,
            PodStatus::Present => Blocker::NoContainers,
        });
    }
    let mut selected = containers.iter().filter(|container| container.selected).peekable();
    if selected.peek().is_none() {
        return Some(Blocker::NothingSelected);
    }
    let forbidden = |container: &ContainerStatus| {
        matches!(container.stream, StreamState::Unavailable { problem: LogProblem::Forbidden, .. })
    };
    (total_lines == 0 && selected.all(forbidden)).then_some(Blocker::Forbidden)
}

/// Why a list that could show lines has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Empty {
    /// Lines are held but none passes the filter.
    Filtered,
    /// A selected container is being read or is about to be.
    Waiting,
    /// Nothing is being read and nothing was.
    Nothing,
}

pub(super) fn empty_reason(total_lines: usize, filter_active: bool, containers: &[ContainerStatus]) -> Empty {
    if total_lines > 0 && filter_active {
        return Empty::Filtered;
    }
    let expecting = |container: &ContainerStatus| {
        container.selected && (container.stream.is_live() || matches!(container.stream, StreamState::Idle))
    };
    if containers.iter().any(expecting) { Empty::Waiting } else { Empty::Nothing }
}

/// The selection after a click on one container's chip. A selection that names every
/// container is `All` again, so containers that appear later are included.
pub(super) fn toggle_container(current: &ContainerSelection, all: &[Arc<str>], name: &str) -> ContainerSelection {
    let names: Vec<Arc<str>> = all.iter().filter(|n| current.includes(n) != (&***n == name)).cloned().collect();
    if names.len() == all.len() { ContainerSelection::All } else { ContainerSelection::Only(names) }
}

/// The selection after an alt-click: only that container, or everything again when it
/// already was the only one.
pub(super) fn solo_container(current: &ContainerSelection, all: &[Arc<str>], name: &str) -> ContainerSelection {
    let alone = all.iter().filter(|n| current.includes(n)).map(|n| &**n).eq([name]);
    match all.iter().find(|n| &***n == name) {
        Some(found) if !alone => ContainerSelection::Only(vec![found.clone()]),
        _ => ContainerSelection::All,
    }
}

pub(super) fn selected_count(selection: &ContainerSelection, all: &[Arc<str>]) -> usize {
    all.iter().filter(|name| selection.includes(name)).count()
}

// ----- rows -----

/// A part of a row's text that is drawn differently from plain message text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpanKind {
    /// `key=` of a structured field.
    Key,
    Value,
    /// The first line of an error or stack trace.
    Error,
}

/// The text of one row and what to draw differently in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct RowText {
    pub text: String,
    /// In text order, not overlapping.
    pub spans: Vec<(Range<usize>, SpanKind)>,
    /// The line was longer than a row shows.
    pub clipped: bool,
}

/// `text` cut to at most `max` bytes on a character boundary, and whether it was cut.
pub(super) fn clip(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let end = (0..=max).rev().find(|at| text.is_char_boundary(*at)).unwrap_or(0);
    (&text[..end], true)
}

/// Text that stays on one visual line: tabs become spaces and line breaks a mark.
fn one_line(text: &str) -> Cow<'_, str> {
    if !text.contains(['\t', '\n', '\r']) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\n' => out.push_str(" ⏎ "),
            '\r' => {}
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// A field value as `ParsedLine::compact` writes it: quoted when it would otherwise read as
/// several words.
fn quoted(value: &str) -> Cow<'_, str> {
    let nested = value.starts_with(['{', '[']);
    if value.is_empty() || (!nested && value.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '='))) {
        Cow::Owned(serde_json::Value::from(value).to_string())
    } else {
        Cow::Borrowed(value)
    }
}

/// What a row shows for a line. A JSON line in pretty mode becomes its message followed by
/// the remaining fields as `key=value`; every other line is shown as it is. At most
/// `max_bytes` of text are produced, however long the line.
pub(super) fn row_text(text: &str, json: bool, pretty: bool, max_bytes: usize) -> RowText {
    if pretty && json {
        let parsed = parse_line(text);
        if parsed.format == LineFormat::Json {
            return structured(&parsed, max_bytes);
        }
    }
    let (cut, clipped) = clip(text, max_bytes);
    RowText { text: one_line(cut).into_owned(), spans: Vec::new(), clipped }
}

fn structured(parsed: &ParsedLine<'_>, max_bytes: usize) -> RowText {
    let mut row = RowText::default();
    // Appends a piece; false once the row is full.
    let push = |row: &mut RowText, piece: &str, kind: Option<SpanKind>| -> bool {
        let piece = one_line(piece);
        let (cut, clipped) = clip(&piece, max_bytes.saturating_sub(row.text.len()));
        let start = row.text.len();
        row.text.push_str(cut);
        if let Some(kind) = kind
            && !cut.is_empty()
        {
            row.spans.push((start..row.text.len(), kind));
        }
        row.clipped |= clipped;
        !clipped
    };
    let pair = |row: &mut RowText, key: &str, value: &str, kind: SpanKind| -> bool {
        (row.text.is_empty() || push(row, "  ", None))
            && push(row, key, Some(SpanKind::Key))
            && push(row, "=", Some(SpanKind::Key))
            && push(row, value, Some(kind))
    };
    let mut room = push(&mut row, &parsed.message, None);
    if let Some(logger) = parsed.logger.as_deref().filter(|_| room) {
        room = pair(&mut row, "logger", &quoted(logger), SpanKind::Value);
    }
    for (key, value) in &parsed.fields {
        if !room {
            break;
        }
        room = pair(&mut row, key, &quoted(value), SpanKind::Value);
    }
    if let Some(error) = parsed.error.as_deref().filter(|_| room) {
        pair(&mut row, "error", &quoted(error.lines().next().unwrap_or("")), SpanKind::Error);
    }
    row
}

/// How a stretch of a row's text is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Paint {
    pub kind: Option<SpanKind>,
    /// Part of a search match.
    pub matched: bool,
}

/// The spans of a row and its search matches as one list of stretches that are in order and
/// do not overlap (what a text element needs). Stretches of plain, unmatched text are left
/// out; matches that do not fall on character boundaries are ignored.
pub(super) fn paint_runs(
    text: &str,
    spans: &[(Range<usize>, SpanKind)],
    matches: &[Range<usize>],
) -> Vec<(Range<usize>, Paint)> {
    let valid = |range: &Range<usize>| {
        range.start < range.end
            && range.end <= text.len()
            && text.is_char_boundary(range.start)
            && text.is_char_boundary(range.end)
    };
    let mut cuts: Vec<usize> = Vec::with_capacity(2 * (spans.len() + matches.len()));
    let mut matched: Vec<&Range<usize>> = Vec::with_capacity(matches.len());
    for range in matches.iter().filter(|range| valid(range)) {
        // In order and apart, or not at all.
        if matched.last().is_none_or(|last| last.end <= range.start) {
            matched.push(range);
            cuts.extend([range.start, range.end]);
        }
    }
    cuts.extend(spans.iter().flat_map(|(range, _)| [range.start, range.end]));
    cuts.sort_unstable();
    cuts.dedup();

    let mut runs: Vec<(Range<usize>, Paint)> = Vec::with_capacity(cuts.len());
    let (mut span_at, mut match_at) = (0, 0);
    for edge in cuts.windows(2) {
        let (start, end) = (edge[0], edge[1]);
        while spans.get(span_at).is_some_and(|(range, _)| range.end <= start) {
            span_at += 1;
        }
        while matched.get(match_at).is_some_and(|range| range.end <= start) {
            match_at += 1;
        }
        let kind = spans.get(span_at).filter(|(range, _)| range.start <= start).map(|(_, kind)| *kind);
        let paint = Paint { kind, matched: matched.get(match_at).is_some_and(|range| range.start <= start) };
        if paint.kind.is_none() && !paint.matched {
            continue;
        }
        match runs.last_mut() {
            Some((last, same)) if last.end == start && *same == paint => last.end = end,
            _ => runs.push((start..end, paint)),
        }
    }
    runs
}

/// A row and the other lines of its record (a stack trace under its first line), as the
/// detail panel shows them.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Record {
    /// A JSON line pretty-printed; any other line as written; then the record's further
    /// lines, each on its own line.
    pub text: String,
    /// Rows of the view the record spans.
    pub rows: usize,
    /// The record was longer than the panel takes.
    pub capped: bool,
}

/// The record that row `index` belongs to. Looks at most a few thousand rows around it, so
/// the cost does not depend on how much is held.
pub(super) fn record_at(snapshot: &LogSnapshot<'_>, index: usize) -> Option<Record> {
    let row = snapshot.row(index)?;
    if row.kind == RowKind::Marker {
        return Some(Record { text: row.text.to_owned(), rows: 1, capped: false });
    }
    let container = row.container;
    // Back to the record's first line, past the lines of other containers in between.
    let mut head = index;
    if row.kind == RowKind::Continuation {
        let floor = index.saturating_sub(RECORD_SCAN);
        let mut at = index;
        while at > floor {
            at -= 1;
            let Some(earlier) = snapshot.row(at) else { break };
            if earlier.container != container {
                continue;
            }
            match earlier.kind {
                RowKind::Continuation => head = at,
                RowKind::Line => {
                    head = at;
                    break;
                }
                RowKind::Marker => break,
            }
        }
    }
    let first = snapshot.row(head)?;
    let mut record = Record { text: first.expanded(), rows: 1, capped: false };
    let end = (head + 1).saturating_add(RECORD_SCAN).min(snapshot.len());
    for next in snapshot.rows(head + 1..end) {
        if next.container != container {
            continue;
        }
        if next.kind != RowKind::Continuation {
            break;
        }
        if record.rows >= RECORD_MAX_LINES || record.text.len() + next.text.len() > RECORD_MAX_BYTES {
            record.capped = true;
            break;
        }
        record.text.push('\n');
        record.text.push_str(next.text);
        record.rows += 1;
    }
    Some(record)
}

/// What the detail panel says beside a record it shows only the beginning of. Beside it, not
/// in it: the panel's text is the record as written, because that is what Copy copies.
pub(super) fn detail_capped_note(rows: usize) -> String {
    format!("The record is longer than this panel shows: only its first {} lines are here.", group_digits(rows))
}

/// What the notification says after the detail panel's Copy.
pub(super) fn detail_copied(rows: usize, capped: bool) -> String {
    match (rows, capped) {
        (rows, true) => format!("Copied the first {} lines of the record (it is longer)", group_digits(rows)),
        (1, false) => "Copied the line".to_owned(),
        (rows, false) => format!("Copied the record ({} lines)", group_digits(rows)),
    }
}

/// Where the cursor goes for `j`/`k`: one row up or down, or to `start` when there is none.
pub(super) fn step_cursor(cursor: Option<usize>, delta: isize, len: usize, start: usize) -> Option<usize> {
    let last = len.checked_sub(1)?;
    Some(match cursor {
        Some(at) => at.saturating_add_signed(delta).min(last),
        None => start.min(last),
    })
}

// ----- status line and export -----

/// What the status line is made of.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct StatusInput {
    /// Rows that pass the selection and filter.
    pub shown: usize,
    /// Lines held, shown or not.
    pub held: usize,
    /// Lines per second arriving from the selected containers.
    pub rate: f32,
    pub bytes: usize,
    pub skipped: u64,
    pub evicted: u64,
    pub pending: usize,
    pub paused: bool,
    pub filter_pending: bool,
}

/// The status line as parts to be joined, each with the tone it is drawn in.
pub(super) fn status_parts(input: &StatusInput) -> Vec<(String, Tone)> {
    let lines = if input.shown == input.held {
        format!("{} lines", group_digits(input.held))
    } else {
        format!("{} of {} lines", group_digits(input.shown), group_digits(input.held))
    };
    let mut parts = vec![
        (lines, Tone::Neutral),
        (format!("{} lines", format_rate(input.rate)).replace("/s lines", " lines/s"), Tone::Neutral),
        (format_bytes(input.bytes), Tone::Neutral),
    ];
    if input.skipped > 0 {
        parts.push((format!("{} skipped", group_digits(input.skipped as usize)), Tone::Warn));
    }
    if input.evicted > 0 {
        parts.push((format!("{} oldest dropped", group_digits(input.evicted as usize)), Tone::Neutral));
    }
    if input.paused {
        parts.push((format!("Paused, {} waiting", group_digits(input.pending)), Tone::Warn));
    }
    if input.filter_pending {
        parts.push(("filtering…".to_owned(), Tone::Neutral));
    }
    parts
}

/// `default_api-0_20261216-010203.log`: the name offered by "Save to file…" (UTC).
pub(super) fn export_file_name(namespace: Option<&str>, pod: &str, unix: i64) -> String {
    let stamp = format_timestamp(unix.saturating_mul(NANOS), TimestampStyle::Rfc3339Millis);
    let digits = |range: Range<usize>| -> String {
        stamp.get(range).unwrap_or("").chars().filter(char::is_ascii_digit).collect()
    };
    let safe = |name: &str| -> String {
        name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '.') { c } else { '_' }).collect()
    };
    let (date, time) = (digits(0..10), digits(11..19));
    match namespace {
        Some(namespace) => format!("{}_{}_{date}-{time}.log", safe(namespace), safe(pod)),
        None => format!("{}_{date}-{time}.log", safe(pod)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kuboid_core::logs::{ContainerInfo, ContainerState, LogBuffer, LogFilter, LogLimits, TextMode};
    use kuboid_core::types::{ApiError, ApiErrorKind};

    use super::*;

    const T0: i64 = 1_797_382_923 * NANOS;

    fn stamped(ts: i64, text: &str) -> String {
        format!("{} {text}\n", format_timestamp(ts, TimestampStyle::Rfc3339Nanos))
    }

    fn error(kind: ApiErrorKind, message: &str) -> ApiError {
        ApiError { kind, status: None, message: message.into() }
    }

    fn container(name: &str, kind: ContainerKind, selected: bool, stream: StreamState) -> ContainerStatus {
        ContainerStatus {
            index: 0,
            info: ContainerInfo {
                name: name.into(),
                kind,
                state: ContainerState::Running,
                restart_count: 0,
                container_id: "".into(),
                last_termination: None,
                started_at: None,
            },
            selected,
            stream,
            lines_received: 0,
            bytes_received: 0,
            lines_per_second: 0.,
            lines_skipped: 0,
            lines_truncated: 0,
            lines_held: 0,
            bytes_held: 0,
            reconnects: 0,
            first_line_after: None,
        }
    }

    fn forbidden() -> StreamState {
        StreamState::Unavailable { problem: LogProblem::Forbidden, error: error(ApiErrorKind::Forbidden, "no") }
    }

    fn names(all: &[&str]) -> Vec<Arc<str>> {
        all.iter().map(|name| Arc::from(*name)).collect()
    }

    #[test]
    fn timestamps_have_a_fixed_width_per_mode() {
        let time = |mode, now| {
            let mut out = String::new();
            write_time(&mut out, T0 + 123_000_000, mode, 11 * 3600, now);
            out
        };
        assert_eq!(time(TimeMode::Off, T0), "");
        let (utc, local) = (time(TimeMode::Utc, T0), time(TimeMode::Local, T0));
        assert_eq!((utc.len(), local.len()), (12, 12));
        assert!(utc.ends_with(".123") && local.ends_with(".123") && utc != local, "{utc} {local}");
        assert_eq!(time(TimeMode::Relative, T0 + 42 * NANOS), "    41s");
        assert_eq!(time(TimeMode::Relative, T0 + 200 * NANOS), "  3m19s");
        assert_eq!(time(TimeMode::Relative, T0 - 5 * NANOS), "     0s", "a line from the future");

        assert_eq!(relative_age(0), "0s");
        assert_eq!(relative_age(59 * NANOS), "59s");
        assert_eq!(relative_age(60 * NANOS), "1m00s");
        assert_eq!(relative_age(3_725 * NANOS), "1h02m");
        assert_eq!(relative_age(26 * 3600 * NANOS), "1d02h");
        assert_eq!(full_time(T0, 0).len(), "2026-12-16 01:02:03.123".len());

        // Every mode is reachable by cycling.
        let mut mode = TimeMode::default();
        let mut seen = Vec::new();
        for _ in 0..TimeMode::ALL.len() {
            seen.push(mode);
            mode = mode.next();
        }
        assert_eq!(mode, TimeMode::default());
        assert!(TimeMode::ALL.iter().all(|mode| seen.contains(mode)));
        assert!(TimeMode::ALL.iter().all(|mode| !mode.label().is_empty() && mode.short().starts_with("Time")));
    }

    #[test]
    fn levels_map_to_tones_and_fixed_labels() {
        assert_eq!(level_tone(Level::Fatal), Tone::Bad);
        assert_eq!(level_tone(Level::Error), Tone::Bad);
        assert_eq!(level_tone(Level::Warn), Tone::Warn);
        assert_eq!(level_tone(Level::Info), Tone::Info);
        assert_eq!(level_tone(Level::Debug), Tone::Neutral);
        assert_eq!(level_tone(Level::Unknown), Tone::Neutral);
        for level in Level::ALL {
            assert_eq!(level_label(level).len(), 5, "{level:?}");
            assert_eq!(level_label(level).trim_end(), level.label());
        }
        assert_eq!(level_filter_label(None), "Level: all");
        assert_eq!(level_filter_label(Some(Level::Warn)), "Level: WARN+");
        assert!(LEVEL_CHOICES.windows(2).all(|pair| pair[0].0 < pair[1].0), "least severe first");
    }

    #[test]
    fn numbers_read_well_at_every_size() {
        let rates = [0., 0.2, 1., 9.94, 20., 999., 2002., 12_345.].map(format_rate);
        assert_eq!(rates, ["0/s", "0.2/s", "1.0/s", "9.9/s", "20/s", "999/s", "2.0k/s", "12.3k/s"]);
        assert_eq!(format_rate(f32::NAN), "0/s");
        assert_eq!([0, 1023, 1024, 5_872_025].map(format_bytes), ["0 B", "1023 B", "1 KiB", "5.6 MiB"]);
        assert_eq!(Tail::default(), Tail::Lines(1000));
        assert_eq!(Tail::CHOICES.map(Tail::lines), [Some(100), Some(1000), Some(10_000), None]);
        assert_eq!(Tail::CHOICES.map(Tail::short), ["Tail: 100", "Tail: 1k", "Tail: 10k", "Tail: all"]);
        assert_eq!(Tail::Lines(10_000).label(), "Last 10,000 lines");
    }

    #[test]
    fn container_colours_stay_apart() {
        let hues: Vec<f32> = (0..12).map(container_hue).collect();
        assert!(hues.iter().all(|hue| (0. ..360.).contains(hue)));
        for (a, first) in hues.iter().enumerate() {
            for second in &hues[a + 1..] {
                let apart = (first - second).abs();
                assert!(apart.min(360. - apart) >= 15., "{first} and {second} are too close");
            }
        }
        assert_eq!(container_hue(3), container_hue(3), "a container keeps its colour");

        assert_eq!(container_tag("app", 6), "app   ");
        assert_eq!(container_tag("opensearch", 10), "opensearch");
        assert_eq!(container_tag("metrics-exporter", 10), "metrics-e…");
        assert_eq!(container_tag("metrics-exporter", 10).chars().count(), 10);
    }

    #[test]
    fn chips_say_what_the_stream_is_doing() {
        let chip = |stream| chip_state(&container("app", ContainerKind::Regular, true, stream));
        let mut streaming = container("app", ContainerKind::Regular, true, StreamState::Streaming);
        streaming.lines_per_second = 2002.;
        streaming.lines_received = 17_391;
        streaming.lines_skipped = 12;
        streaming.info.restart_count = 3;
        let state = chip_state(&streaming);
        assert_eq!((state.status.as_str(), state.tone, state.badge), ("2.0k/s", Tone::Good, None));
        let tooltip = chip_tooltip(&streaming);
        assert_eq!(tooltip[0], "Streaming");
        assert!(tooltip.iter().any(|line| line.starts_with("17,391 lines received")));
        assert!(tooltip.iter().any(|line| line == "Restarted 3 times"));
        assert!(tooltip.iter().any(|line| line.starts_with("12 lines skipped")));

        assert_eq!(chip(StreamState::Idle).status, "");
        let waiting = chip(StreamState::Waiting { reason: "CrashLoopBackOff".into() });
        assert_eq!((waiting.status.as_str(), waiting.tone), ("CrashLoopBackOff", Tone::Warn));
        assert_eq!(chip(StreamState::Waiting { reason: "".into() }).status, "waiting");
        let ok = chip(StreamState::Ended(EndReason::Terminated { exit_code: 0, reason: "Completed".into() }));
        assert_eq!((ok.status.as_str(), ok.tone), ("exited 0", Tone::Neutral));
        let crashed = chip(StreamState::Ended(EndReason::Terminated { exit_code: 137, reason: "OOMKilled".into() }));
        assert_eq!((crashed.status.as_str(), crashed.tone), ("exited 137", Tone::Bad));
        let denied = chip(forbidden());
        assert_eq!((denied.status.as_str(), denied.tone), ("forbidden", Tone::Bad));
        assert!(chip_tooltip(&container("app", ContainerKind::Regular, true, forbidden()))[0].contains("not allowed"));
        let retrying = chip(StreamState::Reconnecting {
            error: error(ApiErrorKind::Network, "reset"),
            attempt: 2,
            retry_in: Duration::from_secs(2),
        });
        assert_eq!((retrying.status.as_str(), retrying.tone), ("reconnecting", Tone::Warn));

        let init = chip_state(&container("init-sysctl", ContainerKind::Init, true, StreamState::Idle));
        let debug = chip_state(&container("debugger", ContainerKind::Ephemeral, true, StreamState::Idle));
        assert_eq!((init.badge, debug.badge), (Some("init"), Some("debug")));
    }

    #[test]
    fn notices_and_blockers_explain_what_is_missing() {
        let app = |selected, stream| container("app", ContainerKind::Regular, selected, stream);
        let exited = |code| StreamState::Ended(EndReason::Terminated { exit_code: code, reason: "Error".into() });
        assert_eq!(container_notice(&app(true, StreamState::Streaming)), None);
        assert_eq!(container_notice(&app(true, exited(0))), None, "a normal exit needs no line");
        assert_eq!(container_notice(&app(false, forbidden())), None, "not selected, not mentioned");
        let (tone, text) = container_notice(&app(true, exited(1))).expect("a crash is mentioned");
        assert_eq!((tone, text.as_str()), (Tone::Bad, "app: Container exited with code 1 (Error)"));
        let (tone, text) =
            container_notice(&app(true, StreamState::Waiting { reason: "PodInitializing".into() })).expect("waiting");
        assert_eq!(tone, Tone::Warn);
        assert!(text.contains("PodInitializing"));
        let none_before = StreamState::Unavailable {
            problem: LogProblem::NoPreviousInstance,
            error: error(ApiErrorKind::Unsupported, "previous terminated container not found"),
        };
        assert_eq!(container_notice(&app(true, none_before)).map(|(tone, _)| tone), Some(Tone::Neutral));

        let failed = PodStatus::Failed(error(ApiErrorKind::Forbidden, "pods is forbidden"));
        assert_eq!(blocker(&PodStatus::Loading, &[], 0), Some(Blocker::LoadingPod));
        assert_eq!(blocker(&failed, &[], 0), Some(Blocker::PodFailed("pods is forbidden".into())));
        assert_eq!(blocker(&PodStatus::Deleted, &[], 0), Some(Blocker::PodGone));
        assert_eq!(blocker(&PodStatus::Present, &[], 0), Some(Blocker::NoContainers));
        let present = PodStatus::Present;
        assert_eq!(blocker(&present, &[app(false, StreamState::Idle)], 0), Some(Blocker::NothingSelected));
        assert_eq!(blocker(&present, &[app(true, forbidden()), app(true, forbidden())], 0), Some(Blocker::Forbidden));
        assert_eq!(
            blocker(&present, &[app(true, forbidden()), app(false, StreamState::Idle)], 0),
            Some(Blocker::Forbidden)
        );
        assert_eq!(blocker(&present, &[app(true, forbidden()), app(true, StreamState::Streaming)], 0), None);
        assert_eq!(blocker(&present, &[app(true, forbidden())], 10), None, "lines read earlier stay readable");
        assert_eq!(blocker(&PodStatus::Deleted, &[app(true, exited(0))], 5), None, "a deleted pod keeps its lines");

        assert_eq!(empty_reason(10, true, &[app(true, StreamState::Streaming)]), Empty::Filtered);
        assert_eq!(empty_reason(0, true, &[app(true, StreamState::Streaming)]), Empty::Waiting);
        assert_eq!(empty_reason(0, false, &[app(true, StreamState::Connecting)]), Empty::Waiting);
        assert_eq!(empty_reason(0, false, &[app(true, exited(0))]), Empty::Nothing);
        assert_eq!(empty_reason(0, false, &[app(false, StreamState::Streaming)]), Empty::Nothing);
    }

    #[test]
    fn clicking_chips_changes_the_selection() {
        let all = names(&["opensearch", "metrics", "audit"]);
        let only = |picked: &[&str]| ContainerSelection::Only(names(picked));
        let every = ContainerSelection::All;
        assert_eq!(toggle_container(&every, &all, "audit"), only(&["opensearch", "metrics"]));
        assert_eq!(toggle_container(&only(&["opensearch", "metrics"]), &all, "metrics"), only(&["opensearch"]));
        assert_eq!(toggle_container(&only(&["opensearch"]), &all, "opensearch"), only(&[]));
        assert_eq!(toggle_container(&only(&[]), &all, "audit"), only(&["audit"]));
        assert_eq!(toggle_container(&only(&["opensearch", "metrics"]), &all, "audit"), every, "all of them is All");
        assert_eq!(toggle_container(&every, &all, "nope"), every);

        assert_eq!(solo_container(&every, &all, "audit"), only(&["audit"]));
        assert_eq!(solo_container(&only(&["metrics"]), &all, "audit"), only(&["audit"]));
        assert_eq!(solo_container(&only(&["audit"]), &all, "audit"), every, "alt-click again brings the rest back");
        assert_eq!(solo_container(&every, &all, "nope"), every);
        assert_eq!(solo_container(&every, &names(&["one"]), "one"), every, "the only container is already alone");

        assert_eq!(selected_count(&every, &all), 3);
        assert_eq!(selected_count(&only(&["audit", "gone"]), &all), 1);
        assert_eq!(selected_count(&only(&[]), &all), 0);
    }

    #[test]
    fn json_rows_show_the_message_first_and_fields_after() {
        let line = r#"{"@timestamp":"2026-12-16T01:02:03Z","log.level":"warn","message":"request proxied","http":{"method":"GET","status":502},"user":"a b","error":{"message":"upstream reset","stack_trace":"java.io.IOException: reset\n\tat a.B.c(B.java:1)"}}"#;
        let pretty = row_text(line, true, true, MAX_ROW_BYTES);
        assert!(pretty.text.starts_with("request proxied  "), "{}", pretty.text);
        assert!(!pretty.text.contains('{') && !pretty.text.contains('\n') && !pretty.clipped, "{}", pretty.text);
        let piece = |kind: SpanKind| -> Vec<&str> {
            pretty.spans.iter().filter(|(_, k)| *k == kind).map(|(range, _)| &pretty.text[range.clone()]).collect()
        };
        assert!(piece(SpanKind::Key).contains(&"http.method"), "{:?}", piece(SpanKind::Key));
        assert!(piece(SpanKind::Value).contains(&"GET") && piece(SpanKind::Value).contains(&"502"));
        assert!(piece(SpanKind::Value).contains(&"\"a b\""), "values of several words are quoted");
        assert_eq!(piece(SpanKind::Error).len(), 1, "the error is one span: {:?}", pretty.spans);
        assert!(pretty.spans.windows(2).all(|pair| pair[0].0.end <= pair[1].0.start), "spans are in order");
        assert!(pretty.spans.iter().all(|(range, _)| pretty.text.is_char_boundary(range.start)));

        // Raw mode, and anything that is not JSON, is the line itself.
        assert_eq!(row_text(line, true, false, MAX_ROW_BYTES).text, line);
        let plain = row_text("\tat org.opensearch.Foo.bar(Foo.java:1)\r", false, true, MAX_ROW_BYTES);
        assert_eq!(plain.text, "    at org.opensearch.Foo.bar(Foo.java:1)");
        assert!(plain.spans.is_empty());
        let not_json = row_text("{not json at all", true, true, MAX_ROW_BYTES);
        assert_eq!((not_json.text.as_str(), not_json.spans.len()), ("{not json at all", 0));
        // A message with line breaks stays on one line.
        let multi = row_text(r#"{"msg":"one\ntwo","n":1}"#, true, true, MAX_ROW_BYTES);
        assert_eq!(multi.text, "one ⏎ two  n=1");
        // Fields only.
        assert_eq!(row_text(r#"{"a":1,"b":""}"#, true, true, MAX_ROW_BYTES).text, "a=1  b=\"\"");
    }

    #[test]
    fn a_row_never_holds_more_than_its_cap() {
        let long = "é".repeat(40_000);
        let plain = row_text(&long, false, false, MAX_ROW_BYTES);
        assert!(plain.clipped && plain.text.len() <= MAX_ROW_BYTES && plain.text.len() >= MAX_ROW_BYTES - 1);
        let fields: String = (0..2000).map(|n| format!(",\"field{n}\":\"value {n}\"")).collect();
        let json = format!("{{\"msg\":\"wide\"{fields}}}");
        let pretty = row_text(&json, true, true, 300);
        assert!(pretty.clipped && pretty.text.len() <= 300, "{}", pretty.text.len());
        assert!(pretty.text.starts_with("wide  field0=\"value 0\""));
        assert!(pretty.spans.iter().all(|(range, _)| range.end <= pretty.text.len()));
        let huge_message = format!("{{\"msg\":\"{}\",\"after\":1}}", "x".repeat(5000));
        let cut = row_text(&huge_message, true, true, 100);
        assert_eq!((cut.text.len(), cut.clipped, cut.spans.len()), (100, true, 0));

        assert_eq!(clip("héllo", 2), ("h", true));
        assert_eq!(clip("héllo", 3), ("hé", true));
        assert_eq!(clip("héllo", 99), ("héllo", false));
    }

    #[test]
    fn spans_and_matches_become_stretches_that_do_not_overlap() {
        let text = "slow  took=12  path=/a";
        let spans =
            [(6..11, SpanKind::Key), (11..13, SpanKind::Value), (15..20, SpanKind::Key), (20..22, SpanKind::Value)];
        let plain = |kind| Paint { kind: Some(kind), matched: false };
        assert_eq!(
            paint_runs(text, &spans, &[]),
            [
                (6..11, plain(SpanKind::Key)),
                (11..13, plain(SpanKind::Value)),
                (15..20, plain(SpanKind::Key)),
                (20..22, plain(SpanKind::Value))
            ]
        );
        // A match across plain text, a key and part of a value.
        let matches = std::iter::once(2..12).collect::<Vec<_>>();
        let runs = paint_runs(text, &spans, &matches);
        assert_eq!(
            runs[..4],
            [
                (2..6, Paint { kind: None, matched: true }),
                (6..11, Paint { kind: Some(SpanKind::Key), matched: true }),
                (11..12, Paint { kind: Some(SpanKind::Value), matched: true }),
                (12..13, plain(SpanKind::Value)),
            ]
        );
        assert!(runs.windows(2).all(|pair| pair[0].0.end <= pair[1].0.start));
        // Matches only: adjacent ones merge, bad ones are dropped.
        let only_matches = paint_runs("héllo wörld", &[], &[0..1, 1..3, 2..4, 8..9, 9..99, 5..5]);
        assert_eq!(only_matches, [(0..3, Paint { kind: None, matched: true })], "{only_matches:?}");
        assert!(paint_runs("", &[], &[]).is_empty());
    }

    #[test]
    fn a_record_is_its_first_line_and_what_continues_it() {
        let mut buffer = LogBuffer::new(&["app", "sidecar"], LogLimits::default());
        buffer.feed(
            0,
            [
                stamped(T0, "[2026-12-16T01:02:03,000][INFO ][o.o.Node] [n1] started"),
                stamped(T0 + 10, "[2026-12-16T01:02:03,010][ERROR][o.o.Foo] [n1] failed"),
                stamped(T0 + 12, "java.lang.IllegalStateException: boom"),
                stamped(T0 + 14, "\tat org.opensearch.Foo.bar(Foo.java:1)"),
                stamped(T0 + 16, "Caused by: java.io.IOException: disk"),
                stamped(T0 + 18, "\tat org.opensearch.Io.read(Io.java:9)"),
                stamped(T0 + 30, "[2026-12-16T01:02:03,030][INFO ][o.o.Node] [n1] recovered"),
            ]
            .concat()
            .as_bytes(),
        );
        // The sidecar writes in between: its lines are not part of the app's record.
        buffer.feed(
            1,
            [
                stamped(T0 + 13, "{\"level\":\"warn\",\"msg\":\"slow\",\"took\":12}"),
                stamped(T0 + 17, "plain sidecar line"),
            ]
            .concat()
            .as_bytes(),
        );
        buffer.commit();
        let view = buffer.view();
        let snapshot = view.snapshot();
        assert_eq!(snapshot.len(), 9);
        fn find(snapshot: &LogSnapshot<'_>, needle: &str) -> usize {
            (0..snapshot.len()).find(|ix| snapshot.row(*ix).is_some_and(|row| row.text.contains(needle))).expect(needle)
        }
        let at = |needle: &str| find(&snapshot, needle);

        let trace = "[2026-12-16T01:02:03,010][ERROR][o.o.Foo] [n1] failed\njava.lang.IllegalStateException: boom\n\tat org.opensearch.Foo.bar(Foo.java:1)\nCaused by: java.io.IOException: disk\n\tat org.opensearch.Io.read(Io.java:9)";
        for needle in ["failed", "Foo.bar", "Caused by", "Io.read"] {
            let record = record_at(&snapshot, at(needle)).expect("a record");
            assert_eq!((record.text.as_str(), record.rows, record.capped), (trace, 5, false), "from {needle}");
        }
        let single = record_at(&snapshot, at("started")).expect("a record");
        assert_eq!((single.rows, single.text.ends_with("started")), (1, true));
        let json = record_at(&snapshot, at("slow")).expect("a record");
        assert_eq!(json.text, "{\n  \"level\": \"warn\",\n  \"msg\": \"slow\",\n  \"took\": 12\n}");
        assert_eq!(record_at(&snapshot, at("plain sidecar")).map(|record| record.rows), Some(1));
        assert_eq!(record_at(&snapshot, 99), None);
        drop(snapshot);

        // What the list highlights is found in the text a row shows, pretty or not.
        buffer
            .set_filter(LogFilter { text: "TOOK".to_owned(), mode: TextMode::Highlight, ..LogFilter::default() })
            .expect("valid");
        let snapshot = view.snapshot();
        let row = snapshot.row(find(&snapshot, "slow")).expect("the row");
        assert!(row.hit && row.json);
        let shown = row_text(row.text, row.json, true, MAX_ROW_BYTES);
        assert_eq!(shown.text, "slow  took=12");
        let runs = paint_runs(&shown.text, &shown.spans, &snapshot.match_ranges(&shown.text));
        assert_eq!(runs[0], (6..10, Paint { kind: Some(SpanKind::Key), matched: true }), "{runs:?}");
    }

    /// Regression: the panel's own "the record is longer" note was appended to the record's
    /// text, and Copy put it on the clipboard as if the container had written it.
    #[test]
    fn a_record_longer_than_the_panel_is_cut_and_says_so_beside_the_text() {
        let mut buffer = LogBuffer::new(&["app"], LogLimits::default());
        let mut lines = stamped(T0, "[2026-12-16T01:02:03,010][ERROR][o.o.Foo] [n1] failed");
        for frame in 0..RECORD_MAX_LINES as i64 + 500 {
            lines
                .push_str(&stamped(T0 + 1 + frame, &format!("\tat org.opensearch.Foo.frame{frame}(Foo.java:{frame})")));
        }
        lines.push_str(&stamped(T0 + 9000, "[2026-12-16T01:02:04,000][INFO ][o.o.Node] [n1] next"));
        buffer.feed(0, lines.as_bytes());
        buffer.commit();
        let view = buffer.view();
        let snapshot = view.snapshot();
        let record = record_at(&snapshot, 0).expect("a record");
        assert_eq!((record.rows, record.capped), (RECORD_MAX_LINES, true));
        // The text is the container's lines and nothing else, to the last one taken.
        assert_eq!(record.text.lines().count(), RECORD_MAX_LINES);
        let last = format!("\tat org.opensearch.Foo.frame{0}(Foo.java:{0})", RECORD_MAX_LINES - 2);
        assert_eq!(record.text.lines().last(), Some(last.as_str()));
        assert!(record.text.lines().all(|line| line.starts_with('[') || line.starts_with("\tat ")));
        // What is said about it is said elsewhere.
        assert_eq!(
            detail_capped_note(record.rows),
            "The record is longer than this panel shows: only its first 2,000 lines are here."
        );
        assert_eq!(
            detail_copied(record.rows, record.capped),
            "Copied the first 2,000 lines of the record (it is longer)"
        );
        assert_eq!(detail_copied(1, false), "Copied the line");
        assert_eq!(detail_copied(5, false), "Copied the record (5 lines)");
        // A record that fits is not capped.
        let whole = record_at(&snapshot, snapshot.len() - 1).expect("a record");
        assert_eq!((whole.rows, whole.capped), (1, false));
    }

    #[test]
    fn the_cursor_steps_within_the_rows() {
        assert_eq!(step_cursor(None, 1, 0, 0), None);
        assert_eq!(step_cursor(None, 1, 10, 4), Some(4), "starts where the view is");
        assert_eq!(step_cursor(None, -1, 10, 99), Some(9));
        assert_eq!(step_cursor(Some(4), 1, 10, 0), Some(5));
        assert_eq!(step_cursor(Some(9), 1, 10, 0), Some(9));
        assert_eq!(step_cursor(Some(0), -1, 10, 0), Some(0));
        assert_eq!(step_cursor(Some(50), -1, 10, 0), Some(9), "a cursor past the end comes back");
    }

    #[test]
    fn the_status_line_says_what_is_held_and_what_was_lost() {
        let quiet =
            StatusInput { shown: 17_363, held: 17_363, rate: 2081., bytes: 5_872_025, ..StatusInput::default() };
        let texts =
            |input: &StatusInput| -> Vec<String> { status_parts(input).into_iter().map(|(text, _)| text).collect() };
        assert_eq!(texts(&quiet), ["17,363 lines", "2.1k lines/s", "5.6 MiB"]);
        let busy = StatusInput {
            shown: 1204,
            skipped: 3000,
            evicted: 1_015_000,
            pending: 4200,
            paused: true,
            filter_pending: true,
            ..quiet
        };
        assert_eq!(
            texts(&busy),
            [
                "1,204 of 17,363 lines",
                "2.1k lines/s",
                "5.6 MiB",
                "3,000 skipped",
                "1,015,000 oldest dropped",
                "Paused, 4,200 waiting",
                "filtering…"
            ]
        );
        let tones: Vec<Tone> = status_parts(&busy).into_iter().map(|(_, tone)| tone).collect();
        assert_eq!((tones[3], tones[5]), (Tone::Warn, Tone::Warn));
        assert_eq!(texts(&StatusInput::default())[..2], ["0 lines", "0 lines/s"]);
    }

    #[test]
    fn exports_are_named_after_the_pod_and_the_time() {
        assert_eq!(
            export_file_name(Some("default"), "search-main-nodes-green-0", 1_797_382_923),
            format!(
                "default_search-main-nodes-green-0_{}.log",
                format_timestamp(T0, TimestampStyle::Rfc3339Millis)[..19].replace(['-', ':'], "").replace('T', "-")
            )
        );
        assert_eq!(export_file_name(None, "a/b c", 0), "a_b_c_19700101-000000.log");
    }
}
