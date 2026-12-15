//! Command palette / type switcher (`cmd-k`, `:`): one input over a fuzzy-ranked, virtualized
//! list of resource types, actions and namespaces.
//!
//! Query forms: `po` (short names rank first), `pod api-7c` (type, then a name filter for its
//! table), `ns kube` (set the namespace filter to one namespace).

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, UniformListScrollHandle, Window, div, px, uniform_list,
};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use kuboid_core::fuzzy::fuzzy_match;
use kuboid_core::types::{ResourceType, TypeKey};

use crate::actions::{Cancel, Confirm, LIST_NAV_CONTEXT, SelectNext, SelectPrev, keys};
use crate::components::{highlighted, kbd, list_row};
use crate::session_state::{ClusterSession, find_type, typed_namespace};
use crate::sidebar::match_type;

const ROW_HEIGHT: Pixels = px(32.);
const MAX_ROWS: usize = 11;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteCommand {
    GoToOverview,
    PickNamespaces,
    AllNamespaces,
    SwitchCluster,
    RefreshDiscovery,
    ToggleDebugHud,
    ToggleSidebar,
    CycleTheme,
}

impl PaletteCommand {
    const ALL: [PaletteCommand; 8] = [
        PaletteCommand::GoToOverview,
        PaletteCommand::PickNamespaces,
        PaletteCommand::AllNamespaces,
        PaletteCommand::SwitchCluster,
        PaletteCommand::RefreshDiscovery,
        PaletteCommand::ToggleDebugHud,
        PaletteCommand::ToggleSidebar,
        PaletteCommand::CycleTheme,
    ];

    fn label(self) -> &'static str {
        match self {
            PaletteCommand::GoToOverview => "Go to overview",
            PaletteCommand::PickNamespaces => "Pick namespaces…",
            PaletteCommand::AllNamespaces => "All namespaces",
            PaletteCommand::SwitchCluster => "Switch cluster…",
            PaletteCommand::RefreshDiscovery => "Refresh API resources",
            PaletteCommand::ToggleDebugHud => "Toggle debug HUD",
            PaletteCommand::ToggleSidebar => "Toggle sidebar",
            PaletteCommand::CycleTheme => "Toggle theme: system, light, dark",
        }
    }

    fn keys(self) -> Option<&'static str> {
        match self {
            PaletteCommand::GoToOverview => Some(keys::OVERVIEW),
            PaletteCommand::PickNamespaces => Some(keys::NAMESPACES),
            PaletteCommand::AllNamespaces => Some(keys::ALL_NAMESPACES),
            PaletteCommand::SwitchCluster => Some(keys::DISCONNECT),
            PaletteCommand::RefreshDiscovery => Some(keys::REFRESH),
            PaletteCommand::ToggleDebugHud => Some(keys::DEBUG_HUD),
            PaletteCommand::ToggleSidebar => Some(keys::SIDEBAR),
            PaletteCommand::CycleTheme => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaletteChoice {
    /// Open the type's table, optionally with its search pre-filled.
    Table {
        key: TypeKey,
        search: Option<SharedString>,
    },
    Command(PaletteCommand),
    /// Set the namespace filter to exactly this namespace.
    Namespace(Arc<str>),
}

pub enum PaletteEvent {
    Chosen(PaletteChoice),
    Dismissed,
}

struct Item {
    choice: PaletteChoice,
    label: SharedString,
    ranges: Vec<Range<usize>>,
    detail: SharedString,
    icon: IconName,
}

pub struct Palette {
    session: Entity<ClusterSession>,
    input: Entity<InputState>,
    namespaces: Vec<Arc<str>>,
    items: Vec<Item>,
    cursor: usize,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscription: Subscription,
}

impl EventEmitter<PaletteEvent> for Palette {}

impl Palette {
    pub fn new(session: Entity<ClusterSession>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Jump to a resource type, action or “ns name”"));
        let subscription = cx.subscribe_in(&input, window, |this: &mut Self, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.rank(cx);
            }
        });
        let namespaces = session.read(cx).namespace_names(cx);
        let mut this = Self {
            session,
            input,
            namespaces,
            items: Vec::new(),
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscription: subscription,
        };
        this.rank(cx);
        this
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// Number of results currently listed (used by the self-test).
    pub fn result_count(&self) -> usize {
        self.items.len()
    }

    /// Replaces the query, as if typed (used by the self-test).
    pub fn set_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_value(query.to_string(), window, cx));
        self.rank(cx);
    }

    /// The label of the top result (used by the self-test).
    pub fn top_label(&self) -> Option<SharedString> {
        self.items.first().map(|item| item.label.clone())
    }

    /// Rebuilds the ranked result list for the current query.
    fn rank(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().to_string();
        self.items = rank_items(&query, self.session.read(cx).types(), &self.namespaces);
        self.cursor = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        self.cursor = (self.cursor as isize + delta).clamp(0, self.items.len() as isize - 1) as usize;
        self.scroll.scroll_to_item(self.cursor, ScrollStrategy::Top);
        cx.notify();
    }

    fn confirm(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(item) = self.items.get(index) {
            cx.emit(PaletteEvent::Chosen(item.choice.clone()));
        }
    }

    fn render_row(&self, index: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme();
        let Some(item) = self.items.get(index) else { return div().into_any_element() };
        let shortcut = match &item.choice {
            PaletteChoice::Command(command) => command.keys(),
            _ => None,
        };
        list_row(("palette-row", index), index == self.cursor, cx)
            .h(ROW_HEIGHT)
            .px_2()
            .gap_2()
            .child(Icon::new(item.icon.clone()).small().text_color(theme.muted_foreground))
            .child(div().flex_none().text_sm().child(highlighted(item.label.clone(), &item.ranges)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(item.detail.clone()),
            )
            .children(shortcut.map(kbd))
            .on_click(cx.listener(move |this, _, _, cx| this.confirm(index, cx)))
            .into_any_element()
    }
}

/// The ranked results for `query`: with no query every action and listable type in order;
/// otherwise fuzzy matches, exact kubectl names first, plus the `type name` and `ns name` forms.
fn rank_items(query: &str, types: &[ResourceType], namespaces: &[Arc<str>]) -> Vec<Item> {
    let query = query.trim();
    let mut scored: Vec<(i32, Item)> = Vec::new();

    let type_item = |ty: &ResourceType, ranges: Vec<Range<usize>>| Item {
        choice: PaletteChoice::Table { key: ty.key.clone(), search: None },
        label: ty.kind.to_string().into(),
        ranges,
        detail: if ty.short_names.is_empty() {
            format!("{} · {}", ty.key.plural, ty.group_label())
        } else {
            format!("{} · {} · {}", ty.key.plural, ty.short_names.join(", "), ty.group_label())
        }
        .into(),
        icon: IconName::Frame,
    };
    let command_item = |command: PaletteCommand, ranges: Vec<Range<usize>>| Item {
        choice: PaletteChoice::Command(command),
        label: command.label().into(),
        ranges,
        detail: "Action".into(),
        icon: IconName::SquareTerminal,
    };

    if query.is_empty() {
        scored.extend(PaletteCommand::ALL.iter().map(|&command| (0, command_item(command, Vec::new()))));
        scored.extend(types.iter().filter(|ty| ty.listable()).map(|ty| (0, type_item(ty, Vec::new()))));
    } else {
        let lower = query.to_ascii_lowercase();
        let ns_query = lower == "ns" || lower.starts_with("ns ");
        // `type name`: the first token names a type exactly, the rest filters its table.
        if let Some((first, rest)) = query.split_once(char::is_whitespace)
            && let rest = rest.trim()
            && !rest.is_empty()
            && let Some(ty) = find_type(types, first).filter(|ty| ty.listable())
        {
            let label: SharedString = format!("{} matching “{rest}”", ty.kind).into();
            // `ns name` is first of all the namespace filter (`ns` is also the short name of
            // the namespaces type, whose filtered table then comes after the namespaces).
            scored.push((
                if ns_query { 400 } else { i32::MAX },
                Item {
                    choice: PaletteChoice::Table { key: ty.key.clone(), search: Some(rest.to_string().into()) },
                    label,
                    ranges: Vec::new(),
                    detail: format!("{} · {}", ty.key.plural, ty.group_label()).into(),
                    icon: IconName::Search,
                },
            ));
        }
        for ty in types.iter().filter(|ty| ty.listable()) {
            if let Some((score, ranges)) = match_type(query, ty) {
                // Exact kubectl names always come first: short name, then plural, then kind.
                let exact = if ty.short_names.iter().any(|s| s.eq_ignore_ascii_case(&lower)) {
                    3000
                } else if *ty.key.plural == *lower {
                    2000
                } else if ty.kind.eq_ignore_ascii_case(&lower) {
                    1000
                } else {
                    0
                };
                scored.push((score + exact, type_item(ty, ranges)));
            }
        }
        for &command in &PaletteCommand::ALL {
            if let Some(m) = fuzzy_match(query, command.label()) {
                scored.push((m.score - 6, command_item(command, m.ranges.to_vec())));
            }
        }
        if ns_query {
            let mut listed = false;
            for ns in namespaces {
                let label = format!("ns {ns}");
                if let Some(m) = fuzzy_match(query, &label) {
                    listed = true;
                    scored.push((
                        m.score + 500,
                        Item {
                            choice: PaletteChoice::Namespace(ns.clone()),
                            label: label.into(),
                            ranges: m.ranges.to_vec(),
                            detail: "Show only this namespace".into(),
                            icon: IconName::Folder,
                        },
                    ));
                }
            }
            // A namespace the list does not show (the user may not be allowed to list
            // namespaces at all) can still be selected by typing its full name.
            // It comes after the listed matches, but first when there are none.
            if let Some(ns) = query.get(2..).and_then(|rest| typed_namespace(rest, namespaces)) {
                scored.push((
                    if listed { 350 } else { 450 },
                    Item {
                        choice: PaletteChoice::Namespace(ns.clone()),
                        label: format!("ns {ns}").into(),
                        ranges: Vec::new(),
                        detail: "Use this namespace (not in the list)".into(),
                        icon: IconName::Folder,
                    },
                ));
            }
        }
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    }
    scored.into_iter().map(|(_, item)| item).collect()
}

impl Focusable for Palette {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Palette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let count = self.items.len();
        let list_height = ROW_HEIGHT * count.clamp(1, MAX_ROWS) as f32;
        v_flex()
            .id("palette")
            .key_context(LIST_NAV_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_cursor(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| this.confirm(this.cursor, cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(PaletteEvent::Dismissed)))
            .w(px(600.))
            .max_w_full()
            .p_2()
            .gap_2()
            .child(Input::new(&self.input).prefix(Icon::new(IconName::Search).small()))
            .child(if count == 0 {
                h_flex()
                    .h(ROW_HEIGHT)
                    .px_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No results found")
                    .into_any_element()
            } else {
                uniform_list(
                    "palette-results",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.map(|index| this.render_row(index, cx)).collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .h(list_height)
                .into_any_element()
            })
            .child(
                h_flex()
                    .gap_3()
                    .px_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(h_flex().gap_1().child(kbd("up")).child(kbd("down")).child("navigate"))
                    .child(h_flex().gap_1().child(kbd("enter")).child("open"))
                    .child(h_flex().gap_1().child(kbd("escape")).child("close"))
                    .child(div().flex_1())
                    .child("“po name” filters · “ns name” picks a namespace"),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_state::tests::sample_types;

    fn labels(items: &[Item]) -> Vec<&str> {
        items.iter().map(|item| &*item.label).collect()
    }

    fn namespaces() -> Vec<Arc<str>> {
        ["default", "kube-system", "payments", "payments-staging"].map(Arc::from).to_vec()
    }

    #[test]
    fn an_empty_query_lists_actions_then_listable_types() {
        let types = sample_types();
        let items = rank_items("  ", &types, &namespaces());
        let listable = types.iter().filter(|ty| ty.listable()).count();
        assert_eq!(items.len(), PaletteCommand::ALL.len() + listable);
        assert_eq!(items[0].choice, PaletteChoice::Command(PaletteCommand::GoToOverview));
        assert_eq!(&*items[PaletteCommand::ALL.len()].label, "ConfigMap");
        assert!(!labels(&items).contains(&"Binding"), "types that cannot be listed are left out");
    }

    #[test]
    fn exact_kubectl_names_rank_first() {
        let types = sample_types();
        let top = |query: &str| rank_items(query, &types, &namespaces()).first().map(|item| item.choice.clone());
        let table = |group: &str, plural: &str| {
            Some(PaletteChoice::Table { key: TypeKey::new(group, "v1", plural), search: None })
        };
        // `po` also fuzzy-matches PodDisruptionBudget and "Go to overview"; the short name wins.
        assert_eq!(top("po"), table("", "pods"));
        assert_eq!(top("PO"), table("", "pods"));
        assert_eq!(top("pods"), table("", "pods"));
        assert_eq!(top("pod"), table("", "pods"));
        assert_eq!(top("pdb"), table("policy", "poddisruptionbudgets"));
        assert_eq!(top("deploy"), table("apps", "deployments"));
        assert_eq!(top("cm"), table("", "configmaps"));
        assert_eq!(top("zzzz"), None);
    }

    #[test]
    fn type_then_name_opens_the_table_filtered() {
        let types = sample_types();
        let items = rank_items("po api-7c", &types, &namespaces());
        assert_eq!(
            items[0].choice,
            PaletteChoice::Table { key: TypeKey::new("", "v1", "pods"), search: Some("api-7c".into()) }
        );
        assert_eq!(&*items[0].label, "Pod matching “api-7c”");

        // The rest of the query is kept verbatim, inner spaces included.
        let items = rank_items("deploy  web  frontend ", &types, &namespaces());
        assert_eq!(
            items[0].choice,
            PaletteChoice::Table {
                key: TypeKey::new("apps", "v1", "deployments"),
                search: Some("web  frontend".into())
            }
        );

        // Not a type name, or a type that cannot be listed: no filtered entry.
        for query in ["nothing here", "binding x", "po "] {
            let items = rank_items(query, &types, &namespaces());
            assert!(
                !items.iter().any(|item| matches!(&item.choice, PaletteChoice::Table { search: Some(_), .. })),
                "{query:?}"
            );
        }
    }

    #[test]
    fn ns_queries_offer_namespaces() {
        let types = sample_types();
        let picks = |query: &str| -> Vec<Arc<str>> {
            rank_items(query, &types, &namespaces())
                .into_iter()
                .filter_map(|item| match item.choice {
                    PaletteChoice::Namespace(ns) => Some(ns),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(picks("ns").len(), 4, "a bare `ns` lists every namespace");
        // The typed name itself is offered last: it may exist without being listed.
        assert_eq!(picks("ns pay").iter().map(|ns| &**ns).collect::<Vec<_>>(), ["payments", "payments-staging", "pay"]);
        assert_eq!(picks("ns kube").iter().map(|ns| &**ns).collect::<Vec<_>>(), ["kube-system", "kube"]);
        assert_eq!(picks("ns payments").iter().map(|ns| &**ns).collect::<Vec<_>>(), ["payments", "payments-staging"]);
        assert!(picks("pay").is_empty(), "namespaces are only offered after `ns`");
        assert!(picks("nsx").is_empty());

        // The namespace outranks the Namespace type and the namespace actions.
        let items = rank_items("ns kube", &types, &namespaces());
        assert_eq!(items[0].choice, PaletteChoice::Namespace("kube-system".into()));
        assert_eq!(&*items[0].label, "ns kube-system");
        let filtered = PaletteChoice::Table { key: TypeKey::new("", "v1", "namespaces"), search: Some("kube".into()) };
        assert_eq!(items[1].choice, filtered, "the namespaces table filtered by name comes next");
    }

    /// A user who may not list namespaces sees none (or only the kubeconfig default), and must
    /// still be able to select the one they have access to.
    #[test]
    fn an_unlisted_namespace_can_be_typed_in_full() {
        let types = sample_types();
        for listed in [Vec::new(), vec![Arc::<str>::from("default")]] {
            let items = rank_items("ns team-payments", &types, &listed);
            assert_eq!(items[0].choice, PaletteChoice::Namespace("team-payments".into()), "{listed:?}");
            assert_eq!(&*items[0].detail, "Use this namespace (not in the list)");
        }
        // Not a namespace name: nothing to offer.
        for query in ["ns Team_A", "ns -x", "ns a b", "ns"] {
            let items = rank_items(query, &types, &[]);
            assert!(!items.iter().any(|item| matches!(item.choice, PaletteChoice::Namespace(_))), "{query:?}");
        }
    }

    #[test]
    fn actions_are_found_by_name() {
        let types = sample_types();
        let items = rank_items("debug", &types, &namespaces());
        assert_eq!(items[0].choice, PaletteChoice::Command(PaletteCommand::ToggleDebugHud));
        let items = rank_items("switch", &types, &namespaces());
        assert_eq!(items[0].choice, PaletteChoice::Command(PaletteCommand::SwitchCluster));
        for command in PaletteCommand::ALL {
            assert!(!command.label().is_empty());
        }
    }
}
