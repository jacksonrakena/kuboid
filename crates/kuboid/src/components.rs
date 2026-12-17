//! Small shared widgets. Everything here is a plain function returning an element, coloured
//! from the active theme, so panes look the same without sharing state.

use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, AnyView, App, ClickEvent, Div, ElementId, FontWeight, HighlightStyle, InteractiveElement as _,
    IntoElement, Keystroke, ParentElement as _, Pixels, SharedString, Stateful, StatefulInteractiveElement,
    Styled as _, StyledText, Window, div, linear_color_stop, linear_gradient, px,
};
use gpui_component::kbd::Kbd;
use gpui_component::spinner::Spinner;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use kuboid_core::dashboard::Tone;
use kuboid_core::format::{format_age, timestamp_tooltip};

use crate::nav::{Disposition, Navigator};
use crate::theme::{tone_bg, tone_color};

/// Middle clicks on links. GPUI reports a click of the middle button only to `on_aux_click`
/// listeners (an `on_click` listener never hears it, and an element without an aux listener
/// does not even remember the press), so every element that navigates on a click says here
/// what a middle click on it opens. Where it opens is decided in one place,
/// [`Disposition::of_middle_click`]: a background tab, or a foreground one with shift.
///
/// The click is stopped there: a link inside a row that is a link itself opens once, and the
/// row is neither selected nor activated. Elements without one of these do nothing on a middle
/// click, which is what a click on something that is not a link should do.
pub trait LinkClick: StatefulInteractiveElement + Sized {
    /// A link whose click only navigates: `open` runs on a plain click and, with whatever it
    /// navigates to sent to a new tab, on a middle click.
    fn on_link_click(self, nav: &Navigator, open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        let open = std::rc::Rc::new(open);
        let (nav, plain) = (nav.clone(), open.clone());
        self.on_click(move |event, window, cx| plain(event, window, cx)).on_aux_click(move |event, window, cx| {
            let Some(disposition) = Disposition::of_middle_click(event) else { return };
            cx.stop_propagation();
            nav.redirected(disposition, cx, |cx| open(event, window, cx));
        })
    }

    /// For an element whose plain click does more than navigate (it selects a row, moves a
    /// cursor, clears a search), or is not this element's business (a button, a table row):
    /// `open` is told where the middle click wants its target and opens just that.
    /// Takes what `cx.listener(|this, disposition: &Disposition, window, cx| ..)` gives.
    fn on_middle_click(self, open: impl Fn(&Disposition, &mut Window, &mut App) + 'static) -> Self {
        self.on_aux_click(move |event, window, cx| {
            let Some(disposition) = Disposition::of_middle_click(event) else { return };
            cx.stop_propagation();
            open(&disposition, window, cx);
        })
    }
}

impl<E: StatefulInteractiveElement> LinkClick for E {}

/// Seconds since the Unix epoch.
pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// `1234567` → `1,234,567`.
pub fn group_digits(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The theme's monospace family, for names, YAML and code chips.
pub fn mono(cx: &App) -> SharedString {
    cx.theme().mono_font_family.clone()
}

/// An 8px status dot.
pub fn status_dot(tone: Tone, cx: &App) -> Div {
    div().size(px(8.)).flex_none().rounded_full().bg(tone_color(tone, cx))
}

/// A soft badge: tinted background, text in the tone's colour.
pub fn tone_badge(text: impl Into<SharedString>, tone: Tone, cx: &App) -> Div {
    let color = if tone == Tone::Neutral { cx.theme().muted_foreground } else { tone_color(tone, cx) };
    div()
        .flex_none()
        .px_1p5()
        .rounded(px(4.))
        .text_xs()
        .line_height(px(18.))
        .bg(tone_bg(tone, cx))
        .text_color(color)
        .child(text.into())
}

/// A ticking-age label (`3d 4h`) with the full timestamp in a tooltip; `-` without a timestamp.
/// The caller decides when to re-render (see `kuboid_core::format::age_refresh_interval`).
pub fn age_text(id: impl Into<ElementId>, unix: Option<i64>, now: i64) -> Stateful<Div> {
    let base = div().id(id);
    match unix {
        None => base.child("-"),
        Some(unix) => base.child(SharedString::from(format_age(now, unix).to_string())).tooltip(move |window, cx| {
            let lines = timestamp_tooltip(unix);
            Tooltip::element(move |_, _| {
                v_flex().text_xs().children(lines.clone().map(|line| div().child(SharedString::from(line))))
            })
            .build(window, cx)
        }),
    }
}

/// A `key: value` code chip, truncated at `max_width`.
pub fn kv_chip(key: &str, value: &str, max_width: Pixels, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .max_w(max_width)
        .px_1p5()
        .rounded(px(4.))
        .bg(theme.info.opacity(0.12))
        .font_family(theme.mono_font_family.clone())
        .text_xs()
        .line_height(px(18.))
        .child(div().flex_none().text_color(theme.muted_foreground).child(SharedString::from(format!("{key}: "))))
        .child(div().min_w_0().truncate().child(SharedString::from(value.to_string())))
}

/// Centred icon + title + detail for "nothing here" situations.
pub fn empty_state(icon: IconName, title: impl Into<SharedString>, detail: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .p_6()
        .child(Icon::new(icon).size_6().text_color(theme.muted_foreground))
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title.into()))
        .child(div().max_w(px(460.)).text_xs().text_center().text_color(theme.muted_foreground).child(detail.into()))
}

/// Centred error with the full message in monospace and an optional hint. Append buttons with
/// `.child(..)`.
pub fn error_state(
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    hint: Option<SharedString>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .p_6()
        .child(Icon::new(IconName::TriangleAlert).size_6().text_color(theme.danger))
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title.into()))
        .child(error_text(message, cx).max_w(px(560.)))
        .children(
            hint.map(|hint| {
                div().max_w(px(460.)).text_xs().text_center().text_color(theme.muted_foreground).child(hint)
            }),
        )
}

/// A wrapped, selectable-looking block for the full text of an error.
pub fn error_text(message: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .px_2()
        .py_1()
        .rounded(theme.radius)
        .bg(theme.danger.opacity(0.1))
        .text_color(theme.danger)
        .font_family(theme.mono_font_family.clone())
        .text_xs()
        .child(message.into())
}

/// Centred spinner with a caption.
pub fn loading_state(caption: impl Into<SharedString>, cx: &App) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .child(Spinner::new())
        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(caption.into()))
}

/// A keycap hint for a keystroke such as `"cmd-k"` or `"/"`.
pub fn kbd(keys: &'static str) -> AnyElement {
    match Keystroke::parse(keys) {
        Ok(stroke) => Kbd::new(stroke).into_any_element(),
        Err(_) => Kbd::label(keys.to_string()).into_any_element(),
    }
}

/// Tooltip builder for `.tooltip(..)`: plain text.
pub fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

/// Tooltip builder for `.tooltip(..)`: text plus the shortcut that does the same.
pub fn tooltip_with_key(
    text: impl Into<SharedString>,
    keys: &'static str,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |window, cx| {
        let key = Keystroke::parse(keys).ok().map(Kbd::new);
        Tooltip::new(text.clone()).key_binding(key).build(window, cx)
    }
}

/// `text` with the fuzzy-matched byte `ranges` in bold.
pub fn highlighted(text: impl Into<SharedString>, ranges: &[Range<usize>]) -> StyledText {
    let text: SharedString = text.into();
    let len = text.len();
    let bold = HighlightStyle { font_weight: Some(FontWeight::BOLD), ..Default::default() };
    let highlights: Vec<_> = ranges
        .iter()
        .filter(|r| r.start < r.end && r.end <= len && text.is_char_boundary(r.start) && text.is_char_boundary(r.end))
        .map(|r| (r.clone(), bold))
        .collect();
    StyledText::new(text).with_highlights(highlights)
}

/// Small uppercase-free section label (sidebar groups, list headers).
pub fn section_label(text: impl Into<SharedString>, cx: &App) -> Div {
    div().text_xs().font_weight(FontWeight::MEDIUM).text_color(cx.theme().muted_foreground).child(text.into())
}

/// A list row with the shared hover and selection styling.
pub fn list_row(id: impl Into<ElementId>, selected: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let row = h_flex().id(id).w_full().items_center().rounded(px(5.)).cursor_default();
    if selected {
        row.bg(theme.list_active).text_color(theme.foreground)
    } else {
        let hover = theme.list_hover;
        row.hover(move |style| style.bg(hover))
    }
}

/// A round avatar with a gradient derived from `seed` (no network, stable across launches).
pub fn avatar(seed: &str, size: Pixels) -> Div {
    // FNV-1a: stable, unlike `DefaultHasher`.
    let hash = seed.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    let hue = (hash % 360) as f32 / 360.;
    let shift = 0.08 + ((hash >> 16) % 24) as f32 / 100.;
    let angle = ((hash >> 32) % 360) as f32;
    let from = gpui::hsla(hue, 0.62, 0.56, 1.);
    let to = gpui::hsla((hue + shift).fract(), 0.7, 0.44, 1.);
    div().size(size).flex_none().rounded_full().bg(linear_gradient(
        angle,
        linear_color_stop(from, 0.),
        linear_color_stop(to, 1.),
    ))
}

/// Small spinner for inline use.
pub fn spinner() -> Spinner {
    Spinner::new().small()
}

/// The app icon, embedded in the binary.
pub fn app_icon() -> gpui::Img {
    static ICON: std::sync::LazyLock<std::sync::Arc<gpui::Image>> = std::sync::LazyLock::new(|| {
        std::sync::Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Png,
            include_bytes!("../../../assets/128x128@2x.png").to_vec(),
        ))
    });
    gpui::img(ICON.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_are_grouped_in_threes() {
        let grouped = [0, 7, 999, 1000, 12345, 123456, 1234567].map(group_digits);
        assert_eq!(grouped, ["0", "7", "999", "1,000", "12,345", "123,456", "1,234,567"]);
    }

    #[test]
    fn now_is_after_2024() {
        assert!(now_unix() > 1_704_067_200);
    }
}
