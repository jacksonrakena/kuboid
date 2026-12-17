//! Namespace picker (`cmd-shift-n`): fuzzy search over a virtualized multi-select list.
//!
//! Keys: `up`/`down` move, `space` toggles, `enter` applies and closes, `cmd-a` selects all
//! namespaces (clears the filter), `escape` cancels. The selection is global: one per cluster,
//! applied to every namespaced view (tables, overview) and remembered across restarts. The
//! picker is opened from the selector in the window's title bar, the shortcut or the palette;
//! applying it never re-lists anything.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, UniformListScrollHandle, Window, div, px, uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use kuboid_core::fuzzy::fuzzy_match;

use crate::actions::{
    Cancel, Confirm, LIST_NAV_CONTEXT, NAMESPACE_PICKER_CONTEXT, SelectEverything, SelectNext, SelectPrev,
    ToggleSelected,
};
use crate::components::{highlighted, kbd, list_row};
use crate::session_state::{ClusterSession, SessionEvent, typed_namespace};

const ROW_HEIGHT: Pixels = px(28.);
const MAX_ROWS: usize = 12;
/// Says what applying the selection affects: it is not a filter of the pane behind the picker.
const SCOPE_HINT: &str = "Applies to every view of this cluster";

pub enum NamespacePickerEvent {
    /// Apply this selection (`None` = all namespaces) and close.
    Apply(Option<HashSet<Arc<str>>>),
    Dismissed,
}

pub struct NamespacePicker {
    session: Entity<ClusterSession>,
    input: Entity<InputState>,
    names: Vec<Arc<str>>,
    /// Names the user typed in that the cluster's list does not contain (a user who may not
    /// list namespaces has no other way to pick theirs). Part of `names`.
    typed: Vec<Arc<str>>,
    /// Filtered `(index into names, ranges to bold)`, best match first.
    rows: Vec<(usize, Vec<Range<usize>>)>,
    /// The query, when it is a valid namespace name that is not listed: offered as the row
    /// after `rows`.
    custom: Option<Arc<str>>,
    selection: HashSet<Arc<str>>,
    /// The user toggled something since opening.
    dirty: bool,
    /// 0 is the "All namespaces" row; `n + 1` is `rows[n]`.
    cursor: usize,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NamespacePickerEvent> for NamespacePicker {}

impl NamespacePicker {
    pub fn new(session: Entity<ClusterSession>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search namespaces…"));
        let mut subscriptions =
            vec![cx.subscribe_in(&input, window, |this: &mut Self, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.filter(cx);
                    this.cursor = if this.query(cx).is_empty() || this.row_count() == 1 { 0 } else { 1 };
                    this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                }
            })];
        let store = session.read(cx).namespaces_store().map(|handle| handle.store().clone());
        if let Some(store) = store {
            subscriptions.push(cx.observe(&store, |this, _, cx| this.refresh_names(cx)));
        }
        // The session drops restored namespaces that no longer exist once the list has
        // loaded, which may be after this picker opened (and after the store's own
        // notification reached it).
        subscriptions.push(cx.subscribe(&session, |this, _, event: &SessionEvent, cx| {
            if matches!(event, SessionEvent::NamespacesChanged | SessionEvent::Replaced) {
                this.refresh_names(cx);
            }
        }));
        let s = session.read(cx);
        let selection = s.selected_namespaces().map(|set| (**set).clone()).unwrap_or_default();
        let names = s.namespace_names(cx);
        let mut this = Self {
            session,
            input,
            names,
            typed: Vec::new(),
            rows: Vec::new(),
            custom: None,
            selection,
            dirty: false,
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.filter(cx);
        this
    }

    /// Takes the names from the session again. A name that is no longer among them (a
    /// namespace that was deleted, or a restored one the session just dropped) has no row,
    /// so it leaves the selection too: applying must not bring it back unseen.
    fn refresh_names(&mut self, cx: &mut Context<Self>) {
        let names = with_typed(self.session.read(cx).namespace_names(cx), &self.typed);
        if names == self.names {
            return;
        }
        self.selection = still_listed(std::mem::take(&mut self.selection), &names);
        self.names = names;
        self.filter(cx);
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// Number of namespaces listed (used by the self-test).
    pub fn namespace_count(&self) -> usize {
        self.names.len()
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_string()
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        if query.is_empty() {
            self.rows = (0..self.names.len()).map(|index| (index, Vec::new())).collect();
        } else {
            let mut hits: Vec<(i32, usize, Vec<Range<usize>>)> = self
                .names
                .iter()
                .enumerate()
                .filter_map(|(index, name)| fuzzy_match(&query, name).map(|m| (m.score, index, m.ranges.to_vec())))
                .collect();
            hits.sort_by_key(|(score, index, _)| (std::cmp::Reverse(*score), *index));
            self.rows = hits.into_iter().map(|(_, index, ranges)| (index, ranges)).collect();
        }
        self.custom = typed_namespace(&query, &self.names);
        self.cursor = self.cursor.min(self.row_count() - 1);
        cx.notify();
    }

    /// "All namespaces", the filtered names and, when offered, the typed name.
    fn row_count(&self) -> usize {
        1 + self.rows.len() + usize::from(self.custom.is_some())
    }

    /// The namespace on `row`; `None` for the "All namespaces" row.
    fn name_at(&self, row: usize) -> Option<Arc<str>> {
        let n = row.checked_sub(1)?;
        match self.rows.get(n) {
            Some((index, _)) => self.names.get(*index).cloned(),
            None if n == self.rows.len() => self.custom.clone(),
            None => None,
        }
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.cursor = (self.cursor as isize + delta).clamp(0, self.row_count() as isize - 1) as usize;
        self.scroll.scroll_to_item(self.cursor, ScrollStrategy::Top);
        cx.notify();
    }

    fn toggle(&mut self, row: usize, cx: &mut Context<Self>) {
        self.cursor = row;
        self.dirty = true;
        match self.name_at(row) {
            None => self.selection.clear(),
            Some(name) => {
                if !self.selection.remove(&name) {
                    self.selection.insert(name.clone());
                }
                if self.custom.as_ref() == Some(&name) {
                    // From now on it is listed like any other namespace.
                    self.typed.push(name.clone());
                    self.names.push(name);
                    self.filter(cx);
                }
            }
        }
        cx.notify();
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.selection.clear();
        cx.notify();
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        // "Type a few letters, press enter" selects the highlighted namespace alone.
        if !self.dirty
            && !self.query(cx).is_empty()
            && let Some(name) = self.name_at(self.cursor)
        {
            self.selection = HashSet::from([name]);
        }
        let selection = (!self.selection.is_empty()).then(|| self.selection.clone());
        cx.emit(NamespacePickerEvent::Apply(selection));
    }

    fn render_row(&self, row: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme();
        let (label, checked): (gpui::AnyElement, bool) = match row.checked_sub(1) {
            None => (
                div().font_weight(FontWeight::MEDIUM).child("All namespaces").into_any_element(),
                self.selection.is_empty(),
            ),
            Some(n) => match (self.rows.get(n), &self.custom) {
                (Some((index, ranges)), _) => {
                    let name = &self.names[*index];
                    (
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .child(highlighted(name.to_string(), ranges))
                            .into_any_element(),
                        self.selection.contains(name),
                    )
                }
                (None, Some(name)) if n == self.rows.len() => (
                    h_flex()
                        .gap_1p5()
                        .child("Use namespace")
                        .child(
                            div().font_family(theme.mono_font_family.clone()).child(SharedString::from(name.clone())),
                        )
                        .child(div().text_xs().text_color(theme.muted_foreground).child("(not in the list)"))
                        .into_any_element(),
                    false,
                ),
                _ => return div().into_any_element(),
            },
        };
        let check = div()
            .size(px(14.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .border_1()
            .border_color(if checked { theme.primary } else { theme.input })
            .children(checked.then(|| Icon::new(IconName::Check).xsmall().text_color(theme.primary)));
        list_row(("ns-row", row), row == self.cursor, cx)
            .h(ROW_HEIGHT)
            .px_2()
            .gap_2()
            .text_sm()
            .child(check)
            .child(div().flex_1().min_w_0().truncate().child(label))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle(row, cx)))
            .into_any_element()
    }
}

impl Focusable for NamespacePicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for NamespacePicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let count = self.row_count();
        let summary: SharedString = match self.selection.len() {
            0 => "All namespaces".into(),
            1 => "1 namespace selected".into(),
            n => format!("{n} namespaces selected").into(),
        };
        v_flex()
            .id("namespace-picker")
            .key_context(format!("{LIST_NAV_CONTEXT} {NAMESPACE_PICKER_CONTEXT}").as_str())
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &ToggleSelected, _, cx| this.toggle(this.cursor, cx)))
            .on_action(cx.listener(|this, _: &SelectEverything, _, cx| this.select_all(cx)))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| this.apply(cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(NamespacePickerEvent::Dismissed)))
            .w(px(460.))
            .max_w_full()
            .p_2()
            .gap_2()
            .child(
                h_flex()
                    .px_1()
                    .gap_2()
                    .items_baseline()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Namespaces"))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(SCOPE_HINT)),
            )
            .child(Input::new(&self.input).prefix(Icon::new(IconName::Search).small()))
            .child(
                uniform_list(
                    "namespaces",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.map(|row| this.render_row(row, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .h(ROW_HEIGHT * count.min(MAX_ROWS) as f32),
            )
            .children(
                (self.rows.is_empty() && self.custom.is_none() && !self.names.is_empty())
                    .then(|| div().px_2().text_xs().text_color(theme.muted_foreground).child("No matching namespaces")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .px_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(summary)
                    .child(div().flex_1())
                    .child(h_flex().gap_1().child(kbd("space")).child("toggle"))
                    .child(h_flex().gap_1().child(kbd("cmd-a")).child("all"))
                    .child(
                        Button::new("apply-namespaces")
                            .label("Apply")
                            .xsmall()
                            .primary()
                            .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                    ),
            )
    }
}

/// `selection` without the names that are not in `names`.
fn still_listed(mut selection: HashSet<Arc<str>>, names: &[Arc<str>]) -> HashSet<Arc<str>> {
    selection.retain(|name| names.contains(name));
    selection
}

/// `names` followed by the typed names it does not contain.
fn with_typed(mut names: Vec<Arc<str>>, typed: &[Arc<str>]) -> Vec<Arc<str>> {
    for name in typed {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_names_survive_a_refresh_of_the_list() {
        let listed: Vec<Arc<str>> = vec!["default".into(), "team-a".into()];
        let typed: Vec<Arc<str>> = vec!["team-payments".into(), "team-a".into()];
        let names = with_typed(listed, &typed);
        let names: Vec<&str> = names.iter().map(|name| &**name).collect();
        assert_eq!(names, ["default", "team-a", "team-payments"]);
    }

    /// The regression: a picker opened before the namespace list had loaded kept a restored
    /// namespace in its selection after the session had dropped it (it no longer exists), and
    /// applying the picker selected it again with no row to show for it.
    #[test]
    fn a_name_that_left_the_list_leaves_the_selection() {
        let selection: HashSet<Arc<str>> = ["payments", "old-team", "typed"].into_iter().map(Arc::from).collect();
        // The session pruned `old-team`; `typed` is the user's own and is appended by the picker.
        let refreshed = with_typed(vec!["default".into(), "payments".into()], &["typed".into()]);
        let mut kept: Vec<Arc<str>> = still_listed(selection, &refreshed).into_iter().collect();
        kept.sort();
        assert_eq!(kept.iter().map(|name| &**name).collect::<Vec<_>>(), ["payments", "typed"]);
    }
}
