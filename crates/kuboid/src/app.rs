//! The quit flow: closing every session exactly once and letting providers clean up, whether
//! the app quits by itself or is told to terminate.

use std::time::Duration;

use gpui::{App, Task};

use crate::persist::Persist;
use crate::session_state::Tokio;
use crate::sessions::Sessions;
use crate::windows::Windows;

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
    let pending = cx.global::<Sessions>().pending().clone();
    // Counted like every other close, so whoever else waits (a termination arriving while a
    // quit is under way) waits for these too. Draining empties the registry: a second cleanup
    // finds nothing, so every session is closed exactly once.
    for session in Sessions::drain(cx) {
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
    cx.global_mut::<Sessions>().begin_quit();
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
    // The windows as they are now come back at the next start, whatever closes from here on.
    Windows::freeze(cx);
    Persist::flush(cx);
    // From here on no session is installed any more, and connects in flight are cancelled.
    if cx.global_mut::<Sessions>().begin_quit() {
        return;
    }
    let done = shutdown(cx);
    cx.spawn(async move |cx| {
        done.await;
        cx.update(|cx| {
            cx.global_mut::<Sessions>().cleaned = true;
            cx.quit();
        });
    })
    .detach();
}

/// The app is terminating without having gone through [`quit`] (Dock > Quit, logout, restart,
/// an AppleScript `quit`): the process exits as soon as this returns, so the cleanup is waited
/// for right here, on the main thread, for at most [`TERMINATE_TIMEOUT`]. A no-op after `quit`.
pub fn terminate(cx: &mut App) {
    if std::mem::replace(&mut cx.global_mut::<Sessions>().cleaned, true) {
        return;
    }
    cx.global_mut::<Sessions>().begin_quit();
    Windows::freeze(cx);
    Persist::flush(cx);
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
