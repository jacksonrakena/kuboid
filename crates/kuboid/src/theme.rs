//! Semantic colours derived from the active gpui-component theme, and the appearance preference.

use gpui::{App, Hsla, Window};
use gpui_component::{ActiveTheme as _, Theme, ThemeMode};
use kuboid_core::dashboard::Tone;
use kuboid_core::types::WatchStatus;

use crate::nav::ConnState;

/// Foreground colour of a semantic tone.
pub fn tone_color(tone: Tone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        Tone::Good => theme.success,
        Tone::Bad => theme.danger,
        Tone::Warn => theme.warning,
        Tone::Info => theme.info,
        Tone::Neutral => theme.muted_foreground,
    }
}

/// Tinted background for badges and chips of a tone.
pub fn tone_bg(tone: Tone, cx: &App) -> Hsla {
    match tone {
        Tone::Neutral => cx.theme().muted,
        _ => tone_color(tone, cx).opacity(0.16),
    }
}

pub fn conn_tone(state: ConnState) -> Tone {
    match state {
        ConnState::Idle => Tone::Neutral,
        ConnState::Live => Tone::Good,
        ConnState::Loading | ConnState::Reconnecting => Tone::Warn,
        ConnState::Failed => Tone::Bad,
    }
}

pub fn status_tone(status: &WatchStatus) -> Tone {
    conn_tone(ConnState::of(status))
}

/// Tone of a `Status`/`Phase` table cell, for any kind (pod phases and reasons, node conditions,
/// namespace and volume phases, ...). Bad wins over warn: `Init:CrashLoopBackOff` is bad.
pub fn cell_status_tone(text: &str) -> Tone {
    const BAD: &[&str] = &[
        "BackOff",
        "Error",
        "Failed",
        "ErrImage",
        "OOMKilled",
        "NotReady",
        "Lost",
        "Evicted",
        "Invalid",
        "Unschedulable",
        "DeadlineExceeded",
        "Unhealthy",
    ];
    const WARN: &[&str] = &[
        "Pending",
        "ContainerCreating",
        "PodInitializing",
        "Init:",
        "Terminating",
        "SchedulingDisabled",
        "Progressing",
        "Released",
        "Unknown",
    ];
    const GOOD: &[&str] =
        &["Running", "Active", "Bound", "Ready", "Completed", "Succeeded", "Complete", "Available", "Healthy", "True"];
    if BAD.iter().any(|bad| text.contains(bad)) {
        Tone::Bad
    } else if WARN.iter().any(|warn| text.contains(warn)) {
        Tone::Warn
    } else if GOOD.contains(&text) {
        Tone::Good
    } else {
        Tone::Neutral
    }
}

/// Tone of a `Ready` cell: `n/m` is good when everything is ready and there is something to be
/// ready. `None` for anything else (e.g. a node's `True`).
pub fn ready_tone(text: &str) -> Option<Tone> {
    let (ready, total) = text.split_once('/')?;
    let (ready, total) = (ready.trim().parse::<u64>().ok()?, total.trim().parse::<u64>().ok()?);
    Some(if ready == total && total > 0 { Tone::Good } else { Tone::Bad })
}

/// User's appearance preference; `System` follows the OS light/dark setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePref {
    pub fn next(self) -> Self {
        match self {
            ThemePref::System => ThemePref::Light,
            ThemePref::Light => ThemePref::Dark,
            ThemePref::Dark => ThemePref::System,
        }
    }
}

/// Applies `pref` to the whole app and repaints.
pub fn apply_theme(pref: ThemePref, window: Option<&mut Window>, cx: &mut App) {
    match pref {
        ThemePref::System => Theme::sync_system_appearance(window, cx),
        ThemePref::Light => Theme::change(ThemeMode::Light, window, cx),
        ThemePref::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    cx.refresh_windows();
}

#[cfg(test)]
mod tests {
    use kuboid_core::types::{ApiError, ApiErrorKind};

    use super::*;

    #[test]
    fn status_cells_map_to_tones() {
        let cases = [
            ("Running", Tone::Good),
            ("Completed", Tone::Good),
            ("Active", Tone::Good),
            ("Bound", Tone::Good),
            ("Ready", Tone::Good),
            ("Pending", Tone::Warn),
            ("ContainerCreating", Tone::Warn),
            ("Init:0/2", Tone::Warn),
            ("Terminating", Tone::Warn),
            ("Ready,SchedulingDisabled", Tone::Warn),
            ("Unknown", Tone::Warn),
            ("CrashLoopBackOff", Tone::Bad),
            ("ImagePullBackOff", Tone::Bad),
            ("Init:CrashLoopBackOff", Tone::Bad),
            ("ErrImagePull", Tone::Bad),
            ("OOMKilled", Tone::Bad),
            ("Error", Tone::Bad),
            ("NotReady", Tone::Bad),
            ("NotReady,SchedulingDisabled", Tone::Bad),
            ("Evicted", Tone::Bad),
            ("", Tone::Neutral),
            ("<none>", Tone::Neutral),
            ("Something else", Tone::Neutral),
        ];
        for (text, tone) in cases {
            assert_eq!(cell_status_tone(text), tone, "{text:?}");
        }
    }

    #[test]
    fn ready_cells_map_to_tones() {
        assert_eq!(ready_tone("3/3"), Some(Tone::Good));
        assert_eq!(ready_tone("1/1"), Some(Tone::Good));
        assert_eq!(ready_tone("2/3"), Some(Tone::Bad));
        assert_eq!(ready_tone("0/0"), Some(Tone::Bad));
        assert_eq!(ready_tone(" 2 / 2 "), Some(Tone::Good));
        assert_eq!(ready_tone("True"), None);
        assert_eq!(ready_tone("a/b"), None);
        assert_eq!(ready_tone(""), None);
    }

    #[test]
    fn connection_states_map_to_tones() {
        let error = ApiError { kind: ApiErrorKind::Forbidden, status: Some(403), message: "no".into() };
        assert_eq!(conn_tone(ConnState::Idle), Tone::Neutral);
        assert_eq!(status_tone(&WatchStatus::Live), Tone::Good);
        assert_eq!(status_tone(&WatchStatus::Listing), Tone::Warn);
        assert_eq!(status_tone(&WatchStatus::Failed(error)), Tone::Bad);
    }

    #[test]
    fn theme_preference_cycles_and_serialises() {
        assert_eq!(ThemePref::default(), ThemePref::System);
        assert_eq!(ThemePref::System.next().next().next(), ThemePref::System);
        assert_eq!(serde_json::to_string(&ThemePref::Dark).ok().as_deref(), Some("\"dark\""));
        assert_eq!(serde_json::from_str::<ThemePref>("\"light\"").ok(), Some(ThemePref::Light));
    }
}
