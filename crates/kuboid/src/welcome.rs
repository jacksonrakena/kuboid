//! Welcome screen: provider tabs, cluster picker and the connect flow.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, ScrollStrategy, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, VirtualListScrollHandle, h_flex,
    v_flex, v_virtual_list,
};
use kuboid_core::dashboard::Tone;
use kuboid_core::fuzzy::fuzzy_match;
use kuboid_core::provider::{
    ClusterEntry, ClusterProvider, ConnectOption, ProviderAction, ProviderError, ProviderState, ProviderStatus,
};

use crate::actions::{Cancel, Confirm, LIST_NAV_CONTEXT, SelectNext, SelectPrev};
use crate::components::{
    app_icon, avatar, empty_state, error_text, highlighted, list_row, section_label, spinner, status_dot, tone_badge,
};
use crate::persist::Persist;
use crate::session_state::{ConnectError, ConnectTarget, Providers};
use crate::sessions::{AttemptState, ClusterKey, ConnectAttempt, Connecting, Join, SessionLease, Sessions};
use crate::stores::ui_stats;
use crate::theme::tone_color;

const HEADER_HEIGHT: Pixels = px(26.);
const ENTRY_HEIGHT: Pixels = px(44.);

/// Emitted once a connection is established; take it with [`Welcome::take_connected`].
pub struct WelcomeConnected;

enum Load<T> {
    Loading,
    Ready(T),
    Failed(ProviderError),
}

enum ActionState {
    Idle,
    Running(Arc<str>),
    Done(Result<String, String>),
}

struct ProviderPane {
    provider: Arc<dyn ClusterProvider>,
    status: Option<ProviderStatus>,
    entries: Load<Vec<ClusterEntry>>,
    action: ActionState,
    load_task: Option<Task<()>>,
    action_task: Option<Task<()>>,
}

enum Row {
    Header(SharedString),
    Entry { index: usize, ranges: Vec<Range<usize>> },
}

enum Options {
    None,
    Loading,
    Ready(Vec<ConnectOption>),
    Failed(String),
}

enum ConnectState {
    Idle,
    /// Waiting for the cluster's connect attempt, which other pickers may share. Dropping it
    /// (the last handle) cancels the attempt.
    Running {
        title: SharedString,
        attempt: Entity<ConnectAttempt>,
        _observe: Subscription,
    },
    Failed {
        error: ConnectError,
        target: ConnectTarget,
    },
}

pub struct Welcome {
    panes: Vec<ProviderPane>,
    active: usize,
    search: Entity<InputState>,
    rows: Vec<Row>,
    sizes: Rc<Vec<Size<Pixels>>>,
    scroll: VirtualListScrollHandle,
    /// Id of the selected entry of the active provider.
    selected: Option<Arc<str>>,
    options: Options,
    choices: HashMap<Arc<str>, Arc<str>>,
    options_task: Option<Task<()>>,
    /// Connect was asked for while the selected entry's options were still loading: it starts
    /// as soon as they are known, so it never carries another entry's choices.
    connect_when_ready: bool,
    /// "Sign in, then retry": the pane running the sign-in and the target to connect to once
    /// it succeeded. Dropped as soon as the user turns to something else.
    retry_after_action: Option<(usize, ConnectTarget)>,
    connect: ConnectState,
    connected: Option<SessionLease>,
    focus_handle: FocusHandle,
    /// Replaced together with the search field (see [`Welcome::rehome`]).
    search_subscription: Subscription,
}

impl EventEmitter<WelcomeConnected> for Welcome {}

impl Welcome {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let panes: Vec<ProviderPane> = cx
            .global::<Providers>()
            .0
            .providers()
            .iter()
            .map(|provider| ProviderPane {
                provider: provider.clone(),
                status: None,
                entries: Load::Loading,
                action: ActionState::Idle,
                load_task: None,
                action_task: None,
            })
            .collect();
        let last = Persist::get(cx).last.clone();
        let active =
            last.as_ref().and_then(|last| panes.iter().position(|p| p.provider.id() == last.provider)).unwrap_or(0);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search clusters…"));
        let search_subscription = Self::follow_search(&search, cx);
        let mut this = Self {
            panes,
            active,
            search,
            rows: Vec::new(),
            sizes: Rc::new(Vec::new()),
            scroll: VirtualListScrollHandle::new(),
            selected: None,
            options: Options::None,
            choices: HashMap::new(),
            options_task: None,
            connect_when_ready: false,
            retry_after_action: None,
            connect: ConnectState::Idle,
            connected: None,
            focus_handle: cx.focus_handle(),
            search_subscription,
        };
        for index in 0..this.panes.len() {
            this.reload(index, cx);
        }
        // Not focused here: the tab focuses it when (and if) it is the active one.
        this
    }

    fn follow_search(search: &Entity<InputState>, cx: &mut Context<Self>) -> Subscription {
        cx.subscribe(search, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_changed(cx);
            }
        })
    }

    /// The tab was moved to `window`: the search field is bound to the window it was created
    /// in, so it is made anew with the same text.
    pub fn rehome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.search.read(cx).value();
        self.search = cx.new(|cx| InputState::new(window, cx).placeholder("Search clusters…").default_value(text));
        self.search_subscription = Self::follow_search(&self.search, cx);
        cx.notify();
    }

    /// The cluster a connect is in flight to (for the tab's title).
    pub fn connecting_to(&self) -> Option<SharedString> {
        match &self.connect {
            ConnectState::Running { title, .. } => Some(title.clone()),
            _ => None,
        }
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.focus(window, cx));
    }

    /// The lease on the session the last successful connect attached to, once.
    pub fn take_connected(&mut self) -> Option<SessionLease> {
        self.connected.take()
    }

    /// The error of the last failed connect attempt, if it is still shown.
    pub fn connect_error(&self) -> Option<String> {
        match &self.connect {
            ConnectState::Failed { error, .. } => Some(error.to_string()),
            _ => None,
        }
    }

    /// Id of the selected cluster (self-test).
    pub(crate) fn selftest_selected(&self) -> Option<Arc<str>> {
        self.selected.clone()
    }

    /// Number of clusters listed for the current search (self-test).
    pub(crate) fn selftest_rows(&self) -> usize {
        self.rows.iter().filter(|row| matches!(row, Row::Entry { .. })).count()
    }

    /// No connect is running, failed or queued (self-test).
    pub(crate) fn selftest_idle(&self) -> bool {
        matches!(self.connect, ConnectState::Idle) && !self.connect_when_ready
    }

    fn pane(&self) -> Option<&ProviderPane> {
        self.panes.get(self.active)
    }

    fn entries(&self) -> &[ClusterEntry] {
        match self.pane().map(|p| &p.entries) {
            Some(Load::Ready(entries)) => entries,
            _ => &[],
        }
    }

    fn selected_entry(&self) -> Option<&ClusterEntry> {
        let id = self.selected.as_ref()?;
        self.entries().iter().find(|e| e.id == *id)
    }

    /// Fetches the provider's status and cluster list (never interactive).
    fn reload(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(pane) = self.panes.get_mut(index) else { return };
        let provider = pane.provider.clone();
        // A list that is shown stays while it is refreshed; a failure makes way for the spinner.
        if matches!(pane.entries, Load::Failed(_)) {
            pane.entries = Load::Loading;
            cx.notify();
        }
        pane.load_task = Some(cx.spawn(async move |this, cx| {
            let status = provider.status().await;
            this.update(cx, |this, cx| {
                this.panes[index].status = Some(status);
                cx.notify();
            })
            .ok();
            let entries = provider.list().await;
            this.update(cx, |this, cx| {
                this.panes[index].entries = match entries {
                    Ok(entries) => Load::Ready(entries),
                    Err(error) => Load::Failed(error),
                };
                if index == this.active {
                    this.entries_changed(cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn set_active(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index == self.active || index >= self.panes.len() {
            return;
        }
        self.active = index;
        self.clear_selection();
        self.retry_after_action = None;
        self.entries_changed(cx);
        self.focus_search(window, cx);
        cx.notify();
    }

    fn clear_selection(&mut self) {
        self.selected = None;
        self.options = Options::None;
        self.options_task = None;
        self.choices.clear();
        self.connect_when_ready = false;
    }

    /// The active provider's entries were (re)loaded: rebuild rows and restore the selection.
    fn entries_changed(&mut self, cx: &mut Context<Self>) {
        self.recompute_rows(cx);
        let still_there = self.selected_entry().is_some();
        if !still_there {
            self.clear_selection();
            let provider_id = self.pane().map(|p| p.provider.id());
            let last = Persist::get(cx).last.clone().filter(|last| Some(last.provider.as_str()) == provider_id);
            if let Some(last) = last
                && self.selected_row_of(&last.cluster).is_some()
            {
                self.select(last.cluster.as_str().into(), cx);
                return;
            }
        }
        self.select_first_if_unselected(cx);
    }

    /// The search text changed: the selection follows what is listed. With nothing listed
    /// nothing is selected, so `enter` cannot connect to a cluster that is not on screen.
    fn search_changed(&mut self, cx: &mut Context<Self>) {
        self.recompute_rows(cx);
        self.select_first_if_unselected(cx);
    }

    fn recompute_rows(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_string();
        let entries = self.entries();
        let mut rows = Vec::with_capacity(entries.len() + 8);
        if query.is_empty() {
            // Groups in order of first appearance; ungrouped entries first, without a header.
            let mut groups: Vec<&str> = Vec::new();
            for entry in entries {
                if !groups.contains(&&*entry.group) {
                    groups.push(&entry.group);
                }
            }
            groups.sort_by_key(|group| !group.is_empty());
            for group in groups {
                if !group.is_empty() {
                    rows.push(Row::Header(group.to_string().into()));
                }
                rows.extend(
                    entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| &*e.group == group)
                        .map(|(index, _)| Row::Entry { index, ranges: Vec::new() }),
                );
            }
        } else {
            let mut hits: Vec<(i32, usize, Vec<Range<usize>>)> = entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    let title = fuzzy_match(&query, &entry.title);
                    let other = [&entry.subtitle, &entry.search_text, &entry.group]
                        .into_iter()
                        .filter_map(|text| fuzzy_match(&query, text))
                        .map(|m| m.score - 8)
                        .max();
                    let score = title.as_ref().map(|m| m.score).into_iter().chain(other).max()?;
                    Some((score, index, title.map(|m| m.ranges.to_vec()).unwrap_or_default()))
                })
                .collect();
            hits.sort_by_key(|(score, index, _)| (std::cmp::Reverse(*score), *index));
            rows.extend(hits.into_iter().map(|(_, index, ranges)| Row::Entry { index, ranges }));
        }
        self.sizes = Rc::new(
            rows.iter()
                .map(|row| match row {
                    Row::Header(_) => size(px(0.), HEADER_HEIGHT),
                    Row::Entry { .. } => size(px(0.), ENTRY_HEIGHT),
                })
                .collect(),
        );
        self.rows = rows;
        cx.notify();
    }

    fn selected_row(&self) -> Option<usize> {
        self.selected_row_of(self.selected.as_ref()?)
    }

    /// The row showing the entry `id`, if the search has not filtered it out.
    fn selected_row_of(&self, id: &str) -> Option<usize> {
        let entries = self.entries();
        self.rows.iter().position(|row| matches!(row, Row::Entry { index, .. } if *entries[*index].id == *id))
    }

    /// Keeps the selection on a listed row: the first one when the selected entry is not
    /// listed (any more), none when nothing is listed.
    fn select_first_if_unselected(&mut self, cx: &mut Context<Self>) {
        if self.selected_row().is_some() {
            return;
        }
        let entries = self.entries();
        let first = self.rows.iter().find_map(|row| match row {
            Row::Entry { index, .. } => Some(entries[*index].id.clone()),
            Row::Header(_) => None,
        });
        match first {
            Some(id) => self.select(id, cx),
            None => {
                self.clear_selection();
                cx.notify();
            }
        }
    }

    /// The option choices last used for `id` with the active provider.
    fn remembered_choices(&self, id: &str, cx: &App) -> HashMap<Arc<str>, Arc<str>> {
        let Some(provider) = self.pane().map(|p| p.provider.id()) else { return HashMap::new() };
        let state = Persist::get(cx);
        state
            .last
            .iter()
            .chain(&state.recents)
            .find(|saved| saved.provider == provider && saved.cluster == id)
            .map(|saved| saved.choices.iter().map(|(k, v)| (k.as_str().into(), v.as_str().into())).collect())
            .unwrap_or_default()
    }

    /// Makes `id` the selected entry. Choices never carry over from another entry: they start
    /// from what was last used for this one and are completed when its options arrive.
    fn select(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        if self.selected.as_ref() != Some(&id) {
            self.choices = self.remembered_choices(&id, cx);
            self.connect_when_ready = false;
            self.selected = Some(id);
            self.load_options(cx);
        }
        cx.notify();
    }

    /// A selection made by the user (click, arrow keys), as opposed to one restored when a
    /// list loads: it also dismisses a connect failure and a queued "sign in, then retry",
    /// which belong to what the user was doing before.
    fn user_select(&mut self, id: Arc<str>, cx: &mut Context<Self>) {
        if matches!(self.connect, ConnectState::Failed { .. }) {
            self.connect = ConnectState::Idle;
        }
        self.retry_after_action = None;
        self.select(id, cx);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let entry_rows: Vec<usize> =
            self.rows.iter().enumerate().filter(|(_, row)| matches!(row, Row::Entry { .. })).map(|(i, _)| i).collect();
        if entry_rows.is_empty() {
            return;
        }
        let current = self.selected_row().and_then(|row| entry_rows.iter().position(|&r| r == row));
        let next = match current {
            None => 0,
            Some(pos) => (pos as isize + delta).clamp(0, entry_rows.len() as isize - 1) as usize,
        };
        if let Row::Entry { index, .. } = &self.rows[entry_rows[next]] {
            let id = self.entries()[*index].id.clone();
            self.user_select(id, cx);
            self.scroll.scroll_to_item(entry_rows[next], ScrollStrategy::Top);
        }
    }

    fn load_options(&mut self, cx: &mut Context<Self>) {
        let (Some(pane), Some(entry)) = (self.pane(), self.selected_entry().cloned()) else {
            self.options = Options::None;
            self.options_task = None;
            return;
        };
        let provider = pane.provider.clone();
        self.options = Options::Loading;
        self.options_task = Some(cx.spawn(async move |this, cx| {
            let result = provider.options(&entry).await;
            this.update(cx, |this, cx| {
                if this.selected.as_ref() != Some(&entry.id) {
                    return;
                }
                this.options = match result {
                    Ok(options) if options.is_empty() => {
                        this.choices.clear();
                        Options::None
                    }
                    Ok(options) => {
                        // Keep remembered choices that are still offered; default the rest.
                        this.choices = options
                            .iter()
                            .map(|option| {
                                let kept = this
                                    .choices
                                    .get(&option.key)
                                    .filter(|value| option.values.iter().any(|v| v.value == **value))
                                    .cloned();
                                (option.key.clone(), kept.unwrap_or_else(|| option.default.clone()))
                            })
                            .collect();
                        Options::Ready(options)
                    }
                    Err(error) => {
                        // Unknown options: connect with the provider's defaults, not with
                        // choices that may not apply to this entry.
                        this.choices.clear();
                        Options::Failed(error.to_string())
                    }
                };
                if std::mem::take(&mut this.connect_when_ready) && matches!(this.connect, ConnectState::Idle) {
                    this.connect_selected(cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Connects to the selected entry, which must be on screen. While its options are still
    /// loading the connect is queued until they are known.
    fn connect_selected(&mut self, cx: &mut Context<Self>) {
        if self.selected_row().is_none() {
            return;
        }
        let (Some(pane), Some(entry)) = (self.pane(), self.selected_entry().cloned()) else { return };
        if matches!(self.options, Options::Loading) {
            self.connect_when_ready = true;
            cx.notify();
            return;
        }
        let mut choices: Vec<(Arc<str>, Arc<str>)> = self.choices.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        choices.sort();
        let target = ConnectTarget::new(pane.provider.id(), entry, choices);
        self.connect_to(target, cx);
    }

    /// Starts connecting to `target` as chosen (also used for recents and `KUBOID_DEMO`): on a
    /// live cluster, other option choices re-target its session.
    pub fn connect_to(&mut self, target: ConnectTarget, cx: &mut Context<Self>) {
        self.connect_as(target, Join::Chosen, cx);
    }

    /// Brings a restored or reopened tab back to `target`'s cluster: whatever session is live
    /// or on its way for it is taken as it is, whatever choices the tab was saved with.
    pub fn resume_to(&mut self, target: ConnectTarget, cx: &mut Context<Self>) {
        self.connect_as(target, Join::Whatever, cx);
    }

    fn connect_as(&mut self, target: ConnectTarget, join: Join, cx: &mut Context<Self>) {
        if let Some(index) = self.panes.iter().position(|p| p.provider.id() == &*target.provider_id)
            && index != self.active
        {
            self.active = index;
            self.clear_selection();
            self.entries_changed(cx);
        }
        // A new attempt supersedes whatever was queued behind a sign-in or an options load.
        self.retry_after_action = None;
        self.connect_when_ready = false;
        let connecting = Sessions::connect(target.clone(), join, cx);
        self.follow(target, connecting, cx);
    }

    /// Shows the outcome of [`Sessions::connect`] for `target`: connected at once when the
    /// cluster is already live, otherwise the progress of its connect attempt.
    fn follow(&mut self, target: ConnectTarget, connecting: Connecting, cx: &mut Context<Self>) {
        match connecting {
            Connecting::Ready(lease) => self.finish_connect(lease, cx),
            Connecting::Pending(attempt) => self.follow_attempt(target.title.to_string().into(), attempt, cx),
        }
        cx.notify();
    }

    fn follow_attempt(&mut self, title: SharedString, attempt: Entity<ConnectAttempt>, cx: &mut Context<Self>) {
        let observe = cx.observe(&attempt, |this, attempt, cx| this.attempt_changed(&attempt, cx));
        self.connect = ConnectState::Running { title, attempt, _observe: observe };
        // It may have ended between being handed out and being observed.
        if let ConnectState::Running { attempt, .. } = &self.connect
            && !matches!(attempt.read(cx).state(), AttemptState::Running(_))
        {
            let attempt = attempt.clone();
            self.attempt_changed(&attempt, cx);
        }
    }

    fn finish_connect(&mut self, lease: SessionLease, cx: &mut Context<Self>) {
        let saved = lease.session().read(cx).target().to_saved();
        Persist::update(cx, |state| state.remember(saved));
        self.connect = ConnectState::Idle;
        self.connected = Some(lease);
        cx.emit(WelcomeConnected);
    }

    fn attempt_changed(&mut self, attempt: &Entity<ConnectAttempt>, cx: &mut Context<Self>) {
        if !matches!(&self.connect, ConnectState::Running { attempt: current, .. } if current == attempt) {
            return;
        }
        let (state, target) = {
            let attempt = attempt.read(cx);
            (attempt.state().clone(), attempt.target().clone())
        };
        match state {
            AttemptState::Running(_) => {}
            // Another picker asked for the same cluster with other options: this one waits
            // for that connect from here on.
            AttemptState::Superseded(newer) => {
                let title: SharedString = newer.read(cx).target().title.to_string().into();
                self.follow_attempt(title, newer, cx);
            }
            AttemptState::Connected => match Sessions::lease(&ClusterKey::of(&target), cx) {
                Some(lease) => self.finish_connect(lease, cx),
                None => self.connect = ConnectState::Idle,
            },
            // Quitting cancelled it: nothing to report.
            AttemptState::Failed(ConnectError::Cancelled) => self.connect = ConnectState::Idle,
            AttemptState::Failed(error) => self.connect = ConnectState::Failed { error, target },
        }
        cx.notify();
    }

    fn cancel_connect(&mut self, cx: &mut Context<Self>) {
        // Dropping the last handle on the attempt cancels it; the engine cleans up after itself.
        self.connect = ConnectState::Idle;
        cx.defer(Sessions::sweep);
        cx.notify();
    }

    /// Runs a provider action on explicit user request, then refreshes the provider. Returns
    /// false (and does nothing) while that provider is already running one.
    fn run_action(&mut self, index: usize, action: Arc<str>, cx: &mut Context<Self>) -> bool {
        let Some(pane) = self.panes.get_mut(index) else { return false };
        if matches!(pane.action, ActionState::Running(_)) {
            return false;
        }
        let provider = pane.provider.clone();
        pane.action = ActionState::Running(action.clone());
        pane.action_task = Some(cx.spawn(async move |this, cx| {
            let result = provider.run_action(&action).await;
            this.update(cx, |this, cx| {
                let ok = result.is_ok();
                this.panes[index].action = ActionState::Done(result.map_err(|error| error.to_string()));
                this.reload(index, cx);
                // A sign-in can take minutes. Retry only if the user is still waiting for
                // exactly that: nothing else was selected, started or switched to meanwhile.
                if let Some((_, target)) = this.retry_after_action.take_if(|(pane, _)| *pane == index)
                    && ok
                    && matches!(this.connect, ConnectState::Idle)
                {
                    this.connect_to(target, cx);
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
        true
    }

    /// The failed connect's "sign in, then retry": runs the sign-in on the provider the target
    /// belongs to and queues the retry. The failure stays up unless the sign-in really started.
    fn sign_in_then_retry(&mut self, action: Arc<str>, target: ConnectTarget, cx: &mut Context<Self>) {
        let Some(index) = self.pane_index(&target.provider_id) else { return };
        if self.run_action(index, action, cx) {
            self.connect = ConnectState::Idle;
            self.retry_after_action = Some((index, target));
            cx.notify();
        }
    }

    fn pane_index(&self, provider_id: &str) -> Option<usize> {
        self.panes.iter().position(|pane| pane.provider.id() == provider_id)
    }

    // ----- rendering -----

    fn render_tabs(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        (self.panes.len() > 1).then(|| {
            h_flex().gap_1().justify_center().children(self.panes.iter().enumerate().map(|(index, pane)| {
                Button::new(("provider-tab", index))
                    .label(pane.provider.name())
                    .small()
                    .ghost()
                    .selected(index == self.active)
                    .on_click(cx.listener(move |this, _, window, cx| this.set_active(index, window, cx)))
            }))
        })
    }

    fn render_status(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let index = self.active;
        let Some(pane) = self.pane() else { return div() };
        let (tone, text): (Tone, SharedString) = match pane.status.as_ref().map(|s| &s.state) {
            None => (Tone::Neutral, "Checking…".into()),
            Some(ProviderState::Ready { detail }) if detail.is_empty() => (Tone::Good, "Ready".into()),
            Some(ProviderState::Ready { detail }) => (Tone::Good, detail.to_string().into()),
            Some(ProviderState::ActionRequired { message }) => (Tone::Warn, message.to_string().into()),
            Some(ProviderState::Unavailable { reason }) => (Tone::Bad, reason.to_string().into()),
        };
        let running = match &pane.action {
            ActionState::Running(id) => Some(id.clone()),
            _ => None,
        };
        let actions: Vec<ProviderAction> = pane.status.as_ref().map(|s| s.actions.clone()).unwrap_or_default();
        let buttons = actions.into_iter().enumerate().map(|(i, action)| {
            let label: SharedString = if action.interactive {
                format!("{}…", action.label).into()
            } else {
                action.label.to_string().into()
            };
            let id = action.id.clone();
            Button::new(("provider-action", i))
                .label(label)
                .xsmall()
                .outline()
                .loading(running.as_ref() == Some(&action.id))
                .disabled(running.is_some())
                .when_interactive(action.interactive)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_action(index, id.clone(), cx);
                }))
        });
        let result = match &pane.action {
            ActionState::Done(Ok(line)) => {
                Some(div().text_xs().text_color(theme.success).child(SharedString::from(line.clone())))
            }
            ActionState::Done(Err(error)) => Some(error_text(error.clone(), cx)),
            _ => None,
        };
        v_flex()
            .gap_1p5()
            .child(
                div()
                    .text_xs()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(pane.provider.description())),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_center()
                    .flex_wrap()
                    .child(status_dot(tone, cx))
                    .child(div().text_xs().text_color(tone_color(tone, cx)).child(text))
                    .children(buttons)
                    .child(
                        Button::new("reload-clusters")
                            .icon(IconName::RefreshCw)
                            .xsmall()
                            .ghost()
                            .tooltip("Reload the cluster list")
                            .on_click(cx.listener(move |this, _, _, cx| this.reload(index, cx))),
                    ),
            )
            .children(result)
    }

    fn render_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let Some(pane) = self.pane() else {
            return empty_state(IconName::Inbox, "No cluster providers", "This build has no providers enabled.", cx)
                .into_any_element();
        };
        let unavailable = match pane.status.as_ref().map(|s| &s.state) {
            Some(ProviderState::Unavailable { reason }) => Some(reason.to_string()),
            _ => None,
        };
        match &pane.entries {
            Load::Loading => {
                div().size_full().flex().items_center().justify_center().child(spinner()).into_any_element()
            }
            Load::Failed(error) => {
                let detail = unavailable.unwrap_or_else(|| error.to_string());
                empty_state(IconName::TriangleAlert, format!("{} is unavailable", pane.provider.name()), detail, cx)
                    .child(self.reload_button(cx))
                    .into_any_element()
            }
            Load::Ready(entries) if entries.is_empty() => {
                let detail = unavailable.unwrap_or_else(|| pane.provider.description().to_string());
                let title =
                    if pane.provider.id() == "kubeconfig" { "No kubeconfig contexts found" } else { "No clusters" };
                empty_state(IconName::Inbox, title, detail, cx).child(self.reload_button(cx)).into_any_element()
            }
            Load::Ready(_) if self.rows.is_empty() => {
                empty_state(IconName::Search, "No matching clusters", "Try a different search.", cx).into_any_element()
            }
            Load::Ready(_) => v_virtual_list(cx.entity(), "clusters", self.sizes.clone(), |this, range, _, cx| {
                range.map(|row| this.render_row(row, cx)).collect::<Vec<_>>()
            })
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element(),
        }
    }

    /// Fetches the active provider's status and list again (a kubeconfig fixed meanwhile, a
    /// cluster added since the app started).
    fn reload_button(&self, cx: &Context<Self>) -> Button {
        let index = self.active;
        Button::new("reload-list")
            .label("Reload")
            .icon(IconName::RefreshCw)
            .small()
            .outline()
            .on_click(cx.listener(move |this, _, _, cx| this.reload(index, cx)))
    }

    fn render_row(&self, row: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme();
        match self.rows.get(row) {
            None => div().into_any_element(),
            Some(Row::Header(label)) => h_flex()
                .h(HEADER_HEIGHT)
                .px_2()
                .items_end()
                .pb_1()
                .child(section_label(label.clone(), cx))
                .into_any_element(),
            Some(Row::Entry { index, ranges }) => {
                let Some(entry) = self.entries().get(*index) else { return div().into_any_element() };
                let selected = self.selected.as_ref() == Some(&entry.id);
                let id = entry.id.clone();
                list_row(("cluster", row), selected, cx)
                    .h(ENTRY_HEIGHT - px(2.))
                    .mb(px(2.))
                    .px_2()
                    .gap_3()
                    .child(avatar(&entry.id, px(28.)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(highlighted(entry.title.to_string(), ranges)),
                                    )
                                    .children(
                                        entry.tags.iter().map(|tag| tone_badge(tag.to_string(), Tone::Neutral, cx)),
                                    ),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(entry.subtitle.to_string())),
                            ),
                    )
                    .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                        this.user_select(id.clone(), cx);
                        if event.click_count() >= 2 {
                            this.connect_selected(cx);
                        }
                    }))
                    .into_any_element()
            }
        }
    }

    fn render_options(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let theme = cx.theme();
        match &self.options {
            Options::None => None,
            Options::Loading => Some(h_flex().justify_center().child(spinner()).into_any_element()),
            Options::Failed(error) => Some(error_text(error.clone(), cx).into_any_element()),
            Options::Ready(options) => Some(
                v_flex()
                    .gap_1p5()
                    .children(options.iter().enumerate().map(|(oi, option)| {
                        let chosen = self.choices.get(&option.key).unwrap_or(&option.default).clone();
                        let warning = option
                            .values
                            .iter()
                            .find(|v| v.value == chosen)
                            .map(|v| v.warning.clone())
                            .filter(|w| !w.is_empty());
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_start()
                                    .child(
                                        div()
                                            .w(px(110.))
                                            .flex_none()
                                            .pt_0p5()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(SharedString::from(option.label.to_string())),
                                    )
                                    .child(h_flex().flex_1().flex_wrap().gap_1().children(
                                        option.values.iter().enumerate().map(|(vi, value)| {
                                            let key = option.key.clone();
                                            let val = value.value.clone();
                                            let is_chosen = value.value == chosen;
                                            let button = Button::new(("option", oi * 1000 + vi))
                                                .label(SharedString::from(value.label.to_string()))
                                                .xsmall()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.choices.insert(key.clone(), val.clone());
                                                    cx.notify();
                                                }));
                                            if is_chosen { button.primary() } else { button.outline() }
                                        }),
                                    )),
                            )
                            .children(warning.map(|warning| {
                                h_flex()
                                    .pl(px(118.))
                                    .gap_1()
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .child(Icon::new(IconName::TriangleAlert).xsmall())
                                    .child(SharedString::from(warning.to_string()))
                            }))
                    }))
                    .into_any_element(),
            ),
        }
    }

    fn render_footer(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        match &self.connect {
            ConnectState::Idle => {
                let queued =
                    self.retry_after_action.as_ref().map(|(_, target)| {
                        div().text_xs().text_center().text_color(theme.muted_foreground).child(SharedString::from(
                            format!("Connecting to {} once you have signed in", target.title),
                        ))
                    });
                v_flex()
                    .gap_1p5()
                    .children(queued)
                    .child(
                        h_flex().justify_center().child(
                            Button::new("connect")
                                .label("Connect")
                                .icon(IconName::ArrowRight)
                                .primary()
                                .loading(self.connect_when_ready)
                                .disabled(self.selected_row().is_none())
                                .tooltip("Connect to the selected cluster (enter)")
                                .on_click(cx.listener(|this, _, _, cx| this.connect_selected(cx))),
                        ),
                    )
                    .into_any_element()
            }
            ConnectState::Running { title, attempt, .. } => h_flex()
                .justify_center()
                .gap_3()
                .child(spinner())
                .child(
                    v_flex()
                        .child(div().text_sm().child(SharedString::from(match attempt.read(cx).state() {
                            AttemptState::Running(stage) => stage.label(),
                            _ => "Connecting…",
                        })))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(title.clone())),
                )
                .child(
                    Button::new("cancel-connect")
                        .label("Cancel")
                        .small()
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_connect(cx))),
                )
                .into_any_element(),
            ConnectState::Failed { error, target } => {
                let retry = target.clone();
                // The sign-in belongs to the provider of the failed target, whichever tab is
                // shown by now.
                let pane = self.pane_index(&target.provider_id).and_then(|index| self.panes.get(index));
                let auth = error.auth_action().zip(pane).map(|(action, pane)| {
                    let label = pane
                        .status
                        .as_ref()
                        .and_then(|s| s.actions.iter().find(|a| a.id == action))
                        .map_or_else(|| "Sign in".to_string(), |a| a.label.to_string());
                    let busy = matches!(pane.action, ActionState::Running(_));
                    let target = target.clone();
                    Button::new("auth-then-retry")
                        .label(SharedString::from(format!("{label}…, then retry")))
                        .small()
                        .primary()
                        .loading(busy)
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.sign_in_then_retry(action.clone(), target.clone(), cx);
                        }))
                });
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(SharedString::from(format!("Could not connect to {}", target.title))),
                    )
                    .child(error_text(error.to_string(), cx))
                    .child(
                        h_flex()
                            .gap_2()
                            .children(auth)
                            .child(
                                Button::new("retry")
                                    .label("Retry")
                                    .small()
                                    .outline()
                                    .on_click(cx.listener(move |this, _, _, cx| this.connect_to(retry.clone(), cx))),
                            )
                            .child(Button::new("dismiss").label("Dismiss").small().ghost().on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.connect = ConnectState::Idle;
                                    cx.notify();
                                },
                            ))),
                    )
                    .into_any_element()
            }
        }
    }
}

/// Marks buttons whose action may open a browser.
trait WhenInteractive {
    fn when_interactive(self, interactive: bool) -> Self;
}

impl WhenInteractive for Button {
    fn when_interactive(self, interactive: bool) -> Self {
        if interactive {
            self.icon(IconName::ExternalLink).tooltip("Opens a browser or needs you to approve")
        } else {
            self
        }
    }
}

impl Focusable for Welcome {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Welcome {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui_stats::count_render();
        let theme = cx.theme();
        let busy = matches!(self.connect, ConnectState::Running { .. });
        v_flex()
            .id("welcome")
            .key_context(LIST_NAV_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| {
                if matches!(this.connect, ConnectState::Idle) {
                    this.connect_selected(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                if matches!(this.connect, ConnectState::Running { .. }) {
                    this.cancel_connect(cx);
                } else if !this.search.read(cx).value().is_empty() {
                    this.search.update(cx, |search, cx| search.set_value("", window, cx));
                    this.search_changed(cx);
                }
            }))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                v_flex().flex_1().min_h_0().items_center().px_6().pb_6().child(
                    v_flex()
                        .w_full()
                        .max_w(px(580.))
                        .flex_1()
                        .min_h_0()
                        .gap_3()
                        .child(h_flex().justify_center().gap_3().pt_2().child(app_icon().size(px(64.))).child(
                            v_flex().child(div().text_2xl().font_weight(FontWeight::BOLD).child("Kuboid")).child(
                                div().text_sm().text_color(theme.muted_foreground).child("Select a cluster to manage"),
                            ),
                        ))
                        .children(self.render_tabs(cx))
                        .child(self.render_status(cx))
                        .child(
                            Input::new(&self.search)
                                .cleanable(true)
                                .prefix(Icon::new(IconName::Search).small())
                                .disabled(busy),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_h(px(120.))
                                .border_1()
                                .border_color(theme.border)
                                .rounded(theme.radius)
                                .p_1()
                                .child(self.render_list(cx)),
                        )
                        .children(self.render_options(cx))
                        .child(self.render_footer(cx)),
                ),
            )
    }
}
