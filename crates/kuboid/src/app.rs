//! `KuboidApp`: the root view, switching between the welcome screen and the workspace, plus
//! the quit flow.

use std::time::Duration;

use gpui::{
    App, AppContext as _, BorrowAppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, Subscription, Task, Window, div,
};
use gpui_component::{ActiveTheme as _, Theme};

use crate::actions::{APP_CONTEXT, CycleTheme, Disconnect};
use crate::persist::Persist;
use crate::session_state::{ActiveSession, ClusterSession, ConnectTarget, Tokio, close_session};
use crate::theme::{ThemePref, apply_theme};
use crate::welcome::{Welcome, WelcomeConnected};
use crate::workspace::{Workspace, WorkspaceEvent};

/// How long quitting waits for the session to close and providers to clean up.
const QUIT_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a termination the app cannot defer (Dock > Quit, logout, restart) may block for
/// that cleanup. GPUI itself grants quit handlers only 200 ms.
const TERMINATE_TIMEOUT: Duration = Duration::from_millis(1500);

/// The KITT provider, kept for `cleanup_all()` at quit.
#[cfg(feature = "kitt")]
pub struct Kitt(pub std::sync::Arc<kuboid_kitt::KittProvider>);
#[cfg(feature = "kitt")]
impl gpui::Global for Kitt {}

/// Everything that has to be undone before the process exits: the active session is closed
/// (running its provider's cleanup hook), sessions already being closed and, with
/// `wait_for_connects`, connect flows being cancelled are waited for, and finally the KITT
/// provider removes whatever credentials it still has on disk.
fn cleanup(cx: &mut App, wait_for_connects: bool) -> impl Future<Output = ()> + Send + 'static {
    let rt = Tokio::handle(cx);
    let active = cx.global_mut::<ActiveSession>();
    let pending = active.pending().clone();
    // Counted like every other close, so whoever else waits (a termination arriving while a
    // quit is under way) waits for this one too.
    if let Some(session) = active.session.take() {
        pending.close(session, &rt);
    }
    #[cfg(feature = "kitt")]
    let kitt = cx.try_global::<Kitt>().map(|kitt| kitt.0.clone());
    async move {
        pending.settled(wait_for_connects).await;
        #[cfg(feature = "kitt")]
        if let Some(kitt) = kitt {
            kitt.cleanup_all().await;
        }
    }
}

/// Runs [`cleanup`], bounded by [`QUIT_TIMEOUT`]. The task resolves when it is safe to exit.
pub fn shutdown(cx: &mut App) -> Task<()> {
    cx.global_mut::<ActiveSession>().begin_quit();
    let cleanup = cleanup(cx, true);
    let join = Tokio::handle(cx).spawn(async move {
        if tokio::time::timeout(QUIT_TIMEOUT, cleanup).await.is_err() {
            tracing::warn!("cleanup did not finish within {QUIT_TIMEOUT:?}");
        }
    });
    cx.background_executor().spawn(async move {
        join.await.ok();
    })
}

/// Quits the app after [`shutdown`]. Safe to call more than once.
pub fn quit(cx: &mut App) {
    // From here on no session is installed any more, and connects in flight are cancelled.
    if cx.global_mut::<ActiveSession>().begin_quit() {
        return;
    }
    let done = shutdown(cx);
    cx.spawn(async move |cx| {
        done.await;
        cx.update(|cx| {
            cx.global_mut::<ActiveSession>().cleaned = true;
            cx.quit();
        });
    })
    .detach();
}

/// The app is terminating without having gone through [`quit`] (Dock > Quit, logout, restart,
/// an AppleScript `quit`): the process exits as soon as this returns, so the cleanup is waited
/// for right here, on the main thread, for at most [`TERMINATE_TIMEOUT`]. A no-op after `quit`.
pub fn terminate(cx: &mut App) {
    if std::mem::replace(&mut cx.global_mut::<ActiveSession>().cleaned, true) {
        return;
    }
    cx.global_mut::<ActiveSession>().begin_quit();
    // Captured first: `cleanup_all` forgets a path as soon as it starts on it.
    #[cfg(feature = "kitt")]
    let issued = cx.try_global::<Kitt>().map(|kitt| kitt.0.live_kubeconfigs()).unwrap_or_default();
    // The main thread is blocked below, so cancelled connect flows cannot unwind meanwhile:
    // waiting for them would only run into the timeout.
    let cleanup = cleanup(cx, false);
    let (done, finished) = std::sync::mpsc::channel();
    Tokio::handle(cx).spawn(async move {
        cleanup.await;
        done.send(()).ok();
    });
    if finished.recv_timeout(TERMINATE_TIMEOUT).is_err() {
        tracing::warn!("cleanup did not finish within {TERMINATE_TIMEOUT:?} of being asked to terminate");
    }
    #[cfg(feature = "kitt")]
    remove_leftovers(&issued);
}

/// Last resort when terminating: credentials files the provider issued that its own cleanup
/// did not get to in time are removed directly.
#[cfg(feature = "kitt")]
fn remove_leftovers(issued: &[std::path::PathBuf]) {
    for path in issued {
        match std::fs::remove_file(path) {
            Ok(()) => tracing::warn!("removed {} directly: provider cleanup did not finish", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!("could not remove {}: {error}", path.display()),
        }
    }
}

enum Screen {
    Welcome(Entity<Welcome>),
    Workspace(Entity<Workspace>),
}

pub struct KuboidApp {
    screen: Screen,
    focus_handle: FocusHandle,
    /// Subscription to the current screen's events.
    _screen: Subscription,
    switching: Option<Task<()>>,
    _appearance: Subscription,
}

impl KuboidApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (screen, subscription) = Self::welcome_screen(window, cx);
        let appearance = cx.observe_window_appearance(window, |_, window, cx| {
            if Persist::get(cx).theme == ThemePref::System {
                Theme::sync_system_appearance(Some(window), cx);
            }
        });
        if Persist::get(cx).theme == ThemePref::System {
            Theme::sync_system_appearance(Some(window), cx);
        }
        let this = Self {
            screen,
            focus_handle: cx.focus_handle(),
            _screen: subscription,
            switching: None,
            _appearance: appearance,
        };
        // Development and self-test: skip the welcome screen.
        if let Some(id) = std::env::var("KUBOID_DEMO").ok().filter(|id| !id.is_empty())
            && let Screen::Welcome(welcome) = &this.screen
        {
            welcome.update(cx, |welcome, cx| welcome.connect_to(ConnectTarget::by_id("demo", &id), cx));
        }
        this
    }

    pub fn workspace(&self) -> Option<&Entity<Workspace>> {
        match &self.screen {
            Screen::Workspace(workspace) => Some(workspace),
            Screen::Welcome(_) => None,
        }
    }

    pub fn welcome(&self) -> Option<&Entity<Welcome>> {
        match &self.screen {
            Screen::Welcome(welcome) => Some(welcome),
            Screen::Workspace(_) => None,
        }
    }

    fn welcome_screen(window: &mut Window, cx: &mut Context<Self>) -> (Screen, Subscription) {
        let welcome = cx.new(|cx| Welcome::new(window, cx));
        let subscription =
            cx.subscribe_in(&welcome, window, |this: &mut Self, welcome, _: &WelcomeConnected, window, cx| {
                if let Some(connected) = welcome.update(cx, |welcome, _| welcome.take_connected()) {
                    if ActiveSession::quitting(cx) {
                        // Quitting has already collected the session to close: this one came
                        // too late to be shown and must not be left behind.
                        close_session(connected.session.clone(), cx).detach();
                        return;
                    }
                    cx.update_global::<ActiveSession, _>(|active, _| active.session = Some(connected.session.clone()));
                    let session = cx.new(|cx| ClusterSession::new(connected, cx));
                    let workspace = cx.new(|cx| Workspace::new(session, window, cx));
                    this._screen = cx.subscribe_in(
                        &workspace,
                        window,
                        |this: &mut Self, _, event: &WorkspaceEvent, window, cx| match event {
                            WorkspaceEvent::SwitchCluster(target) => this.switch_cluster(target.clone(), window, cx),
                            WorkspaceEvent::CycleTheme => this.cycle_theme(window, cx),
                        },
                    );
                    this.screen = Screen::Workspace(workspace);
                    cx.notify();
                }
            });
        window.set_window_title("Kuboid");
        (Screen::Welcome(welcome), subscription)
    }

    /// Closes the current session and returns to the welcome screen. With a target, connects
    /// to it once the old session has finished closing.
    fn switch_cluster(&mut self, target: Option<ConnectTarget>, window: &mut Window, cx: &mut Context<Self>) {
        let Screen::Workspace(workspace) = &self.screen else { return };
        let session = workspace.read(cx).session().clone();
        let closed = session.update(cx, |session, cx| session.close(cx));
        cx.global_mut::<ActiveSession>().session = None;
        // Dropping the workspace and the session entity drops every store with them.
        let (screen, subscription) = Self::welcome_screen(window, cx);
        self.screen = screen;
        self._screen = subscription;
        self.switching = Some(cx.spawn(async move |this, cx| {
            closed.await;
            let Some(target) = target else { return };
            this.update(cx, |this, cx| {
                if let Screen::Welcome(welcome) = &this.screen {
                    welcome.update(cx, |welcome, cx| welcome.connect_to(target, cx));
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pref = Persist::update(cx, |state| {
            state.theme = state.theme.next();
            state.theme
        });
        apply_theme(pref, Some(window), cx);
        cx.notify();
    }
}

impl Focusable for KuboidApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for KuboidApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .id("kuboid")
            .key_context(APP_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Disconnect, window, cx| this.switch_cluster(None, window, cx)))
            .on_action(cx.listener(|this, _: &CycleTheme, window, cx| this.cycle_theme(window, cx)))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .child(match &self.screen {
                Screen::Welcome(welcome) => welcome.clone().into_any_element(),
                Screen::Workspace(workspace) => workspace.clone().into_any_element(),
            })
    }
}
