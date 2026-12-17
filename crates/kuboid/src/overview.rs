//! The cluster overview (dashboard) pane: one health card per well-known kind, counted from the
//! shared table stores, plus the most recent warning events.
//!
//! Cost model: `render` compares each card's `(store, generation, columns, namespace epoch)` key
//! with the one it last summarised and recounts only the cards whose key moved. A recount is one
//! pass over that store's rows with no allocation; stores notify at most once per frame, so a
//! card is recounted at most once per frame.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EntityId, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, ElementExt as _, IconName, Sizable as _, h_flex, v_flex};
use kuboid_core::dashboard::{self, CardSummary, Classifier, DashboardCard, StateDef, Tone, UNKNOWN_STATE};
use kuboid_core::format::age_refresh_interval;
use kuboid_core::model::TableModel;
use kuboid_core::types::{
    ApiError, ApiErrorKind, Cell, ObjectRef, ResourceType, Scope, TableQuery, TypeKey, WatchStatus,
};

use crate::actions::{Confirm, SelectNext, SelectPrev};
use crate::components::{
    LinkClick as _, age_text, empty_state, group_digits, list_row, mono, now_unix, section_label, spinner, tooltip,
};
use crate::nav::{ConnState, Involved, Navigator, PaneStatus, Route, TableParams, involved_object};
use crate::selftest::{OverviewSelfTest, OverviewSnapshot};
use crate::session_state::{ClusterSession, SessionEvent};
use crate::stores::{TableSource, ui_stats};
use crate::theme::tone_color;

const MIN_CARD_WIDTH: Pixels = px(260.);
const GRID_GAP: Pixels = px(12.);
const MIN_COLUMNS: u16 = 2;
const MAX_COLUMNS: u16 = 5;
const MAX_WARNINGS: usize = 20;
/// While staggering the initial lists: how often, and how many times, to check whether the store
/// acquired last has produced something before starting the next one regardless.
const STAGGER_POLL: Duration = Duration::from_millis(25);
const STAGGER_POLLS: usize = 12;
const MAX_AGE_TICK: Duration = Duration::from_secs(10);

/// What a store's summary was computed from: the store, its row and column generations, and the
/// namespace-selection epoch.
type Seen = (EntityId, u64, u64, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Card(usize),
    Events,
}

/// An acquired store and the observation that keeps this pane repainting with it.
struct Live {
    source: TableSource,
    _observe: Subscription,
}

struct Card {
    def: &'static DashboardCard,
    ty: ResourceType,
    focus: FocusHandle,
    /// `None` until the staggered loader reaches this card.
    live: Option<Live>,
    summary: CardSummary,
    /// Bound to the column layout identified by `(store, columns generation)`.
    classifier: Option<((EntityId, u64), Classifier)>,
    seen: Option<Seen>,
}

struct Warning {
    /// Name of the event itself.
    event: Arc<str>,
    time: Option<i64>,
    namespace: Option<Arc<str>>,
    /// `kind/name`, as the events table prints it.
    object: SharedString,
    reason: SharedString,
    message: SharedString,
}

struct Feed {
    ty: ResourceType,
    live: Option<Live>,
    /// Newest first, at most [`MAX_WARNINGS`].
    warnings: Vec<Warning>,
    /// Warnings passing the namespace filter, including those not shown.
    total: usize,
    /// Reused `(time, row index)` buffer of the top-N selection.
    scratch: Vec<(i64, u32)>,
    seen: Option<Seen>,
}

enum CardState<'a> {
    /// No rows to show yet: not acquired, or the first list has produced nothing so far.
    Waiting,
    Retrying(&'a ApiError),
    NoAccess(Option<SharedString>),
    Failed(&'a ApiError),
    Counts {
        loading: bool,
    },
}

#[derive(Clone, Copy)]
enum Move {
    Up,
    Down,
    Left,
    Right,
}

pub struct OverviewView {
    session: Entity<ClusterSession>,
    nav: Navigator,
    focus_handle: FocusHandle,
    scroll: gpui::ScrollHandle,
    cards: Vec<Card>,
    feed: Option<Feed>,
    /// Bumped when the namespace selection changes, invalidating every summary.
    namespace_epoch: u64,
    /// Grid columns, from the width measured in the previous frame.
    columns: u16,
    _loader: Task<()>,
    _ticker: Task<()>,
    _session: Subscription,
}

impl OverviewView {
    pub fn new(session: Entity<ClusterSession>, nav: Navigator, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(&session, |this, _, event: &SessionEvent, cx| match event {
            SessionEvent::NamespacesChanged => this.namespaces_changed(cx),
            SessionEvent::TypesChanged => this.rebuild(cx),
            _ => {}
        });
        // Ages in the warnings list tick; one coarse timer for the soonest change.
        let ticker = cx.spawn(async move |this, cx| {
            while let Ok(wait) = this.update(cx, |this, cx| {
                cx.notify();
                this.next_age_tick()
            }) {
                cx.background_executor().timer(wait).await;
            }
        });
        // The pane's width is unknown until it has been laid out once: guess from the window.
        let columns = columns_for(window.viewport_size().width - px(280.));
        let mut this = Self {
            session,
            nav,
            focus_handle: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
            cards: Vec::new(),
            feed: None,
            namespace_epoch: 0,
            columns,
            _loader: Task::ready(()),
            _ticker: ticker,
            _session: subscription,
        };
        this.rebuild(cx);
        this
    }

    /// Read by the workspace's status bar on every render: O(cards).
    pub fn pane_status(&self, cx: &App) -> PaneStatus {
        let mut status = PaneStatus::default();
        let lives = self.cards.iter().map(|card| &card.live).chain(self.feed.iter().map(|feed| &feed.live));
        for live in lives.flatten() {
            let watch = live.source.store().read(cx).status();
            let error = match watch {
                // Not being allowed to list a type is a steady state, shown on its card.
                WatchStatus::Failed(error) if error.kind == ApiErrorKind::Forbidden => continue,
                WatchStatus::Failed(error) | WatchStatus::Retrying { error, .. } => Some(error),
                _ => None,
            };
            status.state = status.state.merge(ConnState::of(watch));
            if status.detail.is_none() {
                status.detail = error.map(|error| error.message.clone().into());
            }
        }
        status
    }

    // ----- data -----

    /// (Re)creates the cards for the discovered types and starts acquiring their stores: warm
    /// ones at once, the rest one after another, cheapest first, so the first cards fill in
    /// immediately instead of queueing behind the pod list.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        self.cards = dashboard::cards()
            .iter()
            .filter_map(|def| {
                let ty = session.type_by_key(&def.ty).filter(|ty| ty.listable())?.clone();
                Some(Card {
                    def,
                    ty,
                    focus: cx.focus_handle().tab_stop(true),
                    live: None,
                    summary: CardSummary::default(),
                    classifier: None,
                    seen: None,
                })
            })
            .collect();
        self.feed = session.type_by_key(&TypeKey::new("", "v1", "events")).filter(|ty| ty.listable()).map(|ty| Feed {
            ty: ty.clone(),
            live: None,
            warnings: Vec::new(),
            total: 0,
            scratch: Vec::new(),
            seen: None,
        });

        let mut order: Vec<(u8, Slot)> =
            self.cards.iter().enumerate().map(|(ix, card)| (load_rank(&card.ty), Slot::Card(ix))).collect();
        order.extend(self.feed.iter().map(|feed| (load_rank(&feed.ty), Slot::Events)));
        order.sort_by_key(|(rank, _)| *rank);

        let registry = self.session.read(cx).registry().clone();
        let mut cold = Vec::new();
        for (_, slot) in order {
            let query = slot_query(slot);
            let warm = self
                .slot_type(slot)
                .is_some_and(|ty| registry.read(cx).peek_query(&ty.key, &Scope::All, &query).is_some());
            if warm {
                self.acquire(slot, cx);
            } else {
                cold.push(slot);
            }
        }
        self._loader = cx.spawn(async move |this, cx| {
            for slot in cold {
                if this.update(cx, |this, cx| this.acquire(slot, cx)).is_err() {
                    return;
                }
                for _ in 0..STAGGER_POLLS {
                    cx.background_executor().timer(STAGGER_POLL).await;
                    match this.update(cx, |this, cx| this.settled(slot, cx)) {
                        Ok(false) => {}
                        Ok(true) => break,
                        Err(_) => return,
                    }
                }
            }
        });
        cx.notify();
    }

    fn slot_type(&self, slot: Slot) -> Option<&ResourceType> {
        match slot {
            Slot::Card(ix) => self.cards.get(ix).map(|card| &card.ty),
            Slot::Events => self.feed.as_ref().map(|feed| &feed.ty),
        }
    }

    fn live_mut(&mut self, slot: Slot) -> Option<&mut Option<Live>> {
        match slot {
            Slot::Card(ix) => self.cards.get_mut(ix).map(|card| &mut card.live),
            Slot::Events => self.feed.as_mut().map(|feed| &mut feed.live),
        }
    }

    fn acquire(&mut self, slot: Slot, cx: &mut Context<Self>) {
        let Some(ty) = self.slot_type(slot).cloned() else { return };
        let source = TableSource::with_query(&self.session, &ty, slot_query(slot), cx);
        let observe = cx.observe(source.store(), move |this, _, cx| this.store_changed(slot, cx));
        if let Some(live) = self.live_mut(slot) {
            *live = Some(Live { source, _observe: observe });
        }
        cx.notify();
    }

    /// The slot's store has something to show (rows, a completed list or a failure).
    fn settled(&mut self, slot: Slot, cx: &App) -> bool {
        let Some(Some(live)) = self.live_mut(slot) else { return true };
        let store = live.source.store().read(cx);
        !store.model().is_empty() || store.model().has_loaded() || store.failure().is_some()
    }

    fn store_changed(&mut self, slot: Slot, cx: &mut Context<Self>) {
        if let Some(Some(live)) = self.live_mut(slot)
            && live.source.reconcile(cx)
        {
            live._observe = cx.observe(live.source.store(), move |this, _, cx| this.store_changed(slot, cx));
        }
        cx.notify();
    }

    /// Starts the slot's failed watch again.
    fn retry(&mut self, slot: Slot, cx: &mut Context<Self>) {
        if let Some(Some(live)) = self.live_mut(slot) {
            live.source.retry(cx);
        }
        self.store_changed(slot, cx);
    }

    fn namespaces_changed(&mut self, cx: &mut Context<Self>) {
        self.namespace_epoch += 1;
        for ix in 0..self.cards.len() {
            self.store_changed(Slot::Card(ix), cx);
        }
        self.store_changed(Slot::Events, cx);
    }

    /// Recounts whatever changed since the last frame. O(cards) when nothing did.
    fn refresh(&mut self, cx: &App) {
        let epoch = self.namespace_epoch;
        for card in &mut self.cards {
            let Some(live) = &card.live else { continue };
            let store = live.source.store();
            let model = store.read(cx).model();
            let seen = (store.entity_id(), model.generation(), model.columns_generation(), epoch);
            if card.seen == Some(seen) {
                continue;
            }
            card.seen = Some(seen);
            let layout = (seen.0, seen.2);
            let classifier = match card.classifier {
                Some((key, classifier)) if key == layout => classifier,
                _ => {
                    let classifier = card.def.classifier(model.columns());
                    card.classifier = Some((layout, classifier));
                    classifier
                }
            };
            let filter = live.source.namespace_filter(cx);
            summarize(model, &classifier, filter.as_deref(), card.def.states.len(), &mut card.summary);
            ui_stats::count_view_recompute();
        }
        if let Some(feed) = &mut self.feed
            && let Some(live) = &feed.live
        {
            let store = live.source.store();
            let model = store.read(cx).model();
            let seen = (store.entity_id(), model.generation(), model.columns_generation(), epoch);
            if feed.seen != Some(seen) {
                feed.seen = Some(seen);
                let filter = live.source.namespace_filter(cx);
                feed.total = recent_warnings(model, filter.as_deref(), &mut feed.scratch, &mut feed.warnings);
                ui_stats::count_view_recompute();
            }
        }
    }

    /// How long the ages shown in the warnings list stay valid. Capped, because the list this
    /// was computed from may be replaced before the timer fires.
    fn next_age_tick(&self) -> Duration {
        let now = now_unix();
        self.feed
            .iter()
            .flat_map(|feed| &feed.warnings)
            .filter_map(|warning| warning.time)
            .map(|time| age_refresh_interval(now - time))
            .min()
            .unwrap_or(MAX_AGE_TICK)
            .clamp(Duration::from_secs(1), MAX_AGE_TICK)
    }

    // ----- navigation -----

    /// Opens the card's table; with `state`, pre-filled with that state as the search text when
    /// the table prints it verbatim in its Status column (so the search can only narrow to rows
    /// that exist).
    fn open_card(&self, ix: usize, state: Option<&'static str>, cx: &mut App) {
        let Some(card) = self.cards.get(ix) else { return };
        let search = state.filter(|state| {
            card.live.as_ref().is_some_and(|live| {
                let model = live.source.store().read(cx).model();
                model.column_index("Status").is_some_and(|column| {
                    model.rows().iter().any(|row| row.cells.get(column).and_then(Cell::as_text) == Some(state))
                })
            })
        });
        match search {
            // States are printed in the Status column, which only an all-columns search matches.
            Some(state) => self.nav.open_table_matching(card.ty.key.clone(), state.into(), cx),
            None => self.nav.open_table(card.ty.key.clone(), None, cx),
        }
    }

    /// Opens the object a warning is about, or the events table when it cannot be resolved.
    /// A kind served by several API groups is resolved through the event itself.
    fn open_warning(&self, ix: usize, cx: &mut App) {
        let Some(feed) = &self.feed else { return };
        let Some(warning) = feed.warnings.get(ix) else { return };
        let types = self.session.read(cx).types().clone();
        match involved_object(&types, &warning.object, warning.namespace.as_ref()) {
            Involved::Object(object) => self.nav.open_object(object, cx),
            Involved::Ambiguous => {
                let event = ObjectRef {
                    ty: feed.ty.key.clone(),
                    namespace: warning.namespace.clone(),
                    name: warning.event.clone(),
                };
                self.nav.open_involved(event, None, cx);
            }
            Involved::Unknown => self.nav.open_table(feed.ty.key.clone(), None, cx),
        }
    }

    fn move_focus(&mut self, direction: Move, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.cards.len();
        if count == 0 {
            return;
        }
        let columns = usize::from(self.columns.max(1));
        let next = match self.cards.iter().position(|card| card.focus.is_focused(window)) {
            None => 0,
            Some(current) => match direction {
                Move::Up => current.checked_sub(columns).unwrap_or(current),
                Move::Down => Some(current + columns).filter(|next| *next < count).unwrap_or(current),
                Move::Left => current.saturating_sub(1),
                Move::Right => (current + 1).min(count - 1),
            },
        };
        window.focus(&self.cards[next].focus, cx);
        cx.notify();
    }

    // ----- rendering -----

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let state = self.session.read(cx);
        let session = state.session();
        let version = session.server_version().git_version.clone();
        let facts = [session.display_name().clone(), session.detail().clone(), version];
        let facts = facts.iter().filter(|fact| !fact.is_empty()).map(|fact| &**fact).collect::<Vec<_>>().join("  ·  ");
        // The namespace selector is the window's (title bar); the header only says what the
        // counts below cover while a selection is active.
        let covers: Option<SharedString> = state.selected_namespaces().map(|selected| {
            match state.single_selected_namespace() {
                Some(only) => format!("Counting namespace {only} · cluster-scoped kinds in full"),
                None => format!("Counting {} namespaces · cluster-scoped kinds in full", selected.len()),
            }
            .into()
        });
        h_flex()
            .items_end()
            .justify_between()
            .gap_4()
            .child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Resource status"))
                    .child(
                        div().truncate().text_xs().text_color(theme.muted_foreground).child(SharedString::from(facts)),
                    ),
            )
            .children(covers.map(|covers| {
                div().flex_none().max_w(px(420.)).truncate().text_xs().text_color(theme.muted_foreground).child(covers)
            }))
    }

    fn render_card(&self, ix: usize, card: &Card, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, border, ring, hover, track) =
            (theme.muted_foreground, theme.border, theme.ring, theme.list_hover, theme.muted);
        let state = card.state(cx);

        let total = match &state {
            CardState::Counts { loading } => h_flex()
                .gap_1p5()
                .child(SharedString::from(format!("Total: {}", group_digits(card.summary.total))))
                .children(loading.then(spinner)),
            CardState::Waiting | CardState::Retrying(_) => h_flex().gap_1p5().child("Total: …").child(spinner()),
            CardState::NoAccess(_) | CardState::Failed(_) => h_flex(),
        };
        let header = h_flex()
            .justify_between()
            .gap_2()
            .child(div().min_w_0().truncate().text_sm().font_weight(FontWeight::SEMIBOLD).child(card.def.title))
            .child(total.flex_none().text_xs().text_color(muted));

        let bar = h_flex().h(px(20.)).w_full().flex_none().rounded(px(4.)).overflow_hidden().gap(px(1.)).bg(track);
        let note = |text: SharedString| div().text_xs().text_color(muted).child(text);
        let body = match state {
            CardState::Counts { loading } => {
                let segments = card.summary.segments(card.def);
                let legend = card.summary.segments(card.def).enumerate().map(|(seg, (def, count))| {
                    let name = def.name;
                    h_flex()
                        .id(("legend", seg))
                        .gap_1p5()
                        .px_1()
                        .rounded(px(4.))
                        .text_xs()
                        .hover(move |style| style.bg(hover))
                        .child(div().size(px(8.)).flex_none().rounded_full().bg(state_color(def, cx)))
                        .child(SharedString::from(group_digits(count)))
                        .child(div().text_color(muted).child(name))
                        .tooltip(tooltip(format!("Show {} in the table", name)))
                        .on_link_click(
                            &self.nav,
                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.open_card(ix, Some(name), cx);
                            }),
                        )
                });
                let empty = (card.summary.total == 0 && !loading).then(|| {
                    let filtered = card.ty.namespaced && self.session.read(cx).selected_namespaces().is_some();
                    note(if filtered { "None in the selected namespaces".into() } else { "None".into() })
                });
                v_flex()
                    .gap_2()
                    .child(bar.children(segments.enumerate().map(|(seg, (def, count))| {
                        div()
                            .id(("segment", seg))
                            .h_full()
                            .flex_grow(count as f32)
                            .flex_basis(px(0.))
                            .min_w(px(3.))
                            .bg(state_color(def, cx))
                            .tooltip(tooltip(format!("{}: {}", def.name, group_digits(count))))
                    })))
                    .child(v_flex().items_start().children(legend).children(empty))
            }
            CardState::Waiting => v_flex().gap_2().child(bar),
            CardState::Retrying(error) => v_flex().gap_2().child(bar).child(
                div()
                    .id("retrying")
                    .truncate()
                    .text_xs()
                    .text_color(tone_color(Tone::Warn, cx))
                    .child("Retrying…")
                    .tooltip(tooltip(error.message.clone())),
            ),
            CardState::NoAccess(hint) => v_flex().gap_2().child(bar).child(
                div().id("no-access").child(note("No access".into())).tooltip(tooltip(
                    hint.unwrap_or_else(|| format!("You are not allowed to list {}.", card.ty.key.plural).into()),
                )),
            ),
            CardState::Failed(error) => {
                // A failed watch has stopped for good: a missing type needs fresh discovery,
                // anything else is worth another try.
                let missing = error.kind == ApiErrorKind::NotFound;
                let retry = Button::new("retry")
                    .label(if missing { "Refresh API resources" } else { "Retry" })
                    .xsmall()
                    .outline()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if missing {
                            this.session.update(cx, |session, cx| session.refresh_discovery(cx));
                        } else {
                            this.retry(Slot::Card(ix), cx);
                        }
                    }));
                v_flex()
                    .gap_2()
                    .items_start()
                    .child(
                        div()
                            .id("error")
                            .w_full()
                            .truncate()
                            .text_xs()
                            .text_color(tone_color(Tone::Bad, cx))
                            .child(SharedString::from(error.message.clone()))
                            .tooltip(tooltip(error.message.clone())),
                    )
                    .child(retry)
            }
        };

        v_flex()
            .id(("overview-card", ix))
            .track_focus(&card.focus)
            .min_w_0()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .border_1()
            .border_color(border)
            .hover(move |style| style.bg(hover.opacity(0.5)))
            .focus(move |style| style.border_color(ring))
            .on_link_click(&self.nav, cx.listener(move |this, _: &ClickEvent, _, cx| this.open_card(ix, None, cx)))
            .on_action(cx.listener(move |this, _: &Confirm, _, cx| this.open_card(ix, None, cx)))
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_warnings(&self, feed: &Feed, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, warn) = (theme.muted_foreground, tone_color(Tone::Warn, cx));
        let store = feed.live.as_ref().map(|live| live.source.store().read(cx));
        let count = (feed.total > feed.warnings.len())
            .then(|| SharedString::from(format!("Latest {} of {}", feed.warnings.len(), group_digits(feed.total))));
        let header = h_flex()
            .gap_2()
            .child(section_label("Recent warnings", cx))
            .children(count.map(|count| div().text_xs().text_color(muted).child(count)))
            .child(div().flex_1())
            // A button hears only the left button: the middle click is taken around it.
            .child(
                div()
                    .id("all-events-link")
                    .on_middle_click(cx.listener(|this, disposition, _, cx| {
                        if let Some(feed) = &this.feed {
                            let route = Route::Table(feed.ty.key.clone());
                            this.nav.open_in(route, TableParams::default(), *disposition, cx);
                        }
                    }))
                    .child(Button::new("all-events").label("All events").xsmall().ghost().on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(feed) = &this.feed {
                                this.nav.open_table(feed.ty.key.clone(), None, cx);
                            }
                        },
                    ))),
            );

        let note = |text: SharedString| div().px_2().text_xs().text_color(muted).child(text).into_any_element();
        let body = match store {
            _ if !feed.warnings.is_empty() => {
                let now = now_unix();
                let family = mono(cx);
                v_flex()
                    .children(feed.warnings.iter().enumerate().map(|(ix, warning)| {
                        let object: SharedString = match &warning.namespace {
                            Some(namespace) => format!("{namespace}/{}", warning.object).into(),
                            None => warning.object.clone(),
                        };
                        list_row(("warning", ix), false, cx)
                            .h(px(26.))
                            .px_2()
                            .gap_3()
                            .text_xs()
                            .child(age_text("age", warning.time, now).w(px(56.)).flex_none().text_color(muted))
                            .child(div().w(px(280.)).flex_none().truncate().font_family(family.clone()).child(object))
                            .child(
                                div().w(px(150.)).flex_none().truncate().text_color(warn).child(warning.reason.clone()),
                            )
                            .child(div().flex_1().min_w_0().truncate().text_color(muted).child(warning.message.clone()))
                            .tooltip(tooltip(warning.message.clone()))
                            .on_link_click(
                                &self.nav,
                                cx.listener(move |this, _: &ClickEvent, _, cx| this.open_warning(ix, cx)),
                            )
                    }))
                    .into_any_element()
            }
            None => h_flex().px_2().child(spinner()).into_any_element(),
            Some(store) => match store.status() {
                WatchStatus::Failed(error) if error.kind == ApiErrorKind::Forbidden => {
                    note("No access to events".into())
                }
                WatchStatus::Failed(error) => note(error.message.clone().into()),
                _ if !store.model().has_loaded() => h_flex().px_2().child(spinner()).into_any_element(),
                _ if self.session.read(cx).selected_namespaces().is_some() => {
                    note("No warnings in the selected namespaces".into())
                }
                _ => note("No warnings".into()),
            },
        };
        v_flex().gap_1().child(header).child(body)
    }
}

impl Card {
    fn state<'a>(&'a self, cx: &'a App) -> CardState<'a> {
        let Some(live) = &self.live else { return CardState::Waiting };
        let store = live.source.store().read(cx);
        let model = store.model();
        match store.status() {
            WatchStatus::Failed(error) if error.kind == ApiErrorKind::Forbidden => {
                CardState::NoAccess(live.source.scope_hint(cx))
            }
            WatchStatus::Failed(error) => CardState::Failed(error),
            _ if model.has_loaded() || !model.is_empty() => CardState::Counts { loading: !model.has_loaded() },
            WatchStatus::Retrying { error, .. } => CardState::Retrying(error),
            _ => CardState::Waiting,
        }
    }
}

/// Counts the rows of `model` passing the namespace `filter` into `out`, reusing its storage.
fn summarize(
    model: &TableModel,
    classifier: &Classifier,
    filter: Option<&HashSet<Arc<str>>>,
    states: usize,
    out: &mut CardSummary,
) {
    out.total = 0;
    out.unknown = 0;
    out.counts.clear();
    out.counts.resize(states, 0);
    let mut selected = NamespaceFilter::new(filter);
    for row in model.rows() {
        if !selected.passes(row.namespace.as_ref()) {
            continue;
        }
        out.total += 1;
        match out.counts.get_mut(classifier.classify(row)) {
            Some(count) => *count += 1,
            None => out.unknown += 1,
        }
    }
}

/// Fills `out` with the newest warning events passing the namespace `filter` and returns how
/// many warnings there are in total. Allocates only for the rows it keeps.
fn recent_warnings(
    model: &TableModel,
    filter: Option<&HashSet<Arc<str>>>,
    scratch: &mut Vec<(i64, u32)>,
    out: &mut Vec<Warning>,
) -> usize {
    out.clear();
    scratch.clear();
    let Some(type_column) = model.column_index("Type") else { return 0 };
    let last_seen = model.column_index("Last Seen");
    let mut selected = NamespaceFilter::new(filter);
    for (ix, row) in model.rows().iter().enumerate() {
        if row.cells.get(type_column).and_then(Cell::as_text) != Some("Warning")
            || !selected.passes(row.namespace.as_ref())
        {
            continue;
        }
        let time = match last_seen.and_then(|column| row.cells.get(column)) {
            Some(Cell::Time(time)) => Some(*time),
            _ => row.created,
        };
        scratch.push((time.unwrap_or(i64::MIN), ix as u32));
    }
    let total = scratch.len();
    // Newest first; the row index only makes the order deterministic within one snapshot.
    let newest_first = |a: &(i64, u32), b: &(i64, u32)| b.cmp(a);
    if total > MAX_WARNINGS {
        scratch.select_nth_unstable_by(MAX_WARNINGS - 1, newest_first);
        scratch.truncate(MAX_WARNINGS);
    }
    scratch.sort_unstable_by(newest_first);

    let text =
        |row: &kuboid_core::types::Row, header: &str| match model.column_index(header).and_then(|c| row.cells.get(c)) {
            Some(Cell::Text(text)) => SharedString::from(text.clone()),
            _ => SharedString::default(),
        };
    out.extend(scratch.iter().filter_map(|(time, ix)| {
        let row = model.row(*ix as usize)?;
        Some(Warning {
            event: row.name.clone(),
            time: (*time != i64::MIN).then_some(*time),
            namespace: row.namespace.clone(),
            object: text(row, "Object"),
            reason: text(row, "Reason"),
            message: text(row, "Message"),
        })
    }));
    total
}

/// The namespace selection as a per-row test. Rows arrive clustered by namespace and their
/// namespace strings are interned, so remembering the last answer by pointer skips nearly every
/// hash lookup.
struct NamespaceFilter<'a> {
    selected: Option<&'a HashSet<Arc<str>>>,
    last: Option<(*const u8, bool)>,
}

impl<'a> NamespaceFilter<'a> {
    fn new(selected: Option<&'a HashSet<Arc<str>>>) -> Self {
        Self { selected, last: None }
    }

    /// Cluster-scoped rows always pass.
    fn passes(&mut self, namespace: Option<&Arc<str>>) -> bool {
        let (Some(selected), Some(namespace)) = (self.selected, namespace) else { return true };
        let key = Arc::as_ptr(namespace).cast::<u8>();
        match self.last {
            Some((last, passes)) if last == key => passes,
            _ => {
                let passes = selected.contains(&**namespace);
                self.last = Some((key, passes));
                passes
            }
        }
    }
}

/// What a slot asks the server for. The warnings feed shows a handful of warning events, so it
/// lists only those: on a busy cluster the full event list is the largest and fastest-changing
/// collection there is, and the overview is the first pane after every connect. (The Events
/// table keeps its own, unfiltered store.)
fn slot_query(slot: Slot) -> TableQuery {
    match slot {
        Slot::Card(_) => TableQuery::default(),
        Slot::Events => TableQuery { field_selector: Some("type=Warning".into()), ..TableQuery::default() },
    }
}

/// Order in which stores are first listed: small collections first, the pod list last.
fn load_rank(ty: &ResourceType) -> u8 {
    match &*ty.key.plural {
        _ if !ty.namespaced => 0,
        "jobs" => 2,
        "replicasets" => 3,
        "events" => 4,
        "pods" => 5,
        _ => 1,
    }
}

fn columns_for(width: Pixels) -> u16 {
    let fit = ((width + GRID_GAP) / (MIN_CARD_WIDTH + GRID_GAP)).floor();
    (fit as u16).clamp(MIN_COLUMNS, MAX_COLUMNS)
}

/// Bar and legend colour of a state. Neutral states are greys; "Unknown" is the faintest.
fn state_color(state: &StateDef, cx: &App) -> Hsla {
    match state.tone {
        Tone::Neutral if state.name == UNKNOWN_STATE.name => cx.theme().muted_foreground.opacity(0.3),
        Tone::Neutral => cx.theme().muted_foreground.opacity(0.6),
        tone => tone_color(tone, cx),
    }
}

impl OverviewSelfTest for OverviewView {
    fn selftest_snapshot(&self, cx: &App) -> Option<OverviewSnapshot> {
        let loaded = |card: &&Card| {
            card.live.as_ref().is_some_and(|live| {
                let store = live.source.store().read(cx);
                store.model().has_loaded() || store.failure().is_some()
            })
        };
        Some(OverviewSnapshot { cards: self.cards.len(), loaded_cards: self.cards.iter().filter(loaded).count() })
    }
}

impl Focusable for OverviewView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for OverviewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ui_stats::count_render();
        self.refresh(cx);

        let root = div()
            .id("overview-pane")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &SelectNext, window, cx| this.move_focus(Move::Down, window, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, window, cx| this.move_focus(Move::Up, window, cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let direction = match event.keystroke.key.as_str() {
                    _ if event.keystroke.modifiers.modified() => return,
                    "left" => Move::Left,
                    "right" => Move::Right,
                    _ => return,
                };
                cx.stop_propagation();
                this.move_focus(direction, window, cx);
            }));
        if self.cards.is_empty() {
            return root.child(empty_state(
                IconName::LayoutDashboard,
                "Resource status",
                "None of the kinds summarised here are served by this cluster.",
                cx,
            ));
        }

        let view = cx.entity();
        let grid = div()
            .grid()
            .grid_cols(self.columns)
            .gap(GRID_GAP)
            .children(self.cards.iter().enumerate().map(|(ix, card)| self.render_card(ix, card, cx)))
            // The column count follows the width the grid was actually given.
            .on_prepaint(move |bounds, window, cx| {
                let columns = columns_for(bounds.size.width);
                if view.read(cx).columns != columns {
                    window.on_next_frame(move |_, cx| {
                        view.update(cx, |this, cx| {
                            this.columns = columns;
                            cx.notify();
                        });
                    });
                }
            });
        root.child(
            // The offset lives in a handle: a background tab is not rendered, and element state
            // that is not used in a frame is dropped.
            div().id("overview-scroll").size_full().overflow_y_scroll().track_scroll(&self.scroll).child(
                v_flex()
                    .p_4()
                    .gap_4()
                    .child(self.render_header(cx))
                    .child(grid)
                    .children(self.feed.as_ref().map(|feed| self.render_warnings(feed, cx))),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use kuboid_core::types::{ColumnDef, ColumnKind, Row, StoreEvent};

    use super::*;

    fn model(headers: &[&str], rows: Vec<Row>) -> TableModel {
        let columns: Vec<ColumnDef> = headers
            .iter()
            .map(|name| ColumnDef {
                name: (*name).into(),
                kind: ColumnKind::Text,
                format: "".into(),
                description: "".into(),
                priority: 0,
            })
            .collect();
        let mut model = TableModel::new();
        model.apply(vec![
            StoreEvent::Columns(columns.into()),
            StoreEvent::ListStarted,
            StoreEvent::Upsert(rows),
            StoreEvent::ListDone,
        ]);
        model
    }

    fn row(ix: usize, namespace: &Arc<str>, cells: Vec<Cell>) -> Row {
        Row {
            uid: format!("uid-{ix}").into(),
            name: format!("name-{ix}").into(),
            namespace: Some(namespace.clone()),
            created: Some(ix as i64),
            deleting: false,
            cells: cells.into(),
        }
    }

    fn text(value: &str) -> Cell {
        Cell::Text(value.into())
    }

    /// The regression: the feed listed and watched every event in the cluster to show twenty.
    #[test]
    fn the_warnings_feed_lists_only_warnings() {
        assert_eq!(slot_query(Slot::Events).field_selector.as_deref(), Some("type=Warning"));
        assert_eq!(slot_query(Slot::Events).label_selector, None);
        assert_eq!(slot_query(Slot::Card(0)), TableQuery::default(), "cards count every object");
    }

    #[test]
    fn formatting_helpers() {
        let columns = [0., 500., 531., 803., 804., 1100., 1400., 5000.].map(|width| columns_for(px(width)));
        assert_eq!(columns, [2, 2, 2, 2, 3, 4, 5, 5]);
    }

    #[test]
    fn summary_respects_namespace_selection() {
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        let statuses = ["Running", "Running", "Pending", "CrashLoopBackOff", "Unknown"];
        let rows = statuses
            .iter()
            .enumerate()
            .map(|(ix, status)| row(ix, if ix < 3 { &a } else { &b }, vec![text("pod"), text(status)]))
            .collect();
        let model = model(&["Name", "Status"], rows);
        let card = &dashboard::cards()[0];
        let classifier = card.classifier(model.columns());
        let mut summary = CardSummary::default();

        summarize(&model, &classifier, None, card.states.len(), &mut summary);
        assert_eq!(summary, dashboard::summarize(card, model.columns(), model.rows()));
        assert_eq!((summary.total, summary.unknown), (5, 1));

        let only_a = HashSet::from([a.clone()]);
        summarize(&model, &classifier, Some(&only_a), card.states.len(), &mut summary);
        assert_eq!((summary.total, summary.counts.as_slice(), summary.unknown), (3, &[2, 0, 1, 0, 0][..], 0));

        summarize(&model, &classifier, Some(&HashSet::new()), card.states.len(), &mut summary);
        assert_eq!(summary.total, 0);
    }

    #[test]
    fn warnings_are_newest_first_and_capped() {
        let (a, b): (Arc<str>, Arc<str>) = ("a".into(), "b".into());
        let rows = (0..100)
            .map(|ix| {
                let kind = if ix % 2 == 0 { "Warning" } else { "Normal" };
                let cells =
                    vec![Cell::Time(1000 + ix as i64), text(kind), text("BackOff"), text("pod/api"), text("failing")];
                row(ix, if ix % 4 == 0 { &a } else { &b }, cells)
            })
            .collect();
        let model = model(&["Last Seen", "Type", "Reason", "Object", "Message"], rows);
        let (mut scratch, mut out) = (Vec::new(), Vec::new());

        assert_eq!(recent_warnings(&model, None, &mut scratch, &mut out), 50);
        let times: Vec<i64> = out.iter().filter_map(|warning| warning.time).collect();
        assert_eq!(times, (0..MAX_WARNINGS as i64).map(|ix| 1098 - 2 * ix).collect::<Vec<_>>());
        assert_eq!((&*out[0].object, &*out[0].reason, &*out[0].message), ("pod/api", "BackOff", "failing"));

        let only_a = HashSet::from([a.clone()]);
        assert_eq!(recent_warnings(&model, Some(&only_a), &mut scratch, &mut out), 25);
        assert!(out.len() == MAX_WARNINGS && out.iter().all(|warning| warning.namespace.as_ref() == Some(&a)));

        let no_type = self::model(&["Name"], vec![row(0, &a, vec![text("x")])]);
        assert_eq!(recent_warnings(&no_type, None, &mut scratch, &mut out), 0);
        assert!(out.is_empty());
    }

    /// The pods card on a 100k-pod cluster must recount within a frame.
    #[test]
    fn recount_of_100k_pods_is_fast() {
        let namespaces: Vec<Arc<str>> = (0..300).map(|ix| format!("team-{ix}").into()).collect();
        let statuses = ["Running", "Completed", "Pending", "CrashLoopBackOff"].map(text);
        let rows = (0..100_000)
            .map(|ix| row(ix, &namespaces[ix * namespaces.len() / 100_000], vec![statuses[ix % 4].clone()]))
            .collect();
        let model = model(&["Status"], rows);
        let card = &dashboard::cards()[0];
        let classifier = card.classifier(model.columns());
        let selected: HashSet<Arc<str>> = namespaces.iter().take(150).cloned().collect();
        let mut summary = CardSummary::default();
        let started = std::time::Instant::now();
        const ROUNDS: u32 = 10;
        for _ in 0..ROUNDS {
            summarize(&model, &classifier, Some(&selected), card.states.len(), &mut summary);
        }
        let each = started.elapsed() / ROUNDS;
        println!("recount of 100k pods with a 150-namespace filter: {each:?}");
        assert_eq!(summary.total, 50_000);
        if !cfg!(debug_assertions) {
            assert!(each < Duration::from_millis(5), "{each:?}");
        }
    }
}
