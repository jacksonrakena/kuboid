//! Debug HUD (`cmd-shift-d`): engine counters and every live store, refreshed once a second.
//! The entity only exists while the HUD is visible, so it costs nothing when hidden.

use std::time::Duration;

use gpui::{
    App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, Window, div, px,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};
use kuboid_core::types::{EngineStats, WatchStatus};

use crate::components::status_dot;
use crate::detail::Pages;
use crate::session_state::ClusterSession;
use crate::stores::{StoreInfo, StoreScope, ui_stats};
use crate::theme::status_tone;

pub struct DebugHud {
    session: Entity<ClusterSession>,
    engine: EngineStats,
    stores: Vec<StoreInfo>,
    ui: ui_stats::Snapshot,
    /// UI counters per second, from the last two samples.
    rate: ui_stats::Snapshot,
    /// Page definitions: the summary line, then one line per definition error and per
    /// evaluation problem of the page shown last.
    pages: (String, Vec<String>),
    /// Resource metrics: the summary line, then one line per demand.
    metrics: (String, Vec<String>),
    _refresh: Task<()>,
}

impl DebugHud {
    pub fn new(session: Entity<ClusterSession>, cx: &mut Context<Self>) -> Self {
        let refresh = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |this, cx| this.sample(cx)).is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            session,
            engine: EngineStats::default(),
            stores: Vec::new(),
            ui: ui_stats::snapshot(),
            rate: ui_stats::Snapshot::default(),
            pages: (String::new(), Vec::new()),
            metrics: (String::new(), Vec::new()),
            _refresh: refresh,
        };
        this.sample(cx);
        this
    }

    fn sample(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        self.engine = session.session().stats();
        self.stores = session.registry().read(cx).snapshot(cx);
        self.metrics = crate::metrics::hud_lines(&session.metrics().read(cx).store().stats());
        let ui = ui_stats::snapshot();
        self.rate = ui.since(&self.ui);
        self.ui = ui;
        self.pages = pages_lines(cx.try_global::<Pages>());
        cx.notify();
    }

    /// One-line summary for the status bar.
    pub fn summary(&self) -> SharedString {
        format!(
            "{} req · {} · {} events · {} watches",
            self.engine.requests,
            bytes(self.engine.bytes_received),
            self.engine.watch_events,
            self.engine.active_table_watches + self.engine.active_object_watches
        )
        .into()
    }
}

/// `31 built-in · 2 user · 1 error`, then the errors and the open page's diagnostics.
fn pages_lines(pages: Option<&Pages>) -> (String, Vec<String>) {
    let Some(pages) = pages else { return ("not loaded yet".into(), Vec::new()) };
    let registry = pages.registry();
    let (builtin, user) = registry.counts();
    let errors = registry.errors();
    let mut summary = format!("{builtin} built-in · {user} user");
    if !errors.is_empty() {
        summary.push_str(&format!(" · {} {}", errors.len(), if errors.len() == 1 { "error" } else { "errors" }));
    }
    let lines = errors.iter().map(ToString::to_string).chain(pages.diagnostics().iter().map(|d| format!("page: {d}")));
    (summary, lines.collect())
}

fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KiB", n as f64 / 1024.),
        _ => format!("{:.1} MiB", n as f64 / 1_048_576.),
    }
}

fn status_text(status: &WatchStatus) -> String {
    match status {
        WatchStatus::Listing => "listing".into(),
        WatchStatus::Live => "live".into(),
        WatchStatus::Retrying { attempt, retry_in, .. } => format!("retry #{attempt} in {}s", retry_in.as_secs()),
        WatchStatus::Failed(error) => format!("failed: {:?}", error.kind),
    }
}

impl Render for DebugHud {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let stat = |label: &'static str, value: String| {
            h_flex().gap_2().child(div().w(px(110.)).text_color(muted).child(label)).child(SharedString::from(value))
        };
        let e = &self.engine;
        v_flex()
            .id("debug-hud")
            .occlude()
            .w(px(400.))
            .max_h(px(340.))
            .overflow_y_scroll()
            .p_3()
            .gap_1()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .shadow_lg()
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .child(div().font_weight(FontWeight::BOLD).child("Debug info"))
            .child(stat("Requests", e.requests.to_string()))
            .child(stat("Received", bytes(e.bytes_received)))
            .child(stat("Watch events", e.watch_events.to_string()))
            .child(stat("Re-lists", e.relists.to_string()))
            .child(stat("Errors", e.errors.to_string()))
            .child(stat(
                "Active watches",
                format!("{} table · {} object", e.active_table_watches, e.active_object_watches),
            ))
            .child(stat(
                "UI per second",
                format!(
                    "{} applies · {} notifies · {} renders",
                    self.rate.store_applies, self.rate.store_notifies, self.rate.renders
                ),
            ))
            .child(stat("Pages", self.pages.0.clone()))
            .children(
                self.pages.1.iter().map(|line| div().text_color(theme.warning).child(SharedString::from(line.clone()))),
            )
            .child(stat("Metrics", self.metrics.0.clone()))
            .children(
                self.metrics
                    .1
                    .iter()
                    .map(|line| div().pl(px(14.)).text_color(muted).child(SharedString::from(line.clone()))),
            )
            .child(
                div()
                    .pt_1()
                    .font_weight(FontWeight::BOLD)
                    .child(SharedString::from(format!("Stores ({})", self.stores.len()))),
            )
            .children(self.stores.is_empty().then(|| div().text_color(muted).child("No active stores")))
            .children(self.stores.iter().map(|info| {
                let mut scope = match &info.scope {
                    StoreScope::All => String::new(),
                    StoreScope::Namespace(ns) => format!(" @{ns}"),
                    StoreScope::Namespaces(names) => format!(" @{} namespaces", names.len()),
                };
                if let Some(selector) = info.query.field_selector.as_ref().or(info.query.label_selector.as_ref()) {
                    scope.push_str(&format!(" [{selector}]"));
                }
                let lease = match info.drops_in {
                    Some(left) => format!("idle, drops in {}s", left.as_secs()),
                    None => format!("{} subscriber{}", info.subscribers, if info.subscribers == 1 { "" } else { "s" }),
                };
                v_flex()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(status_dot(status_tone(&info.status), cx))
                            .child(SharedString::from(format!("{}{scope}", info.ty))),
                    )
                    .child(div().pl(px(14.)).text_color(muted).child(SharedString::from(format!(
                        "{} rows · {} · {lease}",
                        info.rows,
                        status_text(&info.status)
                    ))))
            }))
    }
}

/// Convenience for the workspace: the HUD's status-bar summary, if the HUD is open.
pub fn summary(hud: Option<&Entity<DebugHud>>, cx: &App) -> Option<SharedString> {
    hud.map(|hud| hud.read(cx).summary())
}
