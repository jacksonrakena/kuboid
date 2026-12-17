//! Telling clusters apart: every cluster has an identity colour, an optional short alias and an
//! optional "caution" mark, shown wherever a tab is named (the strip, tooltips, the toolbar, the
//! tab menus, the palette, the Window menu).
//!
//! The colour is derived from the cluster's key (`provider/cluster`), so it is the same in every
//! window and after every restart; the user can pick another one, an alias and the caution mark
//! per cluster ([`crate::persist::ClusterPrefs`]). A colour never stands alone: whenever more
//! than one cluster is open in the app, in any window, the cluster's name is written next to it,
//! and connection states and the caution mark have a shape and a word of their own.
//!
//! [`OpenTabs`] is what every window publishes about its tabs: the one place that knows which
//! clusters are open across the app, read by the strips, the palette and the Window menu.

use gpui::{
    App, BorrowAppContext as _, Div, FontWeight, Global, Hsla, ParentElement as _, SharedString, Styled as _, WindowId,
    div, hsla, px,
};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex};

use crate::nav::TabId;
use crate::persist::{ClusterPrefs, Persist, SavedTarget};
use crate::tab::{TabState, TabTitle};

/// Longest alias kept, in characters.
pub const MAX_ALIAS: usize = 24;

/// The identity colours. Reds, ambers and greens as the health tones use them are left out, so
/// that a cluster's colour is never read as a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Hue {
    Blue,
    Cyan,
    Teal,
    Olive,
    Orange,
    Pink,
    Violet,
    Slate,
}

impl Hue {
    pub const ALL: [Hue; 8] =
        [Hue::Blue, Hue::Cyan, Hue::Teal, Hue::Olive, Hue::Orange, Hue::Pink, Hue::Violet, Hue::Slate];

    /// The name the state file and the menus use.
    pub fn name(self) -> &'static str {
        match self {
            Hue::Blue => "blue",
            Hue::Cyan => "cyan",
            Hue::Teal => "teal",
            Hue::Olive => "olive",
            Hue::Orange => "orange",
            Hue::Pink => "pink",
            Hue::Violet => "violet",
            Hue::Slate => "slate",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Hue::Blue => "Blue",
            Hue::Cyan => "Cyan",
            Hue::Teal => "Teal",
            Hue::Olive => "Olive",
            Hue::Orange => "Orange",
            Hue::Pink => "Pink",
            Hue::Violet => "Violet",
            Hue::Slate => "Slate",
        }
    }

    pub fn parse(name: &str) -> Option<Hue> {
        Hue::ALL.into_iter().find(|hue| hue.name().eq_ignore_ascii_case(name.trim()))
    }

    /// The colour a cluster has until the user picks one: the same for the same key, always.
    pub fn of_key(key: &str) -> Hue {
        // FNV-1a: stable across builds and launches, unlike `DefaultHasher`.
        let hash =
            key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        // The low bits of FNV-1a mix poorly for short keys: fold the high half in.
        Hue::ALL[((hash ^ (hash >> 32)) % Hue::ALL.len() as u64) as usize]
    }

    /// Hue in degrees, saturation and lightness: darker on a light background, lighter on a
    /// dark one, so that the marker stands out from either.
    fn hsl(self, dark: bool) -> (f32, f32, f32) {
        let (hue, light, dim) = match self {
            Hue::Blue => (222., (0.85, 0.47), (0.90, 0.68)),
            Hue::Cyan => (190., (0.90, 0.32), (0.80, 0.60)),
            Hue::Teal => (158., (0.85, 0.29), (0.65, 0.55)),
            Hue::Olive => (78., (0.80, 0.29), (0.65, 0.58)),
            Hue::Orange => (28., (0.90, 0.42), (0.95, 0.62)),
            Hue::Pink => (330., (0.75, 0.48), (0.85, 0.70)),
            Hue::Violet => (268., (0.70, 0.55), (0.90, 0.76)),
            Hue::Slate => (220., (0.12, 0.40), (0.15, 0.72)),
        };
        let (saturation, lightness) = if dark { dim } else { light };
        (hue, saturation, lightness)
    }

    pub fn color(self, dark: bool) -> Hsla {
        let (hue, saturation, lightness) = self.hsl(dark);
        hsla(hue / 360., saturation, lightness, 1.)
    }

    /// The colour for the theme in force.
    pub fn themed(self, cx: &App) -> Hsla {
        self.color(cx.theme().is_dark())
    }
}

/// An alias as it is kept: trimmed, single-line, at most [`MAX_ALIAS`] characters; `None` when
/// nothing is left.
pub fn clean_alias(alias: &str) -> Option<String> {
    let cleaned: String =
        alias.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect();
    let cleaned: String = cleaned.chars().take(MAX_ALIAS).collect();
    let cleaned = cleaned.trim_end();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

/// How a cluster is shown.
#[derive(Clone, Debug, PartialEq)]
pub struct ClusterIdentity {
    /// `provider/cluster`: the key of its preferences and of its session.
    pub key: SharedString,
    /// The cluster's name as its provider gives it.
    pub title: SharedString,
    pub alias: Option<SharedString>,
    pub hue: Hue,
    /// The user marked this cluster as one to be careful with.
    pub caution: bool,
}

impl ClusterIdentity {
    /// The identity of the cluster `key`, named `title`, with what the user set for it.
    pub fn resolve(key: &str, title: &str, prefs: Option<&ClusterPrefs>) -> Self {
        let alias = prefs.and_then(|prefs| prefs.alias.as_deref()).and_then(clean_alias);
        let picked = prefs.and_then(|prefs| prefs.color.as_deref()).and_then(Hue::parse);
        Self {
            key: key.to_string().into(),
            title: title.to_string().into(),
            alias: alias.map(SharedString::from),
            hue: picked.unwrap_or_else(|| Hue::of_key(key)),
            caution: prefs.is_some_and(|prefs| prefs.caution),
        }
    }

    /// [`ClusterIdentity::resolve`] with the saved preferences (none in contexts without them).
    pub fn of(key: &str, title: &str, cx: &App) -> Self {
        let prefs = cx.try_global::<Persist>().and_then(|_| Persist::get(cx).clusters.get(key));
        Self::resolve(key, title, prefs)
    }

    pub fn of_target(target: &SavedTarget, cx: &App) -> Self {
        let title = if target.title.is_empty() { &target.cluster } else { &target.title };
        Self::of(&crate::persist::AppState::cluster_key(&target.provider, &target.cluster), title, cx)
    }

    /// What the cluster is called where space is short: the alias, else its name.
    pub fn label(&self) -> SharedString {
        self.alias.clone().unwrap_or_else(|| self.title.clone())
    }

    /// The alias with the real name after it, for tooltips and settings.
    pub fn full_name(&self) -> String {
        match &self.alias {
            Some(alias) if *alias != self.title => format!("{alias} ({})", self.title),
            _ => self.title.to_string(),
        }
    }

    /// The label as plain-text surfaces write it (menus without colour): the caution mark is a
    /// word there.
    pub fn plain_label(&self) -> String {
        if self.caution { format!("{} [caution]", self.label()) } else { self.label().to_string() }
    }
}

/// Changes what the user set for the cluster `key` and repaints every window.
pub fn update_prefs(key: &str, cx: &mut App, change: impl FnOnce(&mut ClusterPrefs)) {
    Persist::update(cx, |state| change(state.prefs_mut(key)));
    // Whoever observes the open tabs (the Window menu) names the cluster too: tell them, although
    // no tab changed.
    if cx.has_global::<OpenTabs>() {
        cx.update_global::<OpenTabs, _>(|_, _| {});
    }
    cx.refresh_windows();
}

// ----- elements -----

/// The cluster's marker: a small square in its colour. Hollow when the tab is not connected
/// (restored and not shown yet, or its session is lost), so the state does not rest on colour.
pub fn marker(hue: Hue, hollow: bool, cx: &App) -> Div {
    let color = hue.themed(cx);
    let marker = div().size(px(9.)).flex_none().rounded(px(2.5)).border_1().border_color(color);
    if hollow { marker } else { marker.bg(color) }
}

/// The caution mark: a warning triangle, never colour alone.
pub fn caution_icon(cx: &App) -> Icon {
    Icon::new(IconName::TriangleAlert).xsmall().text_color(cx.theme().warning)
}

/// Marker, name and (when set) the caution mark with its word: the toolbar's cluster chip and
/// the rows of the cluster menus.
pub fn chip(identity: &ClusterIdentity, hollow: bool, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .gap_1p5()
        .min_w_0()
        .child(marker(identity.hue, hollow, cx))
        .child(div().min_w_0().truncate().child(identity.label()))
        .children(identity.caution.then(|| {
            h_flex()
                .flex_none()
                .gap_1()
                .px_1()
                .rounded(px(4.))
                .bg(theme.warning.opacity(0.16))
                .text_color(theme.warning)
                .font_weight(FontWeight::MEDIUM)
                .child(caution_icon(cx))
                .child("caution")
        }))
}

// ----- which tabs are open, app-wide -----

/// One open tab, as its window published it.
#[derive(Clone, Debug, PartialEq)]
pub struct TabSummary {
    pub id: TabId,
    pub window: WindowId,
    /// It is the tab showing in its window.
    pub active: bool,
    pub title: TabTitle,
}

/// Every open tab of every window, as last drawn. Each window's shell publishes its own tabs
/// while rendering (only a change is written), so reading this never reads a shell.
#[derive(Default)]
pub struct OpenTabs {
    windows: Vec<(WindowId, Vec<TabSummary>)>,
}

impl Global for OpenTabs {}

impl OpenTabs {
    /// The tabs of `window`, left to right. Observers are told only when something changed.
    pub fn publish(window: WindowId, tabs: Vec<TabSummary>, cx: &mut App) {
        let current = cx.try_global::<OpenTabs>().and_then(|open| open.of_window(window));
        if current == Some(&tabs[..]) {
            return;
        }
        let open = cx.default_global::<OpenTabs>();
        match open.windows.iter_mut().find(|(id, _)| *id == window) {
            Some((_, slot)) => *slot = tabs,
            None => open.windows.push((window, tabs)),
        }
    }

    /// The window is gone.
    pub fn remove(window: WindowId, cx: &mut App) {
        if cx.try_global::<OpenTabs>().is_some_and(|open| open.of_window(window).is_some()) {
            cx.global_mut::<OpenTabs>().windows.retain(|(id, _)| *id != window);
        }
    }

    fn of_window(&self, window: WindowId) -> Option<&[TabSummary]> {
        self.windows.iter().find(|(id, _)| *id == window).map(|(_, tabs)| &tabs[..])
    }

    /// Every open tab: window by window in the order the windows opened, left to right.
    pub fn all(cx: &App) -> Vec<TabSummary> {
        let Some(open) = cx.try_global::<OpenTabs>() else { return Vec::new() };
        open.windows.iter().flat_map(|(_, tabs)| tabs.iter().cloned()).collect()
    }

    /// More than one cluster is open in the app, in any window: every tab names its cluster.
    /// `here` are the tabs of the window asking, which may be ahead of what it published.
    pub fn mixed<'a>(here: WindowId, tabs: impl IntoIterator<Item = &'a TabTitle>, cx: &'a App) -> bool {
        let others = cx.try_global::<OpenTabs>().into_iter().flat_map(|open| {
            open.windows.iter().filter(move |(id, _)| *id != here).flat_map(|(_, tabs)| tabs.iter().map(|t| &t.title))
        });
        distinct_clusters(tabs.into_iter().chain(others).map(|title| title.key.as_deref())) > 1
    }
}

/// How many different clusters `keys` name; tabs on no cluster (the picker) do not count.
pub fn distinct_clusters<'a>(keys: impl IntoIterator<Item = Option<&'a str>>) -> usize {
    let mut seen: Vec<&str> = Vec::new();
    for key in keys.into_iter().flatten() {
        if !seen.contains(&key) {
            seen.push(key);
        }
    }
    seen.len()
}

/// For each tab, whether its left and its right neighbour are on the same cluster as it is:
/// adjacent tabs on one cluster are drawn as one group.
pub fn group_edges<K: PartialEq>(keys: &[Option<K>]) -> Vec<(bool, bool)> {
    let same = |a: usize, b: usize| keys[a].is_some() && keys[a] == keys[b];
    (0..keys.len()).map(|at| (at > 0 && same(at, at - 1), at + 1 < keys.len() && same(at, at + 1))).collect()
}

/// The order that puts the tabs of each cluster next to each other: clusters in the order of
/// their first tab, each cluster's tabs in the order they had. A tab on no cluster stays with
/// the group of the tab before it (it is where the user put it), or leads when it is first.
/// Returns, for each new position, the old index.
pub fn grouped_order<K: PartialEq + Clone>(keys: &[Option<K>]) -> Vec<usize> {
    // Each tab's group: its cluster, or the cluster of the nearest tab to its left that has one.
    let mut groups: Vec<Option<K>> = Vec::with_capacity(keys.len());
    for key in keys {
        let group = key.clone().or_else(|| groups.last().cloned().flatten());
        groups.push(group);
    }
    let mut order: Vec<Option<K>> = Vec::new();
    for group in &groups {
        if !order.contains(group) {
            order.push(group.clone());
        }
    }
    let rank = |at: usize| order.iter().position(|group| *group == groups[at]).unwrap_or(usize::MAX);
    let mut indices: Vec<usize> = (0..keys.len()).collect();
    indices.sort_by_key(|at| rank(*at));
    indices
}

/// A cluster a new tab can be opened on.
#[derive(Clone, Debug, PartialEq)]
pub struct ClusterChoice {
    pub target: SavedTarget,
    /// It has a live session: a new tab attaches to it, nothing is authenticated again.
    pub connected: bool,
}

/// The clusters the "new tab on another cluster" menus offer: the connected ones first, by
/// name, then the recently used ones that are not connected, newest first. Each cluster once.
pub fn cluster_choices(mut live: Vec<SavedTarget>, recents: &[SavedTarget]) -> Vec<ClusterChoice> {
    let same = |a: &SavedTarget, b: &SavedTarget| a.provider == b.provider && a.cluster == b.cluster;
    let name =
        |target: &SavedTarget| (if target.title.is_empty() { &target.cluster } else { &target.title }).to_lowercase();
    live.sort_by_key(name);
    let mut choices: Vec<ClusterChoice> = Vec::new();
    for target in live {
        if !choices.iter().any(|choice| same(&choice.target, &target)) {
            choices.push(ClusterChoice { target, connected: true });
        }
    }
    for target in recents {
        if !choices.iter().any(|choice| same(&choice.target, target)) {
            choices.push(ClusterChoice { target: target.clone(), connected: false });
        }
    }
    choices
}

/// [`cluster_choices`] for the app as it is: the live sessions and the recents whose provider
/// this run has (in demo mode only the demo provider is there).
pub fn open_choices(cx: &App) -> Vec<ClusterChoice> {
    let live = crate::sessions::Sessions::live_targets(cx);
    let known = |target: &&SavedTarget| {
        cx.try_global::<crate::session_state::Providers>().is_none_or(|all| all.0.get(&target.provider).is_some())
    };
    let recents: Vec<SavedTarget> = Persist::get(cx).recents.iter().filter(known).cloned().collect();
    cluster_choices(live, &recents)
}

/// A tab as menus without colour name it: the route, the cluster and, unless it is simply
/// live, what state it is in. `Pod · default/api-0 — prod-east [caution] (session lost)`.
pub fn plain_tab_label(title: &TabTitle, identity: Option<&ClusterIdentity>) -> String {
    let mut label = title.what.to_string();
    if let Some(identity) = identity {
        label.push_str(" — ");
        label.push_str(&identity.plain_label());
    }
    if let Some(word) = title.state.word().filter(|_| title.state != TabState::Live) {
        label.push_str(&format!(" ({word})"));
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab::TabKind;

    /// sRGB relative luminance of an HSL colour (WCAG 2).
    fn luminance((hue, saturation, lightness): (f32, f32, f32)) -> f32 {
        let chroma = (1. - (2. * lightness - 1.).abs()) * saturation;
        let sector = hue / 60.;
        let x = chroma * (1. - (sector % 2. - 1.).abs());
        let (r, g, b) = match sector as u32 {
            0 => (chroma, x, 0.),
            1 => (x, chroma, 0.),
            2 => (0., chroma, x),
            3 => (0., x, chroma),
            4 => (x, 0., chroma),
            _ => (chroma, 0., x),
        };
        let m = lightness - chroma / 2.;
        let linear = |c: f32| {
            let c = c + m;
            if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
    }

    fn contrast(a: f32, b: f32) -> f32 {
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// WCAG asks 3:1 of graphical objects against what is next to them.
    #[test]
    fn every_identity_colour_stands_out_in_light_and_dark() {
        // The lightest light-theme surface a marker sits on, and a tinted one; the darkest and
        // a raised dark one.
        let light = [luminance((0., 0., 1.)), luminance((0., 0., 0.96))];
        let dark = [luminance((0., 0., 0.07)), luminance((0., 0., 0.15))];
        for hue in Hue::ALL {
            for surface in light {
                let ratio = contrast(luminance(hue.hsl(false)), surface);
                assert!(ratio >= 3., "{} on a light surface: {ratio:.2}", hue.name());
            }
            for surface in dark {
                let ratio = contrast(luminance(hue.hsl(true)), surface);
                assert!(ratio >= 3., "{} on a dark surface: {ratio:.2}", hue.name());
            }
        }
    }

    #[test]
    fn identity_colours_are_told_apart_by_hue_or_by_being_grey() {
        for dark in [false, true] {
            for (at, a) in Hue::ALL.into_iter().enumerate() {
                for b in Hue::ALL.into_iter().skip(at + 1) {
                    let ((ha, sa, _), (hb, sb, _)) = (a.hsl(dark), b.hsl(dark));
                    let apart = (ha - hb).abs().min(360. - (ha - hb).abs());
                    let grey = sa < 0.25 || sb < 0.25;
                    assert!(apart >= 30. || grey, "{} and {} are {apart} degrees apart", a.name(), b.name());
                }
            }
        }
        // Exactly one grey: two would not be told apart.
        assert_eq!(Hue::ALL.into_iter().filter(|hue| hue.hsl(false).1 < 0.25).count(), 1);
    }

    #[test]
    fn a_cluster_keeps_its_colour_and_the_palette_is_used() {
        assert_eq!(Hue::of_key("kitt/prod-east"), Hue::of_key("kitt/prod-east"));
        // The same cluster id from another provider is another cluster.
        let keys: Vec<String> = (0..64).map(|n| format!("kubeconfig/cluster-{n}")).collect();
        let mut used: Vec<Hue> = keys.iter().map(|key| Hue::of_key(key)).collect();
        used.dedup();
        used.sort_by_key(|hue| hue.name());
        used.dedup();
        assert_eq!(used.len(), Hue::ALL.len(), "64 clusters use every colour");
        for hue in Hue::ALL {
            assert_eq!(Hue::parse(hue.name()), Some(hue));
            assert_eq!(Hue::parse(&hue.label().to_uppercase()), Some(hue), "case does not matter");
        }
        assert_eq!(Hue::parse("crimson"), None);
        // The demo clusters, which are what sit side by side most often, differ.
        assert_ne!(Hue::of_key("demo/demo-small"), Hue::of_key("demo/demo-large"));
    }

    #[test]
    fn an_alias_is_short_and_single_line() {
        assert_eq!(clean_alias("  prod   east \n"), Some("prod east".to_string()));
        assert_eq!(clean_alias(" \t "), None);
        assert_eq!(clean_alias(""), None);
        let long = "x".repeat(MAX_ALIAS + 10);
        assert_eq!(clean_alias(&long).map(|alias| alias.chars().count()), Some(MAX_ALIAS));
        assert_eq!(clean_alias("pré-prod ✈"), Some("pré-prod ✈".to_string()), "not cut inside a character");
    }

    #[test]
    fn what_the_user_set_overrides_the_derived_identity() {
        let plain = ClusterIdentity::resolve("kitt/prod-east", "Prod East", None);
        assert_eq!((plain.hue, plain.alias.clone(), plain.caution), (Hue::of_key("kitt/prod-east"), None, false));
        assert_eq!((&*plain.label(), plain.full_name().as_str()), ("Prod East", "Prod East"));
        assert_eq!(plain.plain_label(), "Prod East");

        let other = Hue::ALL.into_iter().find(|hue| *hue != plain.hue).expect("another colour");
        let prefs = ClusterPrefs {
            alias: Some(" pe ".into()),
            color: Some(other.name().into()),
            caution: true,
            ..ClusterPrefs::default()
        };
        let set = ClusterIdentity::resolve("kitt/prod-east", "Prod East", Some(&prefs));
        assert_eq!((set.hue, set.alias.as_deref(), set.caution), (other, Some("pe"), true));
        assert_eq!((&*set.label(), set.full_name().as_str()), ("pe", "pe (Prod East)"));
        assert_eq!(set.plain_label(), "pe [caution]", "the caution mark is a word where there is no colour");

        // What cannot be read falls back to the derived colour; an empty alias is no alias.
        let odd = ClusterPrefs { alias: Some("  ".into()), color: Some("crimson".into()), ..ClusterPrefs::default() };
        assert_eq!(ClusterIdentity::resolve("kitt/prod-east", "Prod East", Some(&odd)), plain);
    }

    #[test]
    fn clusters_are_counted_across_the_tabs_given() {
        assert_eq!(distinct_clusters([]), 0);
        assert_eq!(distinct_clusters([None, None]), 0, "a picker tab is on no cluster");
        assert_eq!(distinct_clusters([Some("a/x"), None, Some("a/x")]), 1);
        assert_eq!(distinct_clusters([Some("a/x"), None, Some("b/x"), Some("a/x")]), 2);
    }

    #[test]
    fn adjacent_tabs_on_one_cluster_form_a_group() {
        let keys = [Some("a"), Some("a"), None, Some("a"), Some("b"), Some("b"), Some("b"), None, None];
        let edges = group_edges(&keys);
        assert_eq!(
            edges,
            [
                (false, true),
                (true, false),
                (false, false),
                (false, false),
                (false, true),
                (true, true),
                (true, false),
                (false, false),
                (false, false)
            ],
            "pickers never join, and a picker between two tabs of a cluster splits them"
        );
        assert!(group_edges::<&str>(&[]).is_empty());
        assert_eq!(group_edges(&[Some("a")]), [(false, false)]);
    }

    #[test]
    fn grouping_keeps_each_clusters_tabs_in_order() {
        let order = |keys: &[Option<&str>]| grouped_order(keys);
        assert_eq!(order(&[Some("a"), Some("b"), Some("a"), Some("c"), Some("b")]), [0, 2, 1, 4, 3]);
        assert_eq!(order(&[Some("a"), Some("a"), Some("b")]), [0, 1, 2], "already grouped: nothing moves");
        // A picker tab travels with the tab it follows; a leading one stays first.
        assert_eq!(order(&[None, Some("a"), Some("b"), None, Some("a")]), [0, 1, 4, 2, 3]);
        assert_eq!(order(&[None, None]), [0, 1]);
        assert!(order(&[]).is_empty());
        // Whatever comes out is a permutation.
        let keys = [Some("b"), None, Some("a"), Some("b"), None, Some("a"), Some("c")];
        let mut sorted = order(&keys);
        sorted.sort_unstable();
        assert_eq!(sorted, (0..keys.len()).collect::<Vec<_>>());
    }

    fn target(provider: &str, cluster: &str, title: &str) -> SavedTarget {
        SavedTarget { provider: provider.into(), cluster: cluster.into(), title: title.into(), choices: Vec::new() }
    }

    #[test]
    fn connected_clusters_are_offered_before_recent_ones_each_once() {
        let live = vec![target("kitt", "west", "West"), target("demo", "demo-small", "")];
        let recents = [
            target("kitt", "east", "East"),
            target("kitt", "west", "West (old title)"),
            target("kubeconfig", "west", "West"),
        ];
        let choices = cluster_choices(live, &recents);
        let shown: Vec<(&str, &str, bool)> =
            choices.iter().map(|c| (c.target.provider.as_str(), c.target.cluster.as_str(), c.connected)).collect();
        assert_eq!(
            shown,
            [
                ("demo", "demo-small", true),
                ("kitt", "west", true),
                ("kitt", "east", false),
                ("kubeconfig", "west", false)
            ],
            "connected first by name; a connected cluster is not listed again as recent; the same id from \
             another provider is another cluster"
        );
        assert!(cluster_choices(Vec::new(), &[]).is_empty());
    }

    #[test]
    fn a_tab_is_named_without_colour_by_route_cluster_and_state() {
        let title = |state: TabState| TabTitle {
            cluster: Some("Prod East".into()),
            key: Some("kitt/prod-east".into()),
            what: "Pod · default/api-0".into(),
            kind: TabKind::Object,
            state,
            detail: SharedString::default(),
            namespaces: None,
        };
        let identity = ClusterIdentity::resolve("kitt/prod-east", "Prod East", None);
        assert_eq!(plain_tab_label(&title(TabState::Live), Some(&identity)), "Pod · default/api-0 — Prod East");
        assert_eq!(
            plain_tab_label(&title(TabState::Lost), Some(&identity)),
            "Pod · default/api-0 — Prod East (session lost)"
        );
        let caution = ClusterIdentity { caution: true, alias: Some("pe".into()), ..identity };
        assert_eq!(
            plain_tab_label(&title(TabState::Dormant), Some(&caution)),
            "Pod · default/api-0 — pe [caution] (not connected)"
        );
        let picker = TabTitle { cluster: None, key: None, what: "Select a cluster".into(), ..title(TabState::Idle) };
        assert_eq!(plain_tab_label(&picker, None), "Select a cluster");
    }
}
