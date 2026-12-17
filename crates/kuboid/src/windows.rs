//! `Windows`: every open window and its shell, and what concerns more than one of them: moving
//! a tab between windows, reopening what was closed, and saving and restoring the layout.
//!
//! Its functions read the shells, so they run when no shell is being updated: from `cx.defer`,
//! a task or an app-level callback. The exceptions say so.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, DisplayId, Entity, Global, Pixels, Point, SharedString, Size, Task,
    WeakEntity, Window, WindowBounds, WindowId, WindowOptions, point, px, size,
};
use gpui_component::{Root, TitleBar};

use crate::nav::TabId;
use crate::persist::{Persist, SavedBounds, SavedMode, SavedTab, SavedWindow};
use crate::tab::{Tab, TabInit};
use crate::tab_drag::{TabDrag, WindowGeo};
use crate::window_shell::{Place, ShellInit, WindowShell};

/// Whether a tab moved to another window keeps its live views (panes, selection, scroll,
/// editors). With `false` it is rebuilt there from its saved state: the session is shared
/// either way, so nothing reconnects; selection and scroll are lost.
pub const MOVE_LIVE: bool = true;
/// How many closed tabs and windows "reopen closed tab" remembers.
const MAX_CLOSED: usize = 20;
const SAVE_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_SIZE: Size<Pixels> = Size { width: px(1400.), height: px(750.) };
const MIN_SIZE: Size<Pixels> = Size { width: px(800.), height: px(400.) };
/// How far a window opened next to another is offset from it.
pub const CASCADE: Pixels = px(24.);

struct ShellEntry {
    window: AnyWindowHandle,
    shell: WeakEntity<WindowShell>,
}

/// What "reopen closed tab" brings back.
pub enum Closed {
    /// A tab, with the window it was in and where.
    Tab {
        saved: SavedTab,
        window: WindowId,
        index: usize,
    },
    Window(SavedWindow),
}

/// Where a tab is moved to.
pub enum MoveTo {
    /// Another window (or its own), at `index` (clamped).
    Window { window: WindowId, index: usize },
    /// A window of its own: at `bounds`, or next to the one it leaves.
    NewWindow { bounds: Option<Bounds<Pixels>>, display: Option<DisplayId> },
}

/// Where a new window goes.
pub enum Placement {
    /// Centred on the primary display at the default size.
    Default,
    At {
        bounds: WindowBounds,
        display: Option<DisplayId>,
    },
}

/// A tab on its way from one window to another.
pub(crate) enum Moving {
    Live(Entity<Tab>),
    Saved(SavedTab),
}

/// Where a moving tab waits until its new window takes it. A window that could not be opened
/// (or is gone) leaves it here, and it is put back where it came from.
type Parcel = Rc<RefCell<Option<Moving>>>;

pub struct Windows {
    shells: Vec<ShellEntry>,
    /// Newest last. Memory only.
    closed: VecDeque<Closed>,
    next_tab: u64,
    /// Whether the layout is kept in the saved state (not in demo mode).
    persist: bool,
    /// Quitting, or the last window closed: the layout saved then is the one to keep.
    frozen: bool,
    save: Option<Task<()>>,
    /// Windows that are not on screen take dragged tabs all the same. For the self-test only,
    /// which runs behind whatever else is on the screen.
    hit_hidden: bool,
}

impl Global for Windows {}

impl Windows {
    pub fn new(persist: bool, hit_hidden: bool) -> Self {
        let (shells, closed) = (Vec::new(), VecDeque::new());
        Self { shells, closed, next_tab: 0, persist, frozen: false, save: None, hit_hidden }
    }

    pub fn next_tab_id(cx: &mut App) -> TabId {
        let windows = cx.global_mut::<Windows>();
        windows.next_tab += 1;
        TabId(windows.next_tab)
    }

    /// Whether the saved layout is brought back at start (and kept up to date afterwards).
    pub fn persists(cx: &App) -> bool {
        cx.global::<Windows>().persist
    }

    // ----- opening and closing -----

    /// Opens a window. Resolves to its handle once it exists; `None` when it could not be
    /// opened (what it was to show is lost then).
    pub fn open(init: ShellInit, placement: Placement, cx: &mut App) -> Task<Option<AnyWindowHandle>> {
        Self::open_with(move || init, placement, cx)
    }

    /// [`Windows::open`] for content that must not be lost with a window that never opens:
    /// `init` is only asked for once the window exists.
    fn open_with(
        init: impl FnOnce() -> ShellInit + 'static,
        placement: Placement,
        cx: &mut App,
    ) -> Task<Option<AnyWindowHandle>> {
        let (bounds, display_id) = match placement {
            Placement::Default => (WindowBounds::Windowed(Bounds::centered(None, DEFAULT_SIZE, cx)), None),
            Placement::At { bounds, display } => (bounds, display),
        };
        let options = WindowOptions {
            window_bounds: Some(bounds),
            window_min_size: Some(MIN_SIZE),
            display_id,
            ..TitleBar::window_options()
        };
        let opening = cx.open_window(options, |window, cx| {
            let shell = cx.new(|cx| WindowShell::new(init(), window, cx));
            Self::register(&shell, window, cx);
            cx.new(|cx| Root::new(shell, window, cx))
        });
        cx.spawn(async move |_| match opening.await {
            Ok(window) => Some(window.into()),
            Err(error) => {
                tracing::warn!("could not open a window: {error:#}");
                None
            }
        })
    }

    fn register(shell: &Entity<WindowShell>, window: &mut Window, cx: &mut App) {
        let handle = window.window_handle();
        cx.global_mut::<Windows>().shells.push(ShellEntry { window: handle, shell: shell.downgrade() });
        // The window's close button: the same as "close window".
        let weak = shell.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if let Some(shell) = weak.upgrade() {
                let saved = shell.read(cx).saved_window(cx);
                Self::window_closing(window.window_handle().window_id(), saved, cx);
            }
            true
        });
        Self::schedule_save(cx);
    }

    /// The window `id`, showing `saved`, is about to close. The last window's layout is kept
    /// for the next start; any other window can be reopened. Called by the window's own shell
    /// (which cannot be read meanwhile, hence `saved`).
    pub fn window_closing(id: WindowId, saved: SavedWindow, cx: &mut App) {
        let windows = cx.global_mut::<Windows>();
        if !windows.shells.iter().any(|entry| entry.window.window_id() == id) {
            return;
        }
        windows.shells.retain(|entry| entry.window.window_id() != id);
        if windows.shells.is_empty() {
            Self::freeze_as(vec![saved], cx);
        } else {
            Self::push_closed(Closed::Window(saved), cx);
            Self::schedule_save(cx);
        }
        Self::drag_source_gone(id, cx);
    }

    /// The window `id` is closing or gone. A tab dragged out of it has nowhere to be released
    /// from any more: the drag ends, or its state would outlive it (and swallow the next
    /// escape, wherever it is pressed).
    fn drag_source_gone(id: WindowId, cx: &mut App) {
        let dragged_from = cx.try_global::<TabDrag>().and_then(|drag| drag.0.as_ref()).map(|drag| drag.source);
        if dragged_from == Some(id) {
            // Once the window that is closing right now has let go.
            cx.defer(Self::cancel_drag);
        }
    }

    /// A window is gone, however it went. `true` when it was the last one.
    pub fn window_closed(id: WindowId, cx: &mut App) -> bool {
        let windows = cx.global_mut::<Windows>();
        windows.shells.retain(|entry| entry.window.window_id() != id && entry.shell.upgrade().is_some());
        let none_left = windows.shells.is_empty();
        if !none_left {
            Self::schedule_save(cx);
        }
        Self::drag_source_gone(id, cx);
        crate::cluster_identity::OpenTabs::remove(id, cx);
        none_left
    }

    /// Every open window with its shell, in the order they were opened.
    pub fn shells(cx: &App) -> Vec<(AnyWindowHandle, Entity<WindowShell>)> {
        let entries = cx.global::<Windows>().shells.iter();
        entries.filter_map(|entry| Some((entry.window, entry.shell.upgrade()?))).collect()
    }

    fn shell_of(id: WindowId, cx: &App) -> Option<(AnyWindowHandle, Entity<WindowShell>)> {
        Self::shells(cx).into_iter().find(|(window, _)| window.window_id() == id)
    }

    /// The window and shell holding `tab`, and its index there.
    pub fn locate(tab: TabId, cx: &App) -> Option<(AnyWindowHandle, Entity<WindowShell>, usize)> {
        Self::shells(cx).into_iter().find_map(|(window, shell)| {
            let index = shell.read(cx).index_of(tab)?;
            Some((window, shell, index))
        })
    }

    /// The other windows, named by their active tab: where a tab can be moved to. Reads every
    /// shell but `here`'s.
    pub fn others(here: AnyWindowHandle, cx: &App) -> Vec<(WindowId, SharedString)> {
        let others = Self::shells(cx).into_iter().filter(|(window, _)| *window != here);
        others
            .map(|(window, shell)| {
                let shell = shell.read(cx);
                let title = shell.active_tab().map(|tab| tab.read(cx).title().clone());
                let name = match title {
                    Some(title) => crate::cluster_identity::plain_tab_label(&title, title.identity(cx).as_ref()),
                    None => "Window".to_string(),
                };
                let label = match shell.tab_count() {
                    0 | 1 => name,
                    more => format!("{name} and {} more", more - 1),
                };
                (window.window_id(), label.into())
            })
            .collect()
    }

    /// Shows the open tab `tab`, in whichever window it is, and brings that window forward.
    pub fn activate_tab(tab: TabId, cx: &mut App) {
        let Some((window, shell, index)) = Self::locate(tab, cx) else { return };
        window
            .update(cx, |_, window, cx| {
                shell.update(cx, |shell, cx| shell.activate(index, window, cx));
                window.activate_window();
            })
            .ok();
    }

    /// The open tabs as the Window menu lists them, window by window: the tab's id and its
    /// name in words (see `cluster_identity::plain_tab_label`).
    pub fn menu_tabs(cx: &App) -> Vec<Vec<(u64, String)>> {
        let mut windows: Vec<(WindowId, Vec<(u64, String)>)> = Vec::new();
        for tab in crate::cluster_identity::OpenTabs::all(cx) {
            let name = crate::cluster_identity::plain_tab_label(&tab.title, tab.title.identity(cx).as_ref());
            match windows.iter_mut().find(|(window, _)| *window == tab.window) {
                Some((_, tabs)) => tabs.push((tab.id.0, name)),
                None => windows.push((tab.window, vec![(tab.id.0, name)])),
            }
        }
        windows.into_iter().map(|(_, tabs)| tabs).collect()
    }

    // ----- moving tabs -----

    /// Moves a tab to another window or into a new one. A window left without tabs closes. A
    /// tab that cannot arrive (its target is gone, the new window could not be opened) goes
    /// back where it was.
    pub fn move_tab(tab: TabId, to: MoveTo, cx: &mut App) {
        let Some((source, source_shell, was_at)) = Self::locate(tab, cx) else { return };
        match to {
            MoveTo::Window { window: target, index } => {
                let Some((target, target_shell)) = Self::shell_of(target, cx) else { return };
                if target == source {
                    return;
                }
                let Some(parcel) = Self::take(tab, source, &source_shell, cx) else { return };
                let arrival = parcel.clone();
                let arrived = target.update(cx, |_, window, cx| {
                    let Some(moving) = arrival.borrow_mut().take() else { return };
                    target_shell.update(cx, |shell, cx| shell.receive(moving, index, window, cx));
                    window.activate_window();
                });
                if arrived.is_err() {
                    return Self::put_back(&parcel, source, &source_shell, was_at, cx);
                }
                Self::close_if_empty(source, &source_shell, cx);
            }
            MoveTo::NewWindow { bounds, display } => {
                let placement = match bounds {
                    Some(bounds) => Placement::At { bounds: WindowBounds::Windowed(bounds), display },
                    None => Self::beside(source, cx),
                };
                let Some(parcel) = Self::take(tab, source, &source_shell, cx) else { return };
                let arrival = parcel.clone();
                let init = move || match arrival.borrow_mut().take() {
                    Some(Moving::Live(tab)) => ShellInit::Adopt(Some(tab)),
                    Some(Moving::Saved(saved)) => ShellInit::Tab(TabInit::Saved(saved)),
                    None => ShellInit::Adopt(None),
                };
                let opening = Self::open_with(init, placement, cx);
                cx.spawn(async move |cx| {
                    let opened = opening.await;
                    cx.update(|cx| {
                        if opened.is_some() {
                            Self::close_if_empty(source, &source_shell, cx);
                        } else {
                            // The window never took the tab: closing the one it came from now
                            // would lose it, and with the last window the saved layout too.
                            Self::put_back(&parcel, source, &source_shell, was_at, cx);
                        }
                    });
                })
                .detach();
            }
        }
    }

    /// Takes `tab` out of its window.
    fn take(tab: TabId, source: AnyWindowHandle, shell: &Entity<WindowShell>, cx: &mut App) -> Option<Parcel> {
        let detached = source.update(cx, |_, window, cx| shell.update(cx, |shell, cx| shell.detach(tab, window, cx)));
        let tab = detached.ok().flatten()?;
        let moving = if MOVE_LIVE { Moving::Live(tab) } else { Moving::Saved(tab.read(cx).to_saved(cx)) };
        Some(Rc::new(RefCell::new(Some(moving))))
    }

    /// A tab that could not arrive goes back into the window it was taken from, at `index`.
    /// Should that window be gone as well, the tab is kept for "reopen closed tab". A window
    /// that is left with no tab at all (the tab was lost on the way) shows a cluster picker.
    fn put_back(parcel: &Parcel, source: AnyWindowHandle, shell: &Entity<WindowShell>, index: usize, cx: &mut App) {
        let returning = parcel.clone();
        let returned = source.update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| match returning.borrow_mut().take() {
                Some(moving) => shell.receive(moving, index, window, cx),
                None if shell.tab_count() == 0 => {
                    shell.open_tab(TabInit::Picker { autoconnect: None }, Place::End, true, window, cx);
                }
                None => {}
            });
        });
        if returned.is_err()
            && let Some(moving) = parcel.borrow_mut().take()
        {
            let saved = match moving {
                Moving::Live(tab) => tab.read(cx).to_saved(cx),
                Moving::Saved(saved) => saved,
            };
            Self::push_closed(Closed::Tab { saved, window: source.window_id(), index }, cx);
        }
    }

    /// A window whose last tab moved away closes, without a trace: there is nothing to reopen.
    fn close_if_empty(window: AnyWindowHandle, shell: &Entity<WindowShell>, cx: &mut App) {
        if shell.read(cx).tab_count() > 0 {
            return;
        }
        cx.global_mut::<Windows>().shells.retain(|entry| entry.window != window);
        crate::cluster_identity::OpenTabs::remove(window.window_id(), cx);
        window.update(cx, |_, window, _| window.remove_window()).ok();
        Self::drag_source_gone(window.window_id(), cx);
        Self::schedule_save(cx);
    }

    /// A little down and to the right of `window`, at its size.
    pub fn beside(window: AnyWindowHandle, cx: &mut App) -> Placement {
        let placed = window.update(cx, |_, window, cx| {
            let bounds = match window.window_bounds() {
                WindowBounds::Windowed(bounds) | WindowBounds::Maximized(bounds) | WindowBounds::Fullscreen(bounds) => {
                    bounds
                }
            };
            (bounds + point(CASCADE, CASCADE), window.display(cx).map(|display| display.id()))
        });
        match placed {
            Ok((bounds, display)) => Placement::At { bounds: WindowBounds::Windowed(bounds), display },
            Err(_) => Placement::Default,
        }
    }

    // ----- dragging: what the source window needs to know about the others -----

    /// Every window as the drag sees it, front to back. `mine` describes the window asking,
    /// whose shell is being updated and cannot be read.
    pub fn geometry(mine: WindowGeo, cx: &App) -> Vec<WindowGeo> {
        let shells = Self::shells(cx);
        let hit_hidden = cx.global::<Windows>().hit_hidden;
        let order = cx.window_stack().unwrap_or_else(|| shells.iter().map(|(window, _)| *window).collect());
        let mut windows = Vec::with_capacity(shells.len());
        for window in order {
            let id = window.window_id();
            if id == mine.id {
                windows.push(mine);
            } else if let Some((_, shell)) = shells.iter().find(|(other, _)| *other == window) {
                let geo = shell.read(cx).geo(id);
                windows.push(WindowGeo { visible: geo.visible || hit_hidden, ..geo });
            }
        }
        if !windows.iter().any(|window| window.id == mine.id) {
            windows.insert(0, mine);
        }
        windows
    }

    /// A tab is being dragged over the strip of `window`, at `x` there: an overflowing strip
    /// scrolls when that is near one of its ends.
    pub fn autoscroll(window: WindowId, x: Pixels, cx: &mut App) {
        if let Some((_, shell)) = Self::shell_of(window, cx) {
            shell.update(cx, |shell, cx| shell.autoscroll(x, cx));
        }
    }

    /// Gives up the drag under way: the tab goes back to where it was in its window. Safe to
    /// call from any window, or when the window the drag began in is gone.
    pub fn cancel_drag(cx: &mut App) {
        let Some(source) = cx.try_global::<TabDrag>().and_then(|drag| drag.0.as_ref()).map(|drag| drag.source) else {
            return;
        };
        if let Some((window, shell)) = Self::shell_of(source, cx)
            && window.update(cx, |_, window, cx| shell.update(cx, |shell, cx| shell.cancel_drag(window, cx))).is_ok()
        {
            return;
        }
        // Its window is gone, and the drag with it: GPUI's own drag (the ghost, the cursor,
        // hovers held back) is ended through whichever window is left.
        cx.global_mut::<TabDrag>().0 = None;
        for (window, _) in Self::shells(cx) {
            if window.update(cx, |_, window, cx| cx.stop_active_drag(window)).is_ok() {
                break;
            }
        }
    }

    // ----- closed tabs and windows -----

    pub fn push_closed(closed: Closed, cx: &mut App) {
        push_capped(&mut cx.global_mut::<Windows>().closed, closed, MAX_CLOSED);
    }

    /// How many closed tabs and windows can be reopened.
    pub fn closed_count(cx: &App) -> usize {
        cx.global::<Windows>().closed.len()
    }

    /// Brings back what was closed last: a tab where it was (in the window `here` when its own
    /// is gone), or a whole window.
    pub fn reopen_closed(here: AnyWindowHandle, cx: &mut App) {
        match cx.global_mut::<Windows>().closed.pop_back() {
            None => {}
            Some(Closed::Window(saved)) => Self::restore(vec![saved], cx),
            Some(Closed::Tab { saved, window, index }) => {
                let target = Self::shell_of(window, cx).or_else(|| Self::shell_of(here.window_id(), cx));
                let Some((window, shell)) = target else { return };
                window
                    .update(cx, |_, window, cx| {
                        shell.update(cx, |shell, cx| {
                            let index = index.min(shell.tab_count());
                            shell.open_tab(TabInit::Saved(saved), Place::At(index), true, window, cx);
                        });
                        window.activate_window();
                    })
                    .ok();
            }
        }
    }

    // ----- the saved layout -----

    /// Every window and its tabs, as the state file keeps them.
    pub fn snapshot(cx: &App) -> Vec<SavedWindow> {
        let shells = Self::shells(cx).into_iter();
        shells.map(|(_, shell)| shell.read(cx).saved_window(cx)).filter(|window| !window.tabs.is_empty()).collect()
    }

    /// What the app starts with: the windows it had when it last quit, or a first window when
    /// there were none (or none of them could be opened). Resolves to one of them.
    pub fn launch(saved: Vec<SavedWindow>, cx: &mut App) -> Task<Option<AnyWindowHandle>> {
        let restoring: Vec<_> = saved.into_iter().map(|window| Self::restore_window(window, cx)).collect();
        cx.spawn(async move |cx| {
            let mut first = None;
            for opening in restoring {
                let opened = opening.await;
                first = first.or(opened);
            }
            match first {
                Some(window) => Some(window),
                None => cx.update(|cx| Self::open(ShellInit::Launch, Placement::Default, cx)).await,
            }
        })
    }

    /// Opens saved windows again (see [`Windows::restore_window`]).
    pub fn restore(saved: Vec<SavedWindow>, cx: &mut App) {
        for window in saved {
            Self::restore_window(window, cx).detach();
        }
    }

    /// Opens a saved window: where it was when its display is still there and the place can
    /// be reached, else centred. None of its tabs connects before it is shown.
    fn restore_window(window: SavedWindow, cx: &mut App) -> Task<Option<AnyWindowHandle>> {
        let displays = cx.displays();
        let display = window.display.as_ref().and_then(|uuid| {
            displays.iter().find(|display| display.uuid().is_ok_and(|found| found.to_string() == *uuid))
        });
        let (size, origin) = restore_bounds(window.bounds, display.map(|display| display.visible_bounds()));
        let display = display.map(|display| display.id());
        let bounds = match origin {
            Some(origin) => Bounds { origin, size },
            None => Bounds::centered(display, size, cx),
        };
        let bounds = match window.mode {
            SavedMode::Windowed => WindowBounds::Windowed(bounds),
            SavedMode::Maximized => WindowBounds::Maximized(bounds),
            SavedMode::Fullscreen => WindowBounds::Fullscreen(bounds),
        };
        let init = ShellInit::Tabs { saved: window.tabs, active: window.active };
        Self::open(init, Placement::At { bounds, display }, cx)
    }

    /// Saves the layout shortly: called on every change to it, from anywhere. A save that is
    /// already on its way is left alone (it takes the layout as it is when it runs), so a
    /// steady stream of changes cannot put it off for ever.
    pub fn schedule_save(cx: &mut App) {
        let Some(windows) = cx.try_global::<Windows>() else { return };
        if windows.frozen || !windows.persist || windows.save.is_some() {
            return;
        }
        let save = cx.spawn(async move |cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            cx.update(|cx| {
                // This runs inside that very task.
                if let Some(task) = cx.global_mut::<Windows>().save.take() {
                    task.detach();
                }
                if !cx.global::<Windows>().frozen {
                    let snapshot = Self::snapshot(cx);
                    Persist::update(cx, |state| state.windows = snapshot);
                }
            });
        });
        cx.global_mut::<Windows>().save = Some(save);
    }

    /// The app is quitting: the layout as it is now is the one to come back to, whatever
    /// closes from here on.
    pub fn freeze(cx: &mut App) {
        if !cx.global::<Windows>().frozen {
            let snapshot = Self::snapshot(cx);
            Self::freeze_as(snapshot, cx);
        }
    }

    fn freeze_as(snapshot: Vec<SavedWindow>, cx: &mut App) {
        let windows = cx.global_mut::<Windows>();
        if std::mem::replace(&mut windows.frozen, true) {
            return;
        }
        windows.save = None;
        if windows.persist {
            Persist::update(cx, |state| state.windows = snapshot);
        }
    }
}

/// Adds `item` as the newest, dropping the oldest beyond `max`.
fn push_capped<T>(stack: &mut VecDeque<T>, item: T, max: usize) {
    stack.push_back(item);
    while stack.len() > max {
        stack.pop_front();
    }
}

/// The size a saved window comes back with and, when it can go back where it was, its origin.
/// `visible` is the part of the display it was on that windows can use (below the menu bar,
/// clear of the Dock), if that display is still connected. A size that makes no sense gives
/// the default; without an origin the caller centres the window.
pub fn restore_bounds(saved: SavedBounds, visible: Option<Bounds<Pixels>>) -> (Size<Pixels>, Option<Point<Pixels>>) {
    let sane = [saved.x, saved.y, saved.width, saved.height].iter().all(|value| value.is_finite())
        && saved.width >= f32::from(MIN_SIZE.width) / 2.
        && saved.height >= f32::from(MIN_SIZE.height) / 2.
        && saved.width <= 20_000.
        && saved.height <= 20_000.;
    if !sane {
        return (DEFAULT_SIZE, None);
    }
    let size = size(px(saved.width), px(saved.height));
    // Enough of the title bar must be on the display to grab it, and not under the menu bar.
    let reach = 120.;
    let reachable = visible.is_some_and(|visible| {
        saved.x + saved.width >= f32::from(visible.left()) + reach
            && saved.x <= f32::from(visible.right()) - reach
            && saved.y >= f32::from(visible.top()) - 1.
            && saved.y <= f32::from(visible.bottom()) - 60.
    });
    (size, reachable.then(|| point(px(saved.x), px(saved.y))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_closed_stack_keeps_the_newest() {
        let mut stack = VecDeque::new();
        for n in 0..MAX_CLOSED + 5 {
            push_capped(&mut stack, n, MAX_CLOSED);
        }
        assert_eq!(stack.len(), MAX_CLOSED);
        assert_eq!(stack.pop_back(), Some(MAX_CLOSED + 4), "the newest is reopened first");
        assert_eq!(stack.front(), Some(&5), "the oldest were dropped");
    }

    /// A 1728 x 1117 display with a 38 px menu bar and a 70 px Dock.
    fn visible() -> Option<Bounds<Pixels>> {
        Some(Bounds { origin: point(px(0.), px(38.)), size: size(px(1728.), px(1009.)) })
    }

    #[test]
    fn a_saved_window_goes_back_where_it_was_only_when_it_can_be_reached() {
        let saved = SavedBounds { x: 40., y: 60., width: 1400., height: 750. };
        assert_eq!(restore_bounds(saved, visible()), (size(px(1400.), px(750.)), Some(point(px(40.), px(60.)))));
        // Partly off the display is fine as long as the title bar can be grabbed.
        let hanging = SavedBounds { x: -1200., ..saved };
        assert_eq!(restore_bounds(hanging, visible()).1, Some(point(px(-1200.), px(60.))));
        let at_the_top = SavedBounds { y: 38., ..saved };
        assert_eq!(restore_bounds(at_the_top, visible()).1, Some(point(px(40.), px(38.))));
        // Off it, behind the Dock, or under the menu bar (it was saved on a display whose
        // menu bar was lower): centred, at the saved size.
        for lost in [
            SavedBounds { x: -1390., ..saved },
            SavedBounds { x: 1700., ..saved },
            SavedBounds { y: 1100., ..saved },
            SavedBounds { y: 1000., ..saved },
            SavedBounds { y: -200., ..saved },
            SavedBounds { y: 25., ..saved },
        ] {
            assert_eq!(restore_bounds(lost, visible()), (size(px(1400.), px(750.)), None), "{lost:?}");
        }
        // The Dock on the left: what can be reached starts to the right of it.
        let docked = Some(Bounds { origin: point(px(80.), px(25.)), size: size(px(1648.), px(1092.)) });
        assert_eq!(restore_bounds(SavedBounds { x: -1250., ..saved }, docked).1, None);
        assert!(restore_bounds(SavedBounds { x: -1150., ..saved }, docked).1.is_some());
        // The display is gone (or was never known): centred.
        assert_eq!(restore_bounds(saved, None), (size(px(1400.), px(750.)), None));
    }

    #[test]
    fn bounds_that_make_no_sense_give_the_default_window() {
        let display = visible();
        for odd in [
            SavedBounds::default(),
            SavedBounds { x: 0., y: 0., width: 50., height: 700. },
            SavedBounds { x: 0., y: 0., width: 900., height: f32::NAN },
            SavedBounds { x: f32::INFINITY, y: 0., width: 900., height: 700. },
            SavedBounds { x: 0., y: 0., width: 1e9, height: 700. },
        ] {
            assert_eq!(restore_bounds(odd, display), (DEFAULT_SIZE, None), "{odd:?}");
        }
    }
}
