//! What the user sets per cluster so that its tabs are told apart: a short alias, the identity
//! colour and the caution mark. A small form the window's shell shows over the active tab; the
//! values are saved under the cluster's key in the state file (`persist::ClusterPrefs`) and apply
//! to every tab and window on that cluster at once.
//!
//! Nothing here guesses: a cluster is marked caution because the user says so, never because of
//! its name.

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};

use crate::actions::{Cancel, Confirm, LIST_NAV_CONTEXT};
use crate::cluster_identity::{self, ClusterIdentity, Hue, MAX_ALIAS, clean_alias};
use crate::components::tooltip;
use crate::persist::{ClusterPrefs, Persist};

pub enum ClusterSettingsEvent {
    /// Saved or dismissed: close the form.
    Done,
}

/// What the form holds, apart from the alias being typed.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    /// `None`: the colour derived from the cluster's key.
    pub hue: Option<Hue>,
    pub caution: bool,
}

impl Draft {
    pub fn of(prefs: Option<&ClusterPrefs>) -> Self {
        Self {
            hue: prefs.and_then(|prefs| prefs.color.as_deref()).and_then(Hue::parse),
            caution: prefs.is_some_and(|prefs| prefs.caution),
        }
    }

    /// Writes the draft and the alias as typed into the cluster's preferences. Everything else
    /// the cluster remembers (namespaces, favourites) is left alone.
    pub fn apply(&self, alias: &str, prefs: &mut ClusterPrefs) {
        prefs.alias = clean_alias(alias);
        prefs.color = self.hue.map(|hue| hue.name().to_string());
        prefs.caution = self.caution;
    }
}

pub struct ClusterSettings {
    key: SharedString,
    title: SharedString,
    alias: Entity<InputState>,
    draft: Draft,
    focus_handle: FocusHandle,
}

impl EventEmitter<ClusterSettingsEvent> for ClusterSettings {}

impl ClusterSettings {
    /// The settings of the cluster `key`, named `title` by its provider.
    pub fn new(key: SharedString, title: SharedString, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prefs = Persist::get(cx).clusters.get(&*key).cloned();
        let saved = prefs.as_ref().and_then(|prefs| prefs.alias.clone()).unwrap_or_default();
        let alias = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(format!("Alias (up to {MAX_ALIAS} characters)"));
            input.set_value(saved, window, cx);
            input
        });
        Self { key, title, alias, draft: Draft::of(prefs.as_ref()), focus_handle: cx.focus_handle() }
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.alias.update(cx, |input, cx| input.focus(window, cx));
    }

    /// The cluster the form is about.
    pub fn cluster_key(&self) -> &SharedString {
        &self.key
    }

    /// Self-test: fills the form as a user would.
    pub fn fill(&mut self, alias: &str, hue: Option<Hue>, caution: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.alias.update(cx, |input, cx| input.set_value(alias.to_string(), window, cx));
        self.draft = Draft { hue, caution };
        cx.notify();
    }

    /// Saves what the form holds and closes it.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        let alias = self.alias.read(cx).value().to_string();
        let draft = self.draft.clone();
        cluster_identity::update_prefs(&self.key, cx, |prefs| draft.apply(&alias, prefs));
        cx.emit(ClusterSettingsEvent::Done);
    }

    /// The identity as it would be shown with what the form holds now.
    fn preview(&self, cx: &App) -> ClusterIdentity {
        let mut prefs = ClusterPrefs::default();
        self.draft.apply(&self.alias.read(cx).value(), &mut prefs);
        ClusterIdentity::resolve(&self.key, &self.title, Some(&prefs))
    }

    fn render_colour(&self, hue: Option<Hue>, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let selected = self.draft.hue == hue;
        let derived = Hue::of_key(&self.key);
        // Every colour is named: the swatch alone would not tell teal from cyan to everyone.
        let (id, shown, label): (SharedString, Hue, SharedString) = match hue {
            Some(hue) => (hue.name().into(), hue, hue.label().into()),
            None => ("automatic".into(), derived, format!("Automatic ({})", derived.label()).into()),
        };
        let hover = theme.list_hover;
        h_flex()
            .id(id)
            .gap_1p5()
            .px_1p5()
            .h(px(24.))
            .rounded(theme.radius)
            .border_1()
            .border_color(if selected { theme.primary } else { theme.border })
            .when_selected(selected, theme.primary.opacity(0.12))
            .text_xs()
            .hover(move |style| style.bg(hover))
            .child(cluster_identity::marker(shown, false, cx))
            .child(label)
            .children(selected.then(|| Icon::new(IconName::Check).xsmall()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.draft.hue = hue;
                cx.notify();
            }))
    }
}

trait WhenSelected {
    fn when_selected(self, selected: bool, background: gpui::Hsla) -> Self;
}

impl<E: gpui::Styled> WhenSelected for E {
    fn when_selected(self, selected: bool, background: gpui::Hsla) -> Self {
        if selected { self.bg(background) } else { self }
    }
}

impl Focusable for ClusterSettings {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ClusterSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let caution = self.draft.caution;
        let check = div()
            .size(px(14.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .border_1()
            .border_color(if caution { theme.primary } else { theme.input })
            .children(caution.then(|| Icon::new(IconName::Check).xsmall().text_color(theme.primary)));
        let label = |text: &'static str| div().text_xs().font_weight(FontWeight::MEDIUM).text_color(muted).child(text);
        let colours = std::iter::once(None).chain(Hue::ALL.into_iter().map(Some));
        v_flex()
            .id("cluster-settings")
            .key_context(LIST_NAV_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Confirm, _, cx| this.save(cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(ClusterSettingsEvent::Done)))
            .w(px(460.))
            .max_w_full()
            .p_3()
            .gap_3()
            .child(
                v_flex()
                    .gap_0p5()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Cluster settings"))
                    .child(div().text_xs().text_color(muted).child(SharedString::from(format!(
                        "{} · {}. Shown on every tab and window of this cluster.",
                        self.title, self.key
                    )))),
            )
            .child(v_flex().gap_1().child(label("Alias")).child(Input::new(&self.alias)))
            .child(
                v_flex()
                    .gap_1()
                    .child(label("Colour"))
                    .child(h_flex().flex_wrap().gap_1().children(colours.map(|hue| self.render_colour(hue, cx)))),
            )
            .child(
                h_flex()
                    .id("cluster-caution")
                    .gap_2()
                    .text_sm()
                    .child(check)
                    .child("Mark as caution")
                    .child(div().text_xs().text_color(muted).child("adds a warning mark to its tabs and toolbar"))
                    .tooltip(tooltip("For clusters to be careful with. Kuboid never guesses this from a name."))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.draft.caution = !this.draft.caution;
                        cx.notify();
                    })),
            )
            .child(h_flex().gap_2().text_xs().child(label("Preview")).child(cluster_identity::chip(
                &self.preview(cx),
                false,
                cx,
            )))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cluster-settings-cancel")
                            .label("Cancel")
                            .small()
                            .ghost()
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ClusterSettingsEvent::Done))),
                    )
                    .child(
                        Button::new("cluster-settings-save")
                            .label("Save")
                            .small()
                            .primary()
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_the_form_touches_only_the_identity_of_the_cluster() {
        let mut prefs = ClusterPrefs {
            namespaces: Some(vec!["payments".into()]),
            favourites: Some(vec!["v1/pods".into()]),
            collapsed: vec!["Core".into()],
            ..ClusterPrefs::default()
        };
        assert_eq!(Draft::of(Some(&prefs)), Draft { hue: None, caution: false });
        assert_eq!(Draft::of(None), Draft { hue: None, caution: false });

        Draft { hue: Some(Hue::Pink), caution: true }.apply("  prod   east ", &mut prefs);
        assert_eq!(
            (prefs.alias.as_deref(), prefs.color.as_deref(), prefs.caution),
            (Some("prod east"), Some("pink"), true)
        );
        assert_eq!(prefs.namespaces.as_deref(), Some(&["payments".to_string()][..]), "the selection is left alone");
        assert_eq!((prefs.favourites.as_deref().map(<[String]>::len), prefs.collapsed.len()), (Some(1), 1));
        // The form opens on what was saved.
        assert_eq!(Draft::of(Some(&prefs)), Draft { hue: Some(Hue::Pink), caution: true });

        // Clearing the alias and choosing "Automatic" goes back to the derived identity.
        Draft { hue: None, caution: false }.apply("   ", &mut prefs);
        assert_eq!((prefs.alias, prefs.color, prefs.caution), (None, None, false));
    }
}
