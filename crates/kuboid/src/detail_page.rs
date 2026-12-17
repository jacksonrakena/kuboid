//! Draws a [`Page`] on the Overview tab: one renderer for every kind.
//!
//! The page is flattened once per rebuild into [`Block`]s, the direct children of the scroll
//! container, so the keyboard cursor can be revealed with `ScrollHandle::scroll_to_item` and
//! nothing walks the page per frame beyond the blocks themselves. A page is bounded (50 items
//! per related section, 200 table rows), so there is no virtualisation.
//!
//! A metrics section is the one part of a page that is not in the page: the page names what
//! to show and the numbers are read from the session's metrics store while drawing, so a poll
//! repaints and never rebuilds. Only which blocks the section has (its lines, or one quiet
//! note) depends on the store, through [`Phase`].

use std::cell::Cell as Counter;
use std::collections::HashSet;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, ElementId, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Pixels, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Window, div, px, relative,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use kuboid_core::format::{format_duration, timestamp_tooltip};
use kuboid_core::metrics::{LineView, Members, MetricsState, Resource, node_tone, resolve, tone as usage_tone};
use kuboid_core::pages::{
    Badge, Column, LineKind, Link, MetricsBlock, MetricsLine, Page, RelatedItem, RelatedState, RelatedView, Section,
    SectionBody, TableLink, Tone, Value, Width,
};

use super::{
    CHIP_WIDTH, CONDITION_COLUMNS, DetailView, FIELD_LABEL_WIDTH, INLINE_CHIPS, banner, clickable, clip, copy_text,
};
use crate::components::{LinkClick as _, age_text, kv_chip, mono, now_unix, spinner, status_dot, tone_badge, tooltip};
use crate::metrics::{
    Phase, SPARKLINE_WIDTH, allocatable_text, block_phase, budget_text, format_usage, history_values, phase_text,
    sparkline, usage_bar,
};
use crate::nav::{Disposition, Navigator, Route, TableParams};
use crate::theme::tone_color;

/// Approximate width of one character of the page's text, to turn `Width::Chars` into pixels.
const CHAR_WIDTH: f32 = 7.5;
const RELATED_STATUS_WIDTH: Pixels = px(190.);
const RELATED_AGE_WIDTH: Pixels = px(64.);
/// One resource of a metrics line: value, bar, sparkline, requests and limits.
const METRIC_VALUE_WIDTH: Pixels = px(60.);
const METRIC_BAR_WIDTH: Pixels = px(64.);
const METRIC_BUDGET_WIDTH: Pixels = px(132.);
const METRIC_CELL_WIDTH: Pixels = px(60. + 64. + SPARKLINE_WIDTH + 132. + 3. * 8.);

/// One direct child of the Overview tab's scroll container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Block {
    /// Title, summary badge, collapse chevron, "Open table".
    SectionTitle {
        section: usize,
    },
    Field {
        section: usize,
        field: usize,
    },
    Badges {
        section: usize,
    },
    Message {
        section: usize,
    },
    TableHeader {
        section: usize,
    },
    TableRow {
        section: usize,
        row: usize,
    },
    ConditionHeader {
        section: usize,
    },
    ConditionRow {
        section: usize,
        row: usize,
    },
    Progress {
        section: usize,
        bar: usize,
    },
    RelatedHeader {
        section: usize,
    },
    GroupTitle {
        section: usize,
        group: usize,
    },
    RelatedRow {
        section: usize,
        group: usize,
        item: usize,
    },
    /// The column titles of a metrics section, and how old the values are when they are old.
    MetricsHeader {
        section: usize,
    },
    MetricsTotal {
        section: usize,
    },
    MetricsLine {
        section: usize,
        line: usize,
    },
    Note {
        section: usize,
        kind: NoteKind,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoteKind {
    Loading,
    Forbidden,
    Failed,
    Unavailable,
    /// "+N more" of a related list or a table.
    More,
    /// A related list that answered with nothing, or a table's `empty` text.
    Empty,
    /// The one quiet line of a metrics section that has no values to show.
    Metrics,
}

/// What the user did to the page; survives rebuilds because it is keyed by section id.
#[derive(Default)]
pub(super) struct UiState {
    /// Sections whose collapsed state differs from the definition's.
    toggled: HashSet<Arc<str>>,
    /// Pairs fields (section id, label) showing every entry.
    expanded: HashSet<(Arc<str>, Arc<str>)>,
}

impl UiState {
    pub fn is_collapsed(&self, section: &Section) -> bool {
        section.collapsed != self.toggled.contains(&section.id)
    }

    pub fn toggle(&mut self, id: &Arc<str>) {
        if !self.toggled.remove(id) {
            self.toggled.insert(id.clone());
        }
    }
}

/// Where the keyboard cursor is, by content rather than position, so it survives rebuilds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CursorKey {
    /// The title of a related section (enter opens the full table).
    Title(Arc<str>),
    /// A related row: section id and the row's uid (its name for a missing reference).
    Item(Arc<str>, Arc<str>),
    /// A field holding a link: section id and label.
    Field(Arc<str>, Arc<str>),
    /// A table row holding a link: section id and row index.
    Row(Arc<str>, usize),
}

/// Flattens `page` into blocks. Runs once per page rebuild, when a section is toggled, and
/// when the metrics of the page have new answers (`phase_of` says what a metrics section has
/// to show right now).
pub(super) fn blocks(page: &Page, ui: &UiState, phase_of: &dyn Fn(&MetricsBlock) -> Phase) -> Vec<Block> {
    let mut out = Vec::new();
    for (section, s) in page.sections.iter().enumerate() {
        out.push(Block::SectionTitle { section });
        if ui.is_collapsed(s) {
            continue;
        }
        match &s.body {
            SectionBody::Fields(fields) => out.extend((0..fields.len()).map(|field| Block::Field { section, field })),
            SectionBody::Badges(_) => out.push(Block::Badges { section }),
            SectionBody::Message(_) => out.push(Block::Message { section }),
            SectionBody::Conditions(conditions) => {
                out.push(Block::ConditionHeader { section });
                out.extend((0..conditions.len()).map(|row| Block::ConditionRow { section, row }));
            }
            SectionBody::Table(table) => {
                out.push(Block::TableHeader { section });
                out.extend((0..table.rows.len()).map(|row| Block::TableRow { section, row }));
                if table.rows.is_empty() {
                    out.push(Block::Note { section, kind: NoteKind::Empty });
                }
                if table.truncated > 0 {
                    out.push(Block::Note { section, kind: NoteKind::More });
                }
            }
            SectionBody::Progress(bars) => out.extend((0..bars.len()).map(|bar| Block::Progress { section, bar })),
            SectionBody::Related(view) => {
                let listed = view.items().count();
                if listed > 0 && !view.columns.is_empty() {
                    out.push(Block::RelatedHeader { section });
                }
                for (group, g) in view.groups.iter().enumerate() {
                    if g.title.is_some() {
                        out.push(Block::GroupTitle { section, group });
                    }
                    out.extend((0..g.items.len()).map(|item| Block::RelatedRow { section, group, item }));
                }
                if view.hidden > 0 {
                    out.push(Block::Note { section, kind: NoteKind::More });
                }
                let note = match &view.state {
                    RelatedState::Loading => Some(NoteKind::Loading),
                    RelatedState::Forbidden(_) => Some(NoteKind::Forbidden),
                    RelatedState::Failed(_) => Some(NoteKind::Failed),
                    RelatedState::Unavailable(_) => Some(NoteKind::Unavailable),
                    RelatedState::Ready => (listed == 0 && view.groups.is_empty()).then_some(NoteKind::Empty),
                };
                out.extend(note.map(|kind| Block::Note { section, kind }));
            }
            SectionBody::Metrics(block) => {
                if phase_of(block).has_lines() {
                    out.push(Block::MetricsHeader { section });
                    out.push(Block::MetricsTotal { section });
                    out.extend((0..block.lines.len()).map(|line| Block::MetricsLine { section, line }));
                    if block.hidden > 0 {
                        out.push(Block::Note { section, kind: NoteKind::More });
                    }
                } else {
                    // Not served, refused, loading, failing or nothing reporting: one line.
                    out.push(Block::Note { section, kind: NoteKind::Metrics });
                }
            }
            SectionBody::Slot => {}
        }
    }
    out
}

/// "5 of 6 pods reporting" for a total, "5 of 6 pods" for a group; nothing for one object.
fn reporting_text(line: &MetricsLine, reporting: (usize, usize)) -> Option<String> {
    if !matches!(line.members, Members::Pods(_)) {
        return None;
    }
    let (have, all) = reporting;
    let pods = if all == 1 { "pod" } else { "pods" };
    Some(match line.kind {
        LineKind::Total => format!("{have} of {all} {pods} reporting"),
        _ if have == all => format!("{all} {pods}"),
        _ => format!("{have} of {all} {pods}"),
    })
}

/// What one resource of a line is measured against: `(request, limit, tone, text)`. A partial
/// sum of pod budgets is not a total and is not drawn.
fn line_budget(view: &LineView, resource: Resource, usage: Option<u64>) -> (Option<u64>, Option<u64>, Tone, String) {
    let used = usage.unwrap_or(0);
    match &view.node {
        Some(node) => {
            let allocatable = node.allocatable.of(resource);
            let text = usage.map(|usage| allocatable_text(resource, usage, node)).unwrap_or_default();
            (None, Some(allocatable), node_tone(used, allocatable), text)
        }
        None if view.budget_complete() && !view.budget.is_empty() => (
            view.budget.request(resource),
            view.budget.limit(resource),
            usage_tone(resource, used, &view.budget),
            budget_text(resource, &view.budget),
        ),
        None => (None, None, Tone::Neutral, String::new()),
    }
}

fn metrics_block(page: &Page, section: usize) -> Option<&MetricsBlock> {
    match &page.sections.get(section)?.body {
        SectionBody::Metrics(block) => Some(block),
        _ => None,
    }
}

fn related_item(page: &Page, section: usize, group: usize, item: usize) -> Option<&RelatedItem> {
    match &page.sections.get(section)?.body {
        SectionBody::Related(view) => view.groups.get(group)?.items.get(item),
        _ => None,
    }
}

/// The cursor position `block` stands for, when the cursor can rest on it: related section
/// titles and rows, and fields and table rows that hold a link.
pub(super) fn cursor_key(page: &Page, block: &Block) -> Option<CursorKey> {
    let section = |ix: usize| page.sections.get(ix);
    match *block {
        Block::SectionTitle { section: s } => {
            let section = section(s)?;
            matches!(section.body, SectionBody::Related(_)).then(|| CursorKey::Title(section.id.clone()))
        }
        Block::RelatedRow { section: s, group, item } => {
            let item = related_item(page, s, group, item)?;
            let id = if item.uid.is_empty() { item.target.name.clone() } else { item.uid.clone() };
            Some(CursorKey::Item(section(s)?.id.clone(), id))
        }
        Block::Field { section: s, field } => {
            let section = section(s)?;
            let SectionBody::Fields(fields) = &section.body else { return None };
            let field = fields.get(field)?;
            field.value.has_link().then(|| CursorKey::Field(section.id.clone(), field.label.clone()))
        }
        Block::TableRow { section: s, row } => {
            let section = section(s)?;
            let SectionBody::Table(table) = &section.body else { return None };
            table.rows.get(row)?.iter().any(Value::has_link).then(|| CursorKey::Row(section.id.clone(), row))
        }
        _ => None,
    }
}

/// The block the cursor is on, if what it pointed at is still on the page.
pub(super) fn locate(page: &Page, blocks: &[Block], cursor: &CursorKey) -> Option<usize> {
    blocks.iter().position(|block| cursor_key(page, block).as_ref() == Some(cursor))
}

/// The cursor after moving `delta` steps (`1` down, `-1` up) through the navigable blocks.
/// Without a cursor (or when what it pointed at is gone) down starts at the first and up at
/// the last; at either end it stays.
pub(super) fn move_cursor(page: &Page, blocks: &[Block], cursor: Option<&CursorKey>, delta: i32) -> Option<CursorKey> {
    let stops: Vec<CursorKey> = blocks.iter().filter_map(|block| cursor_key(page, block)).collect();
    let last = stops.len().checked_sub(1)?;
    let at = cursor.and_then(|cursor| stops.iter().position(|stop| stop == cursor));
    let next = match at {
        Some(at) => (at as i64 + i64::from(delta)).clamp(0, last as i64) as usize,
        None if delta < 0 => last,
        None => 0,
    };
    stops.get(next).cloned()
}

/// How long to wait before the next rebuild of the page: a frame, or four times what the last
/// build cost, up to half a second (the rule of `stores::pump_delay`).
pub(super) fn rebuild_delay(last_cost: std::time::Duration) -> std::time::Duration {
    (last_cost * 4).clamp(super::FRAME, std::time::Duration::from_millis(500))
}

/// "Open table" of a related section. Until table panes take a filter, this opens the kind's
/// table with a name search that approximates it.
pub(super) fn open_table_link(nav: &Navigator, link: &TableLink, cx: &mut App) {
    nav.open_table(link.ty.clone(), link.search.clone().map(SharedString::from), cx);
}

/// The same table where a middle click wants it: a new tab.
fn open_table_link_in(nav: &Navigator, link: &TableLink, disposition: Disposition, cx: &mut App) {
    let params = TableParams { search: link.search.clone().map(SharedString::from), search_cells: false };
    nav.open_in(Route::Table(link.ty.clone()), params, disposition, cx);
}

/// Unique element ids within one block.
struct Ids {
    block: usize,
    next: Counter<u64>,
}

impl Ids {
    fn new(block: usize) -> Self {
        Self { block, next: Counter::new(0) }
    }

    fn next(&self) -> ElementId {
        let n = self.next.get();
        self.next.set(n + 1);
        ElementId::NamedInteger("detail-page".into(), ((self.block as u64) << 20) | n)
    }
}

fn shared(text: &Arc<str>) -> SharedString {
    SharedString::from(text.clone())
}

fn column_cell(column: &Column, cell: AnyElement) -> Div {
    match column.width {
        Width::Chars(chars) => {
            div().w(px(f32::from(chars) * CHAR_WIDTH + 8.)).flex_none().overflow_hidden().child(cell)
        }
        Width::Flex => div().flex_1().min_w_0().child(cell),
    }
}

fn row_frame(cx: &App) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap_3()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(cx.theme().border.opacity(0.5))
        .text_sm()
}

fn header_frame(cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .gap_3()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
}

fn note(text: impl Into<SharedString>, cx: &App) -> Div {
    h_flex().px_2().py_1().gap_2().text_sm().text_color(cx.theme().muted_foreground).child(text.into())
}

fn bar(have: i64, want: i64, tone: Tone, width: Pixels, cx: &App) -> Div {
    let fraction = if want <= 0 { 0. } else { (have as f32 / want as f32).clamp(0., 1.) };
    let color = tone_color(if tone == Tone::Neutral { Tone::Info } else { tone }, cx);
    div()
        .w(width)
        .h(px(6.))
        .flex_none()
        .rounded_full()
        .bg(cx.theme().border)
        .child(div().h_full().rounded_full().bg(color).w(relative(fraction)))
}

fn badge(badge: &Badge, id: ElementId, cx: &App) -> AnyElement {
    let chip = h_flex().id(id).flex_none().child(tone_badge(shared(&badge.text), badge.tone, cx));
    match &badge.tooltip {
        Some(tip) => chip.tooltip(tooltip(shared(tip))).into_any_element(),
        None => chip.into_any_element(),
    }
}

impl DetailView {
    /// The Overview tab.
    pub(super) fn render_page(&self, page: &Page, cx: &Context<Self>) -> impl IntoElement + use<> {
        let cursor = self.cursor.as_ref().and_then(|cursor| locate(page, &self.blocks, cursor));
        let active = cx.theme().list_active;
        let children = self.blocks.iter().enumerate().map(|(ix, block)| {
            let element = self.render_block(page, ix, block, cx);
            div().w_full().when(cursor == Some(ix), |el| el.bg(active).rounded(px(4.))).child(element)
        });
        v_flex()
            .id("detail-overview")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.page_scroll)
            .px_4()
            .pb_4()
            .children(children)
    }

    fn render_block(&self, page: &Page, ix: usize, block: &Block, cx: &Context<Self>) -> AnyElement {
        let ids = Ids::new(ix);
        let muted = cx.theme().muted_foreground;
        let section_of = |section: usize| &page.sections[section];
        match *block {
            Block::SectionTitle { section } => self.render_section_title(section_of(section), section == 0, &ids, cx),
            Block::Field { section, field } => {
                let s = section_of(section);
                let SectionBody::Fields(fields) = &s.body else { return div().into_any_element() };
                let field = &fields[field];
                h_flex()
                    .items_start()
                    .gap_3()
                    .px_2()
                    .py_0p5()
                    .text_sm()
                    .child(div().w(FIELD_LABEL_WIDTH).flex_none().text_color(muted).child(shared(&field.label)))
                    .child(div().flex_1().min_w_0().child(self.render_value(
                        &field.value,
                        &ids,
                        Some((&s.id, &field.label)),
                        cx,
                    )))
                    .into_any_element()
            }
            Block::Badges { section } => {
                let SectionBody::Badges(badges) = &section_of(section).body else { return div().into_any_element() };
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .px_2()
                    .py_1()
                    .children(badges.iter().map(|b| badge(b, ids.next(), cx)))
                    .into_any_element()
            }
            Block::Message { section } => {
                let SectionBody::Message(message) = &section_of(section).body else { return div().into_any_element() };
                let detail = message.detail.as_ref().map(|detail| clip(detail, 400));
                banner(message.tone, shared(&message.title), detail, cx).mx_0().mb_0().into_any_element()
            }
            Block::ConditionHeader { .. } => header_frame(cx)
                .children(CONDITION_COLUMNS.iter().map(|(title, width)| match width {
                    Some(width) => div().w(px(*width)).flex_none().child(*title),
                    None => div().flex_1().min_w_0().child(*title),
                }))
                .into_any_element(),
            Block::ConditionRow { section, row } => {
                let SectionBody::Conditions(conditions) = &section_of(section).body else {
                    return div().into_any_element();
                };
                let c = &conditions[row];
                let cells: Vec<AnyElement> = vec![
                    div().child(shared(&c.ty)).into_any_element(),
                    h_flex().child(tone_badge(shared(&c.status.text), c.status.tone, cx)).into_any_element(),
                    div().child(shared(&c.reason)).into_any_element(),
                    div().text_color(muted).child(shared(&c.message)).into_any_element(),
                    age_text(ids.next(), c.transitioned, self.now).into_any_element(),
                ];
                row_frame(cx)
                    .children(CONDITION_COLUMNS.iter().zip(cells).map(|((_, width), cell)| match width {
                        Some(width) => div().w(px(*width)).flex_none().overflow_hidden().child(cell),
                        None => div().flex_1().min_w_0().child(cell),
                    }))
                    .into_any_element()
            }
            Block::TableHeader { section } => {
                let SectionBody::Table(table) = &section_of(section).body else { return div().into_any_element() };
                header_frame(cx)
                    .children(
                        table.columns.iter().map(|c| column_cell(c, div().child(shared(&c.title)).into_any_element())),
                    )
                    .into_any_element()
            }
            Block::TableRow { section, row } => {
                let SectionBody::Table(table) = &section_of(section).body else { return div().into_any_element() };
                row_frame(cx)
                    .children(
                        table
                            .columns
                            .iter()
                            .zip(&table.rows[row])
                            .map(|(column, value)| column_cell(column, self.render_value(value, &ids, None, cx))),
                    )
                    .into_any_element()
            }
            Block::Progress { section, bar: at } => {
                let SectionBody::Progress(bars) = &section_of(section).body else { return div().into_any_element() };
                let p = &bars[at];
                h_flex()
                    .gap_3()
                    .px_2()
                    .py_0p5()
                    .text_sm()
                    .child(div().w(FIELD_LABEL_WIDTH).flex_none().text_color(muted).child(shared(&p.label)))
                    .child(bar(p.have, p.want, p.tone, px(180.), cx))
                    .child(div().font_family(mono(cx)).child(SharedString::from(format!("{}/{}", p.have, p.want))))
                    .into_any_element()
            }
            Block::RelatedHeader { section } => {
                let SectionBody::Related(view) = &section_of(section).body else { return div().into_any_element() };
                header_frame(cx)
                    .child(div().w(RELATED_STATUS_WIDTH).flex_none().child("Status"))
                    .child(div().flex_1().min_w_0().child("Name"))
                    .children(
                        view.columns.iter().map(|c| column_cell(c, div().child(shared(&c.title)).into_any_element())),
                    )
                    .child(div().w(RELATED_AGE_WIDTH).flex_none().child("Age"))
                    .into_any_element()
            }
            Block::GroupTitle { section, group } => {
                let SectionBody::Related(view) = &section_of(section).body else { return div().into_any_element() };
                let g = &view.groups[group];
                let count = (g.rollup.total > 0).then(|| {
                    let dot = (g.rollup.tone != Tone::Neutral).then(|| status_dot(g.rollup.tone, cx));
                    h_flex().gap_1p5().text_color(muted).children(dot).child(SharedString::from(g.rollup.text()))
                });
                h_flex()
                    .gap_2()
                    .px_2()
                    .pt_2()
                    .pb_0p5()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .child(g.title.as_ref().map(shared).unwrap_or_default())
                    .children(count)
                    .into_any_element()
            }
            Block::RelatedRow { section, group, item } => {
                let SectionBody::Related(view) = &section_of(section).body else { return div().into_any_element() };
                self.render_related_row(view, &view.groups[group].items[item], &ids, cx)
            }
            Block::MetricsHeader { section } => match metrics_block(page, section) {
                Some(block) => self.render_metrics_header(block, cx),
                None => div().into_any_element(),
            },
            Block::MetricsTotal { section } => match metrics_block(page, section) {
                Some(block) => self.render_metrics_line(block, &block.total, &ids, cx),
                None => div().into_any_element(),
            },
            Block::MetricsLine { section, line } => {
                match metrics_block(page, section).and_then(|block| Some((block, block.lines.get(line)?))) {
                    Some((block, line)) => self.render_metrics_line(block, line, &ids, cx),
                    None => div().into_any_element(),
                }
            }
            Block::Note { section, kind } => self.render_note(section_of(section), kind, &ids, cx),
        }
    }

    /// `CPU` and `Memory` over the lines; "as of 2m ago" when the values are old.
    fn render_metrics_header(&self, block: &MetricsBlock, cx: &Context<Self>) -> AnyElement {
        let what = match block.lines.first().map(|line| line.kind) {
            Some(LineKind::Container { .. }) => "Container",
            Some(LineKind::Group) => "Group",
            Some(LineKind::Pod) => "Pod",
            _ => "",
        };
        let age = phase_text(&block_phase(block, &self.metrics_store), None, now_unix())
            .filter(|_| !what.is_empty() || block.lines.is_empty());
        header_frame(cx)
            .child(h_flex().flex_1().min_w_0().gap_2().child(what).children(age.clone().map(SharedString::from)))
            .child(div().w(METRIC_CELL_WIDTH).flex_none().child("CPU"))
            .child(div().w(METRIC_CELL_WIDTH).flex_none().child("Memory"))
            .into_any_element()
    }

    /// One line: what it is, then for CPU and for memory the value, a bar with the request and
    /// the limit marked, the recent history and the request and limit in words.
    fn render_metrics_line(
        &self,
        block: &MetricsBlock,
        line: &MetricsLine,
        ids: &Ids,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let store = &self.metrics_store;
        let view = resolve(line, store, &block.demands);
        let old = !block.demands.iter().any(|demand| matches!(store.state(demand), MetricsState::Ready { .. }));
        let history = if line.sparkline { store.history(&line.series) } else { Vec::new() };

        let name = div().min_w_0().truncate().child(shared(&line.label));
        let name = match (&line.kind, &line.link) {
            (LineKind::Total, _) => name.font_weight(FontWeight::MEDIUM).into_any_element(),
            (_, Some(target)) => {
                let (nav, target) = (self.nav.clone(), target.clone());
                clickable(ids.next(), name.font_family(mono(cx)), cx)
                    .on_link_click(&nav.clone(), move |_, _, cx| nav.open_object(target.clone(), cx))
                    .into_any_element()
            }
            (LineKind::Container { .. }, None) => name.font_family(mono(cx)).into_any_element(),
            _ => name.into_any_element(),
        };
        let remark = match line.kind {
            LineKind::Container { sidecar: true, .. } => Some("sidecar".to_owned()),
            LineKind::Container { init: true, .. } => Some("init".to_owned()),
            _ => reporting_text(line, view.reporting),
        };

        let cell = |resource: Resource| {
            let usage = view.usage.map(|usage| usage.of(resource));
            let (request, limit, tone, budget) = line_budget(&view, resource, usage);
            let value = match usage {
                Some(usage) => div()
                    .when(tone != Tone::Neutral, |el| el.text_color(tone_color(tone, cx)))
                    .child(SharedString::from(format_usage(resource, usage))),
                None => div().text_color(muted).child("–"),
            };
            let values = history_values(&history, resource);
            let trend = match values.is_empty() {
                true => div().w(px(SPARKLINE_WIDTH)).flex_none().into_any_element(),
                false => {
                    let ceiling = limit.or(request).unwrap_or(0) as f32;
                    let color = tone_color(if tone == Tone::Neutral { Tone::Info } else { tone }, cx);
                    sparkline(values, ceiling, color).into_any_element()
                }
            };
            h_flex()
                .w(METRIC_CELL_WIDTH)
                .flex_none()
                .gap_2()
                .child(value.w(METRIC_VALUE_WIDTH).flex_none().text_right().font_family(mono(cx)))
                .child(usage_bar(usage.unwrap_or(0), request, limit, tone, METRIC_BAR_WIDTH, px(6.), cx))
                .child(trend)
                .child(
                    div()
                        .w(METRIC_BUDGET_WIDTH)
                        .flex_none()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(SharedString::from(budget)),
                )
        };
        row_frame(cx)
            .items_center()
            .when(old, |el| el.opacity(0.6))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(name)
                    .children(remark.map(|text| div().flex_none().text_xs().text_color(muted).child(text))),
            )
            .child(cell(Resource::Cpu))
            .child(cell(Resource::Memory))
            .into_any_element()
    }

    fn render_section_title(&self, section: &Section, first: bool, ids: &Ids, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let collapsed = self.ui.is_collapsed(section);
        let id = section.id.clone();
        let chevron = if collapsed { IconName::ChevronRight } else { IconName::ChevronDown };
        let title = h_flex()
            .id(ids.next())
            .gap_1p5()
            .cursor_pointer()
            .child(Icon::new(chevron).xsmall().text_color(theme.muted_foreground))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(section.title.to_uppercase())),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_section(&id, cx)));
        let open = match &section.body {
            SectionBody::Related(view) => view.open.clone(),
            _ => None,
        };
        let open = open.map(|link| {
            let nav = self.nav.clone();
            let tip = format!("Open the table: {}", link.label);
            // A button hears only the left button: the middle click is taken around it.
            let (middle_nav, middle_link) = (nav.clone(), link.clone());
            h_flex()
                .id(ids.next())
                .tooltip(tooltip(tip))
                .on_middle_click(move |disposition, _, cx| {
                    open_table_link_in(&middle_nav, &middle_link, *disposition, cx);
                })
                .child(
                    Button::new(ids.next())
                        .label("Open table")
                        .xsmall()
                        .ghost()
                        .on_click(move |_, _, cx| open_table_link(&nav, &link, cx)),
                )
        });
        h_flex()
            .w_full()
            .gap_2()
            .px_2()
            .pb_1()
            .when(first, |el| el.pt_3())
            .when(!first, |el| el.pt_5())
            .child(title)
            .children(section.summary.as_ref().map(|summary| badge(summary, ids.next(), cx)))
            .child(div().flex_1())
            .children(open)
            .into_any_element()
    }

    fn render_related_row(&self, view: &RelatedView, item: &RelatedItem, ids: &Ids, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, hover) = (theme.muted_foreground, theme.list_hover);
        // A reference that found nothing has nowhere to go.
        let reachable = !(item.missing && item.uid.is_empty());
        let name = div()
            .min_w_0()
            .truncate()
            .font_family(mono(cx))
            .when(reachable, |el| el.text_color(theme.link))
            .child(shared(&item.target.name));
        let row = row_frame(cx)
            .id(ids.next())
            .items_center()
            .child(h_flex().w(RELATED_STATUS_WIDTH).flex_none().overflow_hidden().child(badge(
                &item.status,
                ids.next(),
                cx,
            )))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .children(item.kind.as_ref().map(|kind| div().flex_none().text_color(muted).child(shared(kind))))
                    .child(name),
            )
            .children(
                view.columns
                    .iter()
                    .zip(&item.cells)
                    .map(|(column, cell)| column_cell(column, div().truncate().child(shared(cell)).into_any_element())),
            )
            .child(age_text(ids.next(), item.created, self.now).w(RELATED_AGE_WIDTH).flex_none().text_color(muted));
        if !reachable {
            return row.into_any_element();
        }
        let (nav, target) = (self.nav.clone(), item.target.clone());
        row.cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_link_click(&nav.clone(), move |_, _, cx| nav.open_object(target.clone(), cx))
            .into_any_element()
    }

    fn render_note(&self, section: &Section, kind: NoteKind, ids: &Ids, cx: &Context<Self>) -> AnyElement {
        let (view, table) = match &section.body {
            SectionBody::Related(view) => (Some(view), None),
            SectionBody::Table(table) => (None, Some(table)),
            _ => (None, None),
        };
        if let SectionBody::Metrics(block) = &section.body {
            let text = match kind {
                NoteKind::More => {
                    let pods = if block.hidden == 1 { "pod" } else { "pods" };
                    Some(format!("+{} more {pods}, counted in the total", block.hidden))
                }
                // Quiet in every state: no banner, no notification, nothing else on the page
                // changes because a cluster has no metrics or a role may not read them.
                _ => phase_text(&block_phase(block, &self.metrics_store), block.problem.as_deref(), now_unix()),
            };
            return text.map_or_else(|| div().into_any_element(), |text| note(text, cx).into_any_element());
        }
        match (kind, view.map(|view| &view.state)) {
            (NoteKind::Loading, _) => note("Loading…", cx).child(spinner()).into_any_element(),
            (NoteKind::Forbidden, Some(RelatedState::Forbidden(message))) => {
                let what = if section.title.is_empty() { "these".into() } else { section.title.to_lowercase() };
                let place = self.r.namespace.as_ref().map(|ns| format!(" in {ns}")).unwrap_or_default();
                note(format!("Not allowed to list {what}{place}"), cx)
                    .id(ids.next())
                    .tooltip(tooltip(clip(message, 600)))
                    .into_any_element()
            }
            (NoteKind::Failed, Some(RelatedState::Failed(message))) => {
                let id = view.map(|view| view.query.clone()).unwrap_or_default();
                note(clip(message, 300), cx)
                    .text_color(tone_color(Tone::Bad, cx))
                    .child(
                        Button::new(ids.next())
                            .label("Retry")
                            .xsmall()
                            .on_click(cx.listener(move |this, _, _, cx| this.retry_related(&id, cx))),
                    )
                    .into_any_element()
            }
            (NoteKind::Unavailable, Some(RelatedState::Unavailable(reason))) => {
                note(shared(reason), cx).into_any_element()
            }
            (NoteKind::More, _) => {
                let hidden = view.map_or_else(|| table.map_or(0, |table| table.truncated), |view| view.hidden);
                let hint =
                    if view.is_some_and(|view| view.open.is_some()) { " (open the table to see all)" } else { "" };
                note(format!("+{hidden} more{hint}"), cx).into_any_element()
            }
            (NoteKind::Empty, _) => {
                let text = table.map(|table| shared(&table.empty)).filter(|text| !text.is_empty());
                note(text.unwrap_or_else(|| "None".into()), cx).into_any_element()
            }
            _ => div().into_any_element(),
        }
    }

    fn render_link(&self, link: &Link, ids: &Ids, cx: &App) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let text = div().font_family(mono(cx)).child(shared(&link.text));
        let name = match &link.target {
            Some(target) => {
                let (nav, target) = (self.nav.clone(), target.clone());
                clickable(ids.next(), text, cx)
                    .on_link_click(&nav.clone(), move |_, _, cx| nav.open_object(target.clone(), cx))
                    .into_any_element()
            }
            None => text.into_any_element(),
        };
        h_flex()
            .gap_1p5()
            .children(link.tone.map(|tone| status_dot(tone, cx)))
            .children(link.prefix.as_ref().map(|prefix| div().flex_none().text_color(muted).child(shared(prefix))))
            .child(name)
            .into_any_element()
    }

    /// `pairs_of`: the (section id, label) of a field, which lets a Pairs value expand.
    fn render_value(
        &self,
        value: &Value,
        ids: &Ids,
        pairs_of: Option<(&Arc<str>, &Arc<str>)>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        match value {
            Value::Missing => div().text_color(muted).child("-").into_any_element(),
            Value::Text(text) => div().child(shared(text)).into_any_element(),
            Value::Mono(text) => div().font_family(mono(cx)).child(shared(text)).into_any_element(),
            Value::Badge(b) => h_flex().child(badge(b, ids.next(), cx)).into_any_element(),
            Value::Time(unix) => self.render_time(*unix, ids),
            // A time with a tone (a certificate about to expire): the dot says how urgent.
            Value::TimeTone { at, tone } => h_flex()
                .gap_1p5()
                .children((*tone != Tone::Neutral).then(|| status_dot(*tone, cx)))
                .child(self.render_time(*at, ids))
                .into_any_element(),
            Value::Link(link) => self.render_link(link, ids, cx),
            Value::Ratio { have, want, tone } => h_flex()
                .gap_2()
                .child(div().font_family(mono(cx)).child(SharedString::from(format!("{have}/{want}"))))
                .child(bar(*have, *want, *tone, px(48.), cx))
                .into_any_element(),
            Value::List(items) => h_flex()
                .flex_wrap()
                .gap_x_3()
                .gap_y_1()
                .children(items.iter().map(|item| self.render_value(item, ids, None, cx)))
                .into_any_element(),
            Value::Pairs(pairs) => self.render_pairs(pairs, ids, pairs_of, cx),
        }
    }

    /// An age ("3d"), or "in 9y" for a time still to come; the tooltip has the timestamp.
    fn render_time(&self, unix: i64, ids: &Ids) -> AnyElement {
        if unix > self.now {
            let lines = timestamp_tooltip(unix);
            return div()
                .id(ids.next())
                .child(SharedString::from(format!("in {}", format_duration(unix - self.now))))
                .tooltip(tooltip(lines.join(" · ")))
                .into_any_element();
        }
        h_flex().child(age_text(ids.next(), Some(unix), self.now)).into_any_element()
    }

    /// Labels, annotations, selectors: a few chips, or the full two-column list when expanded.
    /// Clicking an entry copies `key=value`.
    fn render_pairs(
        &self,
        pairs: &[(Arc<str>, Arc<str>)],
        ids: &Ids,
        of: Option<(&Arc<str>, &Arc<str>)>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let key = of.map(|(section, label)| (section.clone(), label.clone()));
        let expanded = key.as_ref().is_some_and(|key| self.ui.expanded.contains(key));
        let copy = |key: &Arc<str>, value: &Arc<str>| {
            let (text, what) = (format!("{key}={value}"), key.to_string());
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| copy_text(text.clone(), &what, window, cx)
        };
        let toggle = key.filter(|_| pairs.len() > INLINE_CHIPS || expanded).map(|key| {
            let label: SharedString =
                if expanded { "Show fewer".into() } else { format!("View all ({})", pairs.len()).into() };
            Button::new(ids.next()).label(label).xsmall().ghost().on_click(cx.listener(move |this, _, _, cx| {
                if !this.ui.expanded.remove(&key) {
                    this.ui.expanded.insert(key.clone());
                }
                cx.notify();
            }))
        });
        if !expanded {
            let more = (toggle.is_none() && pairs.len() > INLINE_CHIPS).then(|| {
                div().text_xs().text_color(theme.muted_foreground).child(format!("+{}", pairs.len() - INLINE_CHIPS))
            });
            return h_flex()
                .flex_wrap()
                .gap_1()
                .children(pairs.iter().take(INLINE_CHIPS).map(|(key, value)| {
                    div()
                        .id(ids.next())
                        .cursor_pointer()
                        .child(kv_chip(key, value, CHIP_WIDTH, cx))
                        .tooltip(tooltip(clip(&format!("{key}={value}"), 600)))
                        .on_click(copy(key, value))
                }))
                .children(toggle)
                .children(more)
                .into_any_element();
        }
        let hover = theme.list_hover;
        let rows = pairs.iter().map(|(key, value)| {
            h_flex()
                .id(ids.next())
                .items_start()
                .gap_3()
                .px_2()
                .py_0p5()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .font_family(mono(cx))
                .text_xs()
                .child(div().w(px(300.)).flex_none().text_color(theme.muted_foreground).child(shared(key)))
                .child(div().flex_1().min_w_0().child(clip(value, 2000)))
                .tooltip(tooltip("Click to copy key=value"))
                .on_click(copy(key, value))
        });
        v_flex()
            .gap_1()
            .child(
                v_flex()
                    .id(ids.next())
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

    /// The header's third line: facts and related rollups. A rollup jumps to its section; a
    /// fact that names an object (`link:` on the stat) opens it.
    pub(super) fn render_stats(&self, page: &Page, cx: &Context<Self>) -> Option<Stateful<Div>> {
        if page.header.stats.is_empty() {
            return None;
        }
        let muted = cx.theme().muted_foreground;
        let stats = page.header.stats.iter().enumerate().map(|(ix, stat)| {
            let body = h_flex()
                .id(("detail-stat", ix))
                .gap_1p5()
                .children((stat.tone != Tone::Neutral).then(|| status_dot(stat.tone, cx)))
                .child(div().text_color(muted).child(shared(&stat.label)))
                .child(shared(&stat.value));
            match (&stat.section, &stat.link) {
                (Some(section), _) => {
                    let section = section.clone();
                    body.cursor_pointer()
                        .hover(|style| style.underline())
                        .tooltip(tooltip("Jump to the list"))
                        .on_click(cx.listener(move |this, _, _, cx| this.jump_to_section(&section, cx)))
                }
                (None, Some(target)) => {
                    let (nav, target) = (self.nav.clone(), target.clone());
                    body.cursor_pointer()
                        .hover(|style| style.underline())
                        .tooltip(tooltip("Open"))
                        .on_link_click(&nav.clone(), move |_, _, cx| nav.open_object(target.clone(), cx))
                }
                (None, None) => body,
            }
        });
        Some(h_flex().id("detail-stats").flex_wrap().gap_x_4().gap_y_1().text_sm().children(stats))
    }

    // ----- interaction -----

    pub(super) fn refresh_blocks(&mut self) {
        let store = &self.metrics_store;
        self.blocks = self
            .page
            .as_ref()
            .map(|page| blocks(page, &self.ui, &|block| block_phase(block, store)))
            .unwrap_or_default();
    }

    pub(super) fn toggle_section(&mut self, id: &Arc<str>, cx: &mut Context<Self>) {
        self.ui.toggle(id);
        self.refresh_blocks();
        // A collapsed metrics section is not polled for.
        self.sync_metrics(cx);
        cx.notify();
    }

    fn reveal_cursor(&self) {
        let (Some(page), Some(cursor)) = (&self.page, &self.cursor) else { return };
        if let Some(ix) = locate(page, &self.blocks, cursor) {
            self.page_scroll.scroll_to_item(ix);
        }
    }

    pub(super) fn jump_to_section(&mut self, id: &Arc<str>, cx: &mut Context<Self>) {
        let Some(section) = self.page.as_ref().and_then(|page| page.section(id)) else { return };
        if self.ui.is_collapsed(section) {
            self.ui.toggle(id);
            self.refresh_blocks();
            self.sync_metrics(cx);
        }
        self.cursor = Some(CursorKey::Title(id.clone()));
        // The title at the top of the view rather than merely in it.
        if let Some(ix) = self.page.as_ref().and_then(|page| locate(page, &self.blocks, &CursorKey::Title(id.clone())))
        {
            self.page_scroll.scroll_to_top_of_item(ix);
        }
        cx.notify();
    }

    /// `j` / `k`: moves the cursor through related titles and rows and through links.
    pub(super) fn move_page_cursor(&mut self, delta: i32, cx: &mut Context<Self>) {
        let Some(page) = &self.page else { return };
        self.cursor = move_cursor(page, &self.blocks, self.cursor.as_ref(), delta);
        self.reveal_cursor();
        cx.notify();
    }

    /// `enter`: opens what the cursor is on. False when there is no cursor.
    pub(super) fn confirm_page_cursor(&mut self, cx: &mut Context<Self>) -> bool {
        let (Some(page), Some(cursor)) = (&self.page, self.cursor.clone()) else { return false };
        let Some(ix) = locate(page, &self.blocks, &cursor) else { return false };
        match self.blocks[ix] {
            Block::SectionTitle { section } => {
                let section = &page.sections[section];
                match &section.body {
                    SectionBody::Related(RelatedView { open: Some(link), .. }) => open_table_link(&self.nav, link, cx),
                    _ => {
                        let id = section.id.clone();
                        self.toggle_section(&id, cx);
                    }
                }
            }
            Block::RelatedRow { section, group, item } => {
                if let Some(item) =
                    related_item(page, section, group, item).filter(|i| !(i.missing && i.uid.is_empty()))
                {
                    self.nav.open_object(item.target.clone(), cx);
                }
            }
            Block::Field { section, field } => {
                if let SectionBody::Fields(fields) = &page.sections[section].body
                    && let Some(target) = fields[field].value.first_link().and_then(|link| link.target.clone())
                {
                    self.nav.open_object(target, cx);
                }
            }
            Block::TableRow { section, row } => {
                if let SectionBody::Table(table) = &page.sections[section].body
                    && let Some(target) =
                        table.rows[row].iter().find_map(Value::first_link).and_then(|link| link.target.clone())
                {
                    self.nav.open_object(target, cx);
                }
            }
            _ => {}
        }
        true
    }

    /// Self-test: follows the `index`-th listed item of the related section `section`.
    pub(super) fn open_related_item(&mut self, section: &str, index: usize, cx: &mut Context<Self>) -> bool {
        let target = self
            .page
            .as_ref()
            .and_then(|page| page.related(section))
            .and_then(|view| view.items().nth(index))
            .map(|item| item.target.clone());
        match target {
            Some(target) => {
                self.nav.open_object(target, cx);
                true
            }
            None => false,
        }
    }
}

/// Collapse overrides and expanded pairs, by section id (tests).
#[cfg(test)]
impl UiState {
    fn toggled(ids: &[&str]) -> Self {
        Self { toggled: ids.iter().map(|id| Arc::from(*id)).collect(), expanded: HashSet::new() }
    }
}

#[cfg(test)]
mod tests {
    use kuboid_core::metrics::{Budget, MetricsDemand, NodeBudget, PodKey, SeriesId, Usage};
    use kuboid_core::pages::{
        BudgetSource, Condition, DataTable, Field, Header, Message, Progress, RelatedGroup, Rollup, Section,
    };
    use kuboid_core::types::{ObjectRef, TypeKey};

    use super::*;

    /// What a metrics section shows in the tests that are not about metrics.
    fn loading(_: &MetricsBlock) -> Phase {
        Phase::Loading
    }

    fn target(name: &str) -> ObjectRef {
        ObjectRef { ty: TypeKey::new("", "v1", "pods"), namespace: Some("ns".into()), name: name.into() }
    }

    fn item(name: &str, uid: &str) -> RelatedItem {
        RelatedItem {
            target: target(name),
            uid: uid.into(),
            kind: None,
            status: Badge::new("Running", Tone::Good),
            created: None,
            cells: vec!["1/1".into()],
            missing: uid.is_empty(),
        }
    }

    fn related(state: RelatedState, groups: Vec<(Option<&str>, Vec<RelatedItem>)>, hidden: usize) -> SectionBody {
        SectionBody::Related(RelatedView {
            query: "pods".into(),
            kind: "Pod".into(),
            state,
            rollup: Rollup::default(),
            columns: vec![Column { title: "Ready".into(), width: Width::Chars(6) }],
            groups: groups
                .into_iter()
                .map(|(title, items)| RelatedGroup { title: title.map(Arc::from), rollup: Rollup::default(), items })
                .collect(),
            hidden,
            open: None,
        })
    }

    fn link(name: &str) -> Value {
        Value::Link(Link { text: name.into(), target: Some(target(name)), prefix: None, tone: None })
    }

    fn page() -> Page {
        let unresolved = Value::Link(Link { text: "x".into(), target: None, prefix: None, tone: None });
        Page {
            source: "test".into(),
            header: Header::default(),
            sections: vec![
                Section::new(
                    "metadata",
                    "Metadata",
                    SectionBody::Fields(vec![
                        Field::new("UID", Value::mono("u")),
                        Field::new("Namespace", link("ns")),
                        Field::new("Owners", Value::List(vec![Value::text("a"), link("owner")])),
                        Field::new("Unknown", unresolved),
                    ]),
                ),
                Section::new("state", "State", SectionBody::Badges(vec![Badge::new("Stable", Tone::Good)])),
                Section::new(
                    "problem",
                    "Problem",
                    SectionBody::Message(Message { tone: Tone::Bad, title: "Broken".into(), detail: None }),
                ),
                Section::new(
                    "pools",
                    "Pools",
                    SectionBody::Table(DataTable::sized(
                        &["Pool", "StatefulSet"],
                        None,
                        vec![
                            vec![Value::mono("nodes"), link("sts-nodes")],
                            vec![Value::mono("masters"), Value::Missing],
                        ],
                        "No pools",
                    )),
                ),
                Section::new("rollout", "Rollout", SectionBody::Progress(vec![Progress::new("Ready", 1, 3)])),
                Section::new(
                    "pods",
                    "Pods",
                    related(
                        RelatedState::Ready,
                        vec![
                            (Some("masters"), vec![item("m-0", "uid-m0")]),
                            (Some("nodes"), vec![item("n-0", "uid-n0"), item("gone", "")]),
                        ],
                        4,
                    ),
                ),
                Section::new(
                    "conditions",
                    "Conditions",
                    SectionBody::Conditions(vec![Condition {
                        ty: "Ready".into(),
                        status: Badge::new("True", Tone::Good),
                        reason: "".into(),
                        message: "".into(),
                        transitioned: None,
                    }]),
                ),
            ],
            youngest: None,
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn a_page_is_flattened_into_blocks() {
        use Block::*;
        let page = page();
        let all = blocks(&page, &UiState::default(), &loading);
        assert_eq!(
            all,
            [
                SectionTitle { section: 0 },
                Field { section: 0, field: 0 },
                Field { section: 0, field: 1 },
                Field { section: 0, field: 2 },
                Field { section: 0, field: 3 },
                SectionTitle { section: 1 },
                Badges { section: 1 },
                SectionTitle { section: 2 },
                Message { section: 2 },
                SectionTitle { section: 3 },
                TableHeader { section: 3 },
                TableRow { section: 3, row: 0 },
                TableRow { section: 3, row: 1 },
                SectionTitle { section: 4 },
                Progress { section: 4, bar: 0 },
                SectionTitle { section: 5 },
                RelatedHeader { section: 5 },
                GroupTitle { section: 5, group: 0 },
                RelatedRow { section: 5, group: 0, item: 0 },
                GroupTitle { section: 5, group: 1 },
                RelatedRow { section: 5, group: 1, item: 0 },
                RelatedRow { section: 5, group: 1, item: 1 },
                Note { section: 5, kind: NoteKind::More },
                SectionTitle { section: 6 },
                ConditionHeader { section: 6 },
                ConditionRow { section: 6, row: 0 },
            ]
        );

        // A collapsed section keeps only its title; a section collapsed by its definition
        // opens when toggled.
        let collapsed = blocks(&page, &UiState::toggled(&["metadata", "pods"]), &loading);
        assert_eq!(collapsed.len(), all.len() - 4 - 7);
        assert!(
            !collapsed.contains(&Field { section: 0, field: 0 }) && collapsed.contains(&SectionTitle { section: 5 })
        );
        let mut by_definition = page.clone();
        by_definition.sections[5].collapsed = true;
        assert_eq!(blocks(&by_definition, &UiState::default(), &loading).len(), all.len() - 7);
        assert_eq!(blocks(&by_definition, &UiState::toggled(&["pods"]), &loading), all);
        let mut ui = UiState::default();
        ui.toggle(&"pods".into());
        ui.toggle(&"pods".into());
        assert!(!ui.is_collapsed(&page.sections[5]));
    }

    #[test]
    fn related_states_become_notes() {
        let with = |body: SectionBody| {
            let page = Page {
                source: "test".into(),
                header: Header::default(),
                sections: vec![Section::new("pods", "Pods", body)],
                youngest: None,
                diagnostics: Vec::new(),
            };
            blocks(&page, &UiState::default(), &loading)[1..].to_vec()
        };
        let note = |kind| Block::Note { section: 0, kind };
        assert_eq!(with(related(RelatedState::Loading, vec![], 0)), [note(NoteKind::Loading)]);
        assert_eq!(with(related(RelatedState::Ready, vec![], 0)), [note(NoteKind::Empty)]);
        assert_eq!(with(related(RelatedState::Forbidden("no".into()), vec![], 0)), [note(NoteKind::Forbidden)]);
        assert_eq!(with(related(RelatedState::Unavailable("why".into()), vec![], 0)), [note(NoteKind::Unavailable)]);
        // Old rows stay while a list reloads or after it failed.
        let rows = || vec![(None, vec![item("a", "uid-a")])];
        assert_eq!(
            with(related(RelatedState::Failed("boom".into()), rows(), 0)),
            [
                Block::RelatedHeader { section: 0 },
                Block::RelatedRow { section: 0, group: 0, item: 0 },
                note(NoteKind::Failed)
            ]
        );
        assert_eq!(with(related(RelatedState::Loading, rows(), 0)).last(), Some(&note(NoteKind::Loading)));
        // A table with an `empty` text and one cut short.
        let mut table = DataTable::sized(&["A"], None, Vec::new(), "Nothing");
        assert_eq!(with(SectionBody::Table(table.clone())), [Block::TableHeader { section: 0 }, note(NoteKind::Empty)]);
        table.truncated = 3;
        assert_eq!(with(SectionBody::Table(table)).last(), Some(&note(NoteKind::More)));
    }

    #[test]
    fn the_cursor_moves_through_links_and_related_rows() {
        let page = page();
        let all = blocks(&page, &UiState::default(), &loading);
        let stops: Vec<CursorKey> = all.iter().filter_map(|block| cursor_key(&page, block)).collect();
        let key = |section: &str, id: &str| CursorKey::Item(section.into(), id.into());
        assert_eq!(
            stops,
            [
                CursorKey::Field("metadata".into(), "Namespace".into()),
                CursorKey::Field("metadata".into(), "Owners".into()),
                CursorKey::Row("pools".into(), 0),
                CursorKey::Title("pods".into()),
                key("pods", "uid-m0"),
                key("pods", "uid-n0"),
                key("pods", "gone"),
            ],
            "plain fields, unresolved links, rows without links and other titles are skipped"
        );

        let step = |cursor: Option<&CursorKey>, delta| move_cursor(&page, &all, cursor, delta);
        let first = step(None, 1).expect("first stop");
        assert_eq!(first, stops[0]);
        assert_eq!(step(Some(&first), 1), Some(stops[1].clone()));
        assert_eq!(step(Some(&first), -1), Some(stops[0].clone()), "stays at the top");
        assert_eq!(step(None, -1), stops.last().cloned(), "up without a cursor starts at the end");
        assert_eq!(step(stops.last(), 1), stops.last().cloned(), "stays at the bottom");
        assert_eq!(locate(&page, &all, &stops[4]), Some(18));

        // The cursor survives a rebuild that moves its row, and restarts when its row is gone.
        let mut rebuilt = page.clone();
        if let SectionBody::Related(view) = &mut rebuilt.sections[5].body {
            view.groups[0].items.insert(0, item("m-new", "uid-new"));
            view.groups[1].items.remove(0);
        }
        let again = blocks(&rebuilt, &UiState::default(), &loading);
        assert_eq!(locate(&rebuilt, &again, &key("pods", "uid-m0")), Some(19));
        assert_eq!(locate(&rebuilt, &again, &key("pods", "uid-n0")), None);
        assert_eq!(move_cursor(&rebuilt, &again, Some(&key("pods", "uid-n0")), 1), Some(stops[0].clone()));

        // Collapsing a section takes its stops away; a page without any has no cursor.
        let collapsed = blocks(&page, &UiState::toggled(&["pods", "metadata", "pools"]), &loading);
        assert_eq!(move_cursor(&page, &collapsed, None, 1), Some(CursorKey::Title("pods".into())));
        let empty = Page { sections: Vec::new(), ..page.clone() };
        assert_eq!(move_cursor(&empty, &[], None, 1), None);
    }

    fn metrics_line(label: &str, kind: LineKind, members: Members) -> MetricsLine {
        MetricsLine {
            series: SeriesId::new(label),
            label: label.into(),
            kind,
            link: None,
            members,
            budget: BudgetSource::None,
            sparkline: kind == LineKind::Total,
        }
    }

    fn pods(names: &[&str]) -> Members {
        Members::Pods(names.iter().map(|name| PodKey::new("ns", *name)).collect())
    }

    fn metrics_page(hidden: usize) -> Page {
        let block = MetricsBlock {
            demands: vec![MetricsDemand::NamespacePods("ns".into())],
            total: metrics_line("Total", LineKind::Total, pods(&["a", "b"])),
            lines: vec![
                metrics_line("a", LineKind::Pod, Members::Pod(PodKey::new("ns", "a"))),
                metrics_line("b", LineKind::Pod, Members::Pod(PodKey::new("ns", "b"))),
            ],
            hidden,
            problem: None,
        };
        Page {
            source: "test".into(),
            header: Header::default(),
            sections: vec![Section::new("metrics", "Metrics", SectionBody::Metrics(block))],
            youngest: None,
            diagnostics: Vec::new(),
        }
    }

    /// A metrics section is its lines when there are values and one quiet note otherwise,
    /// whatever the reason.
    #[test]
    fn a_metrics_section_is_lines_or_one_note() {
        use Block::*;
        let page = metrics_page(0);
        let with = |phase: Phase| blocks(&page, &UiState::default(), &move |_| phase.clone())[1..].to_vec();
        let lines = [
            MetricsHeader { section: 0 },
            MetricsTotal { section: 0 },
            MetricsLine { section: 0, line: 0 },
            MetricsLine { section: 0, line: 1 },
        ];
        assert_eq!(with(Phase::Values { stale: None }), lines);
        assert_eq!(with(Phase::Values { stale: Some(7) }), lines, "old values are still shown");
        let note = [Note { section: 0, kind: NoteKind::Metrics }];
        for phase in [
            Phase::Unsupported,
            Phase::Forbidden,
            Phase::Loading,
            Phase::Failed("boom".into()),
            Phase::Empty,
            Phase::Problem,
        ] {
            assert_eq!(with(phase.clone()), note, "{phase:?}");
        }

        // Pods over the limit are said once, under the lines; not when there are no lines.
        let cut = metrics_page(3);
        let all = blocks(&cut, &UiState::default(), &|_| Phase::Values { stale: None });
        assert_eq!(all.last(), Some(&Note { section: 0, kind: NoteKind::More }));
        assert_eq!(all.len(), 6);
        assert_eq!(blocks(&cut, &UiState::default(), &loading).len(), 2);
        // Collapsed: the title alone. Nothing of a metrics section takes the cursor.
        assert_eq!(blocks(&page, &UiState::toggled(&["metrics"]), &loading), [SectionTitle { section: 0 }]);
        assert!(all.iter().all(|block| cursor_key(&cut, block).is_none()));
    }

    #[test]
    fn a_rollup_says_how_many_of_its_pods_report() {
        let total = metrics_line("Total", LineKind::Total, pods(&["a", "b", "c"]));
        assert_eq!(reporting_text(&total, (2, 3)).as_deref(), Some("2 of 3 pods reporting"));
        assert_eq!(reporting_text(&total, (1, 1)).as_deref(), Some("1 of 1 pod reporting"));
        let group = metrics_line("masters", LineKind::Group, pods(&["a", "b", "c"]));
        assert_eq!(reporting_text(&group, (3, 3)).as_deref(), Some("3 pods"));
        assert_eq!(reporting_text(&group, (2, 3)).as_deref(), Some("2 of 3 pods"));
        // One pod or one container is not a rollup.
        let pod = metrics_line("a", LineKind::Pod, Members::Pod(PodKey::new("ns", "a")));
        assert_eq!(reporting_text(&pod, (1, 1)), None);
    }

    #[test]
    fn a_line_is_measured_against_what_is_fully_known() {
        const GI: u64 = 1 << 30;
        let budget = Budget { memory_request: Some(GI), memory_limit: Some(2 * GI), ..Budget::default() };
        let known = LineView { budget, budgets: (3, 3), ..LineView::default() };
        let (request, limit, tone, text) = line_budget(&known, Resource::Memory, Some(1900 << 20));
        assert_eq!((request, limit, tone), (Some(GI), Some(2 * GI), Tone::Bad));
        assert_eq!(text, "req 1Gi · lim 2Gi");
        // The specs of some pods are still missing: a partial sum is not drawn as a total.
        let partial = LineView { budget, budgets: (2, 3), ..LineView::default() };
        assert_eq!(line_budget(&partial, Resource::Memory, Some(GI)), (None, None, Tone::Neutral, String::new()));
        // Nothing set at all.
        assert_eq!(line_budget(&LineView::default(), Resource::Cpu, Some(1)).3, "");
        // A node is measured against what it can allocate.
        let node = NodeBudget {
            allocatable: Usage { cpu_nanos: 8_000_000_000, memory_bytes: 32 * GI },
            capacity: Usage { cpu_nanos: 8_000_000_000, memory_bytes: 32 * GI },
        };
        let view = LineView { node: Some(node), ..LineView::default() };
        let (request, limit, tone, text) = line_budget(&view, Resource::Cpu, Some(7_600_000_000));
        assert_eq!((request, limit, tone, text.as_str()), (None, Some(8_000_000_000), Tone::Bad, "95% of 8"));
        assert_eq!(line_budget(&view, Resource::Cpu, None).3, "", "no share without a sample");
    }

    #[test]
    fn rebuilds_wait_a_frame_or_four_times_the_last_cost() {
        use std::time::Duration;
        assert_eq!(rebuild_delay(Duration::ZERO), Duration::from_millis(16));
        assert_eq!(rebuild_delay(Duration::from_millis(2)), Duration::from_millis(16));
        assert_eq!(rebuild_delay(Duration::from_millis(10)), Duration::from_millis(40));
        assert_eq!(rebuild_delay(Duration::from_secs(1)), Duration::from_millis(500));
    }
}
