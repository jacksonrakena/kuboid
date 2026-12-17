//! Dragging a tab: the state shared by every window while a drag is under way, and the pure
//! geometry that decides what a position means (a slot in a strip, or "out here").
//!
//! The gesture itself is GPUI's own drag, started in the source window, which keeps receiving
//! the mouse while the button is down wherever the cursor goes. That window resolves the
//! cursor against every Kuboid window ([`resolve_hover`]) and, on release, applies the outcome
//! (`WindowShell::drag_released`).
//!
//! Positions are *display-local*: a window's frame origin plus the position inside it, which
//! is what GPUI reports. Windows on another display are reached through [`Displays`], which
//! knows where the displays lie relative to each other; where that is not known, only the
//! windows on the cursor's own display are drop targets and a release anywhere else tears the
//! tab off.

use gpui::{
    AnyWindowHandle, App, Bounds, Context, DisplayId, Empty, Global, IntoElement, ParentElement as _, Pixels, Point,
    Render, Size, Styled as _, Window, WindowId, div, point, px,
};
use gpui_component::{ActiveTheme as _, h_flex};

use crate::nav::TabId;
use crate::tab::TabTitle;

/// How far outside a strip (sideways, and above or below) the cursor still counts as on it.
/// Above a strip that is outside its window: a reorder that drifts over the window's top edge
/// stays a reorder.
pub const STRIP_SLOP_X: Pixels = px(40.);
pub const STRIP_SLOP_Y: Pixels = px(15.);
/// Where the first tab of a strip starts inside its window: the traffic lights' inset.
pub const STRIP_LEFT: Pixels = px(80.);
/// How far below the window's top edge a tab starts.
pub const TAB_TOP_INSET: Pixels = px(5.);
/// How close to an end of an overflowing strip the dragged tab makes it scroll, and by how
/// much for every mouse event (the platform repeats the last one sixty times a second while
/// the button is down, so holding still keeps it scrolling).
pub const AUTOSCROLL_EDGE: Pixels = px(28.);
pub const AUTOSCROLL_STEP: Pixels = px(10.);

/// The drag under way, if any. Plain data: every window reads it to draw its part.
#[derive(Default)]
pub struct TabDrag(pub Option<DragState>);

impl Global for TabDrag {}

/// Sets up the drag state. Escape gives up a drag before any key binding sees the key (a
/// binding would otherwise take it: escape also clears searches and goes back).
pub fn init(cx: &mut App) {
    cx.set_global(TabDrag::default());
    cx.intercept_keystrokes(|event, _, cx| {
        if event.keystroke.key == "escape" && dragging(cx) {
            cx.stop_propagation();
            // Once the key has been dealt with: the drag's window may be the one handling it.
            cx.defer(crate::windows::Windows::cancel_drag);
        }
    })
    .detach();
}

/// Whether a tab is being dragged, in any window.
pub fn dragging(cx: &App) -> bool {
    cx.try_global::<TabDrag>().is_some_and(|drag| drag.0.is_some())
}

#[derive(Clone)]
pub struct DragState {
    pub tab: TabId,
    pub source: WindowId,
    /// Where the tab was when the drag began (escape puts it back).
    pub origin_index: usize,
    /// Cursor offset inside the tab at drag start.
    pub grab: Point<Pixels>,
    pub title: TabTitle,
    pub hover: Hover,
}

/// What the cursor is over.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hover {
    /// A tab strip: the dragged tab goes to `index` there.
    Strip { window: WindowId, index: usize },
    /// Not on any strip: releasing here tears the tab off into its own window.
    Detached { cursor: Point<Pixels>, display: Option<DisplayId>, over_source: bool },
}

/// The value GPUI carries for the drag.
#[derive(Clone)]
pub struct DraggedTab {
    pub tab: TabId,
    pub source: AnyWindowHandle,
    pub title: TabTitle,
    pub width: Pixels,
}

/// The tab under the cursor while it is dragged. GPUI paints the drag in every window that
/// draws meanwhile, at that window's idea of the mouse position: only the source shows it.
pub struct TabGhost(pub DraggedTab);

impl Render for TabGhost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.window_handle() != self.0.source {
            return Empty.into_any_element();
        }
        let theme = cx.theme();
        h_flex()
            .w(self.0.width)
            .h(px(28.))
            .px_2()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_xs()
            .shadow_md()
            .opacity(0.92)
            .gap_1p5()
            .child(div().min_w_0().truncate().child(self.0.title.what.clone()))
            // The tab keeps its cluster on the way: the marker travels with it.
            .children(
                self.0.title.identity(cx).map(|identity| {
                    crate::cluster_identity::marker(identity.hue, self.0.title.state.disconnected(), cx)
                }),
            )
            .into_any_element()
    }
}

/// A window's tab strip as last painted, in the window's own coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StripGeometry {
    pub bounds: Bounds<Pixels>,
    pub tab_width: Pixels,
    /// Where the first tab starts relative to the strip's left edge (negative when scrolled).
    pub scroll_x: Pixels,
    pub tabs: usize,
}

/// A window as the drag sees it.
#[derive(Clone, Copy, Debug)]
pub struct WindowGeo {
    pub id: WindowId,
    pub display: Option<DisplayId>,
    /// The window's frame, display-local.
    pub frame: Bounds<Pixels>,
    pub strip: StripGeometry,
    /// Some of it is on screen. A window that is minimized, on another Space or wholly behind
    /// other windows takes no drop: the tab would vanish into something the user cannot see.
    pub visible: bool,
}

/// Where the displays lie: each one's frame in the space they share, whose origin is the top
/// left of the primary display. Empty where the platform does not say; every display is then
/// an island.
#[derive(Clone, Debug, Default)]
pub struct Displays(Vec<(DisplayId, Bounds<Pixels>)>);

impl Displays {
    pub fn read(cx: &App) -> Self {
        Self(cx.displays().iter().filter_map(|display| Some((display.id(), shared_frame(display.id())?))).collect())
    }

    /// How many displays are placed among the others (self-test).
    pub fn known(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    fn of(frames: &[(u64, f32, f32, f32, f32)]) -> Self {
        let frame =
            |&(id, x, y, w, h)| (DisplayId::new(id), Bounds::new(point(px(x), px(y)), gpui::size(px(w), px(h))));
        Self(frames.iter().map(frame).collect())
    }

    fn frame(&self, display: Option<DisplayId>) -> Option<Bounds<Pixels>> {
        let display = display?;
        self.0.iter().find(|(id, _)| *id == display).map(|(_, frame)| *frame)
    }

    /// What to add to a position local to `from` to have it local to `to`. `None` when the two
    /// are different displays and it is not known how they lie.
    pub fn offset(&self, from: Option<DisplayId>, to: Option<DisplayId>) -> Option<Point<Pixels>> {
        if from == to {
            return Some(Point::default());
        }
        Some(self.frame(from)?.origin - self.frame(to)?.origin)
    }

    /// The display `position` (local to `display`, possibly beyond its edges) is on, and the
    /// position local to that one. `None` when it is on none, or the displays are not known.
    pub fn locate(&self, display: Option<DisplayId>, position: Point<Pixels>) -> Option<(DisplayId, Point<Pixels>)> {
        let shared = self.frame(display)?.origin + position;
        let (id, frame) = self.0.iter().find(|(_, frame)| frame.contains(&shared))?;
        Some((*id, shared - frame.origin))
    }
}

/// The frame of a display among the others, from CoreGraphics (GPUI reports only its size).
#[cfg(target_os = "macos")]
fn shared_frame(display: DisplayId) -> Option<Bounds<Pixels>> {
    let id = u32::try_from(u64::from(display)).ok()?;
    let frame = core_graphics::display::CGDisplay::new(id).bounds();
    (frame.size.width > 0. && frame.size.height > 0.).then(|| Bounds {
        origin: point(px(frame.origin.x as f32), px(frame.origin.y as f32)),
        size: gpui::size(px(frame.size.width as f32), px(frame.size.height as f32)),
    })
}

#[cfg(not(target_os = "macos"))]
fn shared_frame(_: DisplayId) -> Option<Bounds<Pixels>> {
    None
}

/// The index a tab dragged to `x` (from the strip's left edge) goes to. For a tab of this very
/// strip (`dragged_from`) that is the slot under the cursor; for a tab from another window it
/// is the gap nearest the cursor, which may be after the last tab.
pub fn strip_index(x: Pixels, strip: &StripGeometry, dragged_from: Option<usize>) -> usize {
    if strip.tabs == 0 || strip.tab_width <= px(0.) {
        return 0;
    }
    let slots = f32::from(x - strip.scroll_x) / f32::from(strip.tab_width);
    match dragged_from {
        Some(_) => (slots.floor().max(0.) as usize).min(strip.tabs - 1),
        None => (slots.round().max(0.) as usize).min(strip.tabs),
    }
}

/// Whether `position` (in the strip's window) is on the strip, give or take the slop.
pub fn on_strip(position: Point<Pixels>, strip: &StripGeometry) -> bool {
    let bounds = strip.bounds;
    bounds.size.width > px(0.)
        && position.x >= bounds.left() - STRIP_SLOP_X
        && position.x <= bounds.right() + STRIP_SLOP_X
        && position.y >= bounds.top() - STRIP_SLOP_Y
        && position.y <= bounds.bottom() + STRIP_SLOP_Y
}

/// What the cursor is over, and where it is in the window whose strip that is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Over {
    pub hover: Hover,
    pub in_window: Option<Point<Pixels>>,
}

/// What `cursor` (local to `display`) is over. Windows are given front to back; hidden ones
/// are passed over, except the `source`. The frontmost window with the cursor inside decides:
/// its strip, or nothing. A strip also reaches a little outside its window (the slop above
/// the top edge): there it wins over whatever lies behind, unless that is another window's
/// strip itself. `dragged_from` is the dragged tab's index in the `source` window right now.
pub fn resolve_hover(
    cursor: Point<Pixels>,
    display: Option<DisplayId>,
    displays: &Displays,
    front_to_back: &[WindowGeo],
    source: WindowId,
    dragged_from: Option<usize>,
) -> Over {
    let detached = |over_source| Over { hover: Hover::Detached { cursor, display, over_source }, in_window: None };
    // The strip of a window in front of the cursor's, reached through its slop.
    let mut beside: Option<Over> = None;
    for window in front_to_back.iter().filter(|window| window.visible || window.id == source) {
        let Some(offset) = displays.offset(display, window.display) else { continue };
        let local = cursor + offset - window.frame.origin;
        let inside = Bounds { origin: Point::default(), size: window.frame.size }.contains(&local);
        let strip = on_strip(local, &window.strip).then(|| {
            let from = dragged_from.filter(|_| window.id == source);
            let index = strip_index(local.x - window.strip.bounds.left(), &window.strip, from);
            Over { hover: Hover::Strip { window: window.id, index }, in_window: Some(local) }
        });
        match (inside, strip) {
            (true, Some(strip)) if beside.is_none() || window.strip.bounds.contains(&local) => return strip,
            (true, _) => return beside.unwrap_or(detached(window.id == source)),
            (false, Some(strip)) if beside.is_none() => beside = Some(strip),
            (false, _) => {}
        }
    }
    beside.unwrap_or(detached(false))
}

/// Where a window torn off at `cursor` goes so that the tab lands under the cursor, as it was
/// grabbed. `size` is the new window's. `visible` is the part of the cursor's display that
/// windows can use (below the menu bar, clear of the Dock), in the same display-local
/// coordinates: the window is kept where its title bar can be reached. Without it (the cursor
/// is on no known display) the window goes where it was asked for.
pub fn tear_off_bounds(
    cursor: Point<Pixels>,
    grab: Point<Pixels>,
    size: Size<Pixels>,
    visible: Option<Bounds<Pixels>>,
) -> Bounds<Pixels> {
    let mut origin = cursor - grab - point(STRIP_LEFT, TAB_TOP_INSET);
    if let Some(visible) = visible {
        // At least the traffic lights and a tab's worth of title bar stay on the display, and
        // the title bar is neither under the menu bar nor behind the Dock.
        let reach = px(160.);
        origin.x = origin.x.max(visible.left() + reach - size.width).min(visible.right() - reach);
        origin.y = origin.y.min(visible.bottom() - px(60.)).max(visible.top());
    }
    Bounds { origin, size }
}

/// How far an overflowing strip scrolls for one mouse event of a drag: the new horizontal
/// scroll offset (zero at the start, down to `-max`). `x` is the cursor, `left..right` the
/// visible strip, all in the strip's window.
pub fn autoscroll(x: Pixels, left: Pixels, right: Pixels, offset: Pixels, max: Pixels) -> Pixels {
    if max <= px(0.) {
        return offset;
    }
    let step = if x < left + AUTOSCROLL_EDGE {
        AUTOSCROLL_STEP
    } else if x > right - AUTOSCROLL_EDGE {
        -AUTOSCROLL_STEP
    } else {
        px(0.)
    };
    (offset + step).max(-max).min(px(0.))
}

/// What releasing the drag does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Drop {
    /// Nothing more: the tab stays (or was reordered live) in its window.
    Stay,
    /// Into another window's strip at `index`.
    Merge { window: WindowId, index: usize },
    /// Into a window of its own at the cursor.
    TearOff { cursor: Point<Pixels>, display: Option<DisplayId> },
}

/// The outcome of releasing over `hover`, for a source window holding `source_tabs` tabs. A
/// window's only tab is torn off only when it is dropped outside that window (the window
/// follows it); dropped on its own window it stays.
pub fn drop_outcome(hover: Hover, source: WindowId, source_tabs: usize) -> Drop {
    match hover {
        Hover::Strip { window, .. } if window == source => Drop::Stay,
        Hover::Strip { window, index } => Drop::Merge { window, index },
        Hover::Detached { over_source: true, .. } if source_tabs <= 1 => Drop::Stay,
        Hover::Detached { cursor, display, .. } => Drop::TearOff { cursor, display },
    }
}

#[cfg(test)]
mod tests {
    use gpui::size;

    use super::*;

    fn id(n: u64) -> WindowId {
        WindowId::from(n)
    }

    fn strip(left: f32, tabs: usize, tab_width: f32) -> StripGeometry {
        StripGeometry {
            bounds: Bounds { origin: point(px(left), px(0.)), size: size(px(tabs as f32 * tab_width), px(34.)) },
            tab_width: px(tab_width),
            scroll_x: px(0.),
            tabs,
        }
    }

    fn window(n: u64, x: f32, y: f32, tabs: usize) -> WindowGeo {
        WindowGeo {
            id: id(n),
            display: None,
            frame: Bounds { origin: point(px(x), px(y)), size: size(px(1000.), px(600.)) },
            strip: strip(80., tabs, 200.),
            visible: true,
        }
    }

    fn strip_at(window: u64, index: usize) -> Hover {
        Hover::Strip { window: id(window), index }
    }

    #[test]
    fn a_tab_of_the_strip_goes_to_the_slot_under_the_cursor() {
        let strip = strip(80., 4, 200.);
        let slot = |x: f32| strip_index(px(x), &strip, Some(0));
        assert_eq!((slot(0.), slot(199.), slot(200.), slot(450.), slot(799.)), (0, 0, 1, 2, 3));
        assert_eq!((slot(-30.), slot(5000.)), (0, 3), "clamped to the tabs there are");
        // A scrolled strip: the first tab starts 150 px left of the strip's edge.
        let scrolled = StripGeometry { scroll_x: px(-150.), ..strip };
        assert_eq!(strip_index(px(10.), &scrolled, Some(2)), 0);
        assert_eq!(strip_index(px(60.), &scrolled, Some(2)), 1);
    }

    #[test]
    fn a_tab_from_another_window_goes_to_the_nearest_gap() {
        let strip = strip(80., 3, 200.);
        let gap = |x: f32| strip_index(px(x), &strip, None);
        assert_eq!((gap(0.), gap(99.), gap(101.), gap(299.), gap(301.)), (0, 0, 1, 1, 2));
        assert_eq!((gap(590.), gap(900.)), (3, 3), "after the last tab");
        assert_eq!(strip_index(px(50.), &StripGeometry::default(), None), 0, "an empty or unpainted strip");
    }

    #[test]
    fn the_frontmost_window_under_the_cursor_decides() {
        // Window 2 lies in front of window 1 and covers part of its strip.
        let windows = [window(2, 500., 10., 1), window(1, 0., 0., 3)];
        let hover = |x: f32, y: f32, source: u64| {
            resolve_hover(point(px(x), px(y)), None, &Displays::default(), &windows, id(source), Some(0)).hover
        };

        // Over window 1's strip, left of where window 2 begins: a slot in window 1.
        assert_eq!(hover(300., 20., 1), strip_at(1, 1));
        // The same strip seen from a drag that began in window 2: the nearest gap.
        assert_eq!(hover(390., 20., 2), strip_at(1, 2));
        // Where window 2 covers it, window 2 decides: its own strip...
        assert_eq!(hover(600., 30., 2), strip_at(2, 0));
        assert_eq!(hover(600., 30., 1), strip_at(2, 0));
        // ...or, below its strip, nothing (over the source or not).
        assert!(matches!(hover(600., 300., 2), Hover::Detached { over_source: true, .. }));
        assert!(matches!(hover(600., 300., 1), Hover::Detached { over_source: false, .. }));
        // The slop: a little below the strip still counts, a lot does not.
        assert_eq!(hover(100., 45., 1), strip_at(1, 0));
        assert!(matches!(hover(100., 60., 1), Hover::Detached { over_source: true, .. }));
        // Outside every window.
        assert!(matches!(hover(-50., 900., 1), Hover::Detached { over_source: false, .. }));
        // The position inside the strip's window comes along (the strip scrolls by it).
        let over = resolve_hover(point(px(600.), px(30.)), None, &Displays::default(), &windows, id(1), Some(0));
        assert_eq!(over.in_window, Some(point(px(100.), px(20.))));
    }

    /// A reorder that drifted a few pixels over the window's top edge used to become a
    /// tear-off: the slop above a strip lies outside its window's frame.
    #[test]
    fn a_strip_reaches_above_its_windows_top_edge() {
        let windows = [window(1, 100., 200., 3)];
        let hover = |x: f32, y: f32| {
            resolve_hover(point(px(x), px(y)), None, &Displays::default(), &windows, id(1), Some(0)).hover
        };
        assert_eq!(hover(100. + 80. + 250., 200. - 10.), strip_at(1, 1), "ten pixels above the window");
        assert!(matches!(hover(430., 200. - 16.), Hover::Detached { over_source: false, .. }), "beyond the slop");
        assert!(matches!(hover(100. + 20., 190.), Hover::Detached { over_source: false, .. }), "left of the strip");

        // Above the front window's top edge and over the content of a window behind it: still
        // the front window's strip. Over the strip of the window behind: that strip.
        let behind = WindowGeo {
            frame: Bounds { origin: point(px(0.), px(100.)), ..window(2, 0., 0., 1).frame },
            ..window(2, 0., 0., 2)
        };
        let stacked = [window(1, 100., 200., 3), behind];
        let hover = |y: f32, source: u64| {
            resolve_hover(point(px(430.), px(y)), None, &Displays::default(), &stacked, id(source), Some(0)).hover
        };
        assert_eq!(hover(192., 1), strip_at(1, 1), "window 2's content lies behind");
        assert_eq!(hover(192., 2), strip_at(1, 1), "the same for a tab coming from window 2: a merge");
        let on_both = [window(1, 100., 110., 3), behind];
        let over = resolve_hover(point(px(430.), px(105.)), None, &Displays::default(), &on_both, id(1), Some(0));
        assert_eq!(over.hover, strip_at(2, 2), "the cursor is on window 2's strip itself");
        // Just below window 2's strip (its slop) and above window 1: window 1's reach wins.
        let below = [window(1, 100., 150., 3), behind];
        let over = resolve_hover(point(px(430.), px(140.)), None, &Displays::default(), &below, id(1), Some(0));
        assert_eq!(over.hover, strip_at(1, 1));
    }

    #[test]
    fn a_window_that_cannot_be_seen_takes_no_drop() {
        // A fullscreen window on another Space (or a minimized one) keeps its frame.
        let hidden = WindowGeo { visible: false, ..window(2, 0., 0., 2) };
        let windows = [hidden, window(1, 300., 300., 2)];
        let hover = |x: f32, y: f32, source: u64| {
            resolve_hover(point(px(x), px(y)), None, &Displays::default(), &windows, id(source), Some(0)).hover
        };
        assert!(matches!(hover(200., 20., 1), Hover::Detached { over_source: false, .. }), "not into the unseen");
        assert_eq!(hover(700., 320., 1), strip_at(1, 1), "what it covers is reached through it");
        // The window the drag began in always counts, whatever is reported about it.
        assert_eq!(hover(200., 20., 2), strip_at(2, 0));
    }

    #[test]
    fn windows_on_another_display_are_reached_when_the_displays_are_known() {
        let (left, right) = (Some(DisplayId::new(1)), Some(DisplayId::new(7)));
        let other = WindowGeo { display: right, ..window(2, 100., 50., 2) };
        let windows = [other, WindowGeo { display: left, ..window(1, 0., 0., 2) }];
        let hover = |x: f32, y: f32, display, displays: &Displays| {
            resolve_hover(point(px(x), px(y)), display, displays, &windows, id(1), Some(1)).hover
        };

        // Not known how the displays lie: the same numbers on another display mean nothing.
        let unknown = Displays::default();
        assert_eq!(hover(100., 20., left, &unknown), strip_at(1, 0));
        assert!(matches!(hover(1900., 70., left, &unknown), Hover::Detached { over_source: false, .. }));
        assert_eq!(hover(200., 70., right, &unknown), strip_at(2, 0), "the cursor's own display");

        // The second display lies to the right of the first, 200 px lower.
        let displays = Displays::of(&[(1, 0., 0., 1728., 1117.), (7, 1728., 200., 2560., 1440.)]);
        assert_eq!(hover(100., 20., left, &displays), strip_at(1, 0));
        // 1728 + 100 + 80 + 300 across, 200 + 50 + 20 down: window 2's strip, second gap.
        assert_eq!(hover(2208., 270., left, &displays), strip_at(2, 2));
        assert!(matches!(hover(2208., 600., left, &displays), Hover::Detached { over_source: false, .. }));
        // Seen from the other display, window 1 is to the left of its origin.
        assert_eq!(hover(-1728. + 100., -200. + 20., right, &displays), strip_at(1, 0));

        // Where a release lands: the display under the cursor, in that display's coordinates.
        let on = |x: f32, y: f32, display| displays.locate(display, point(px(x), px(y)));
        assert_eq!(on(300., 400., left), Some((DisplayId::new(1), point(px(300.), px(400.)))));
        assert_eq!(on(2000., 500., left), Some((DisplayId::new(7), point(px(272.), px(300.)))));
        assert_eq!(on(-100., 100., right), Some((DisplayId::new(1), point(px(1628.), px(300.)))));
        assert_eq!(on(2000., 50., left), None, "above the second display: on none");
        assert_eq!(unknown.locate(left, point(px(300.), px(400.))), None);
    }

    #[test]
    fn a_torn_off_window_puts_the_tab_under_the_cursor() {
        let window = size(px(1000.), px(600.));
        // A 1728 x 1117 display with a 38 px menu bar and a 70 px Dock.
        let visible = Bounds { origin: point(px(0.), px(38.)), size: size(px(1728.), px(1009.)) };
        let grab = point(px(40.), px(12.));
        let bounds = tear_off_bounds(point(px(700.), px(400.)), grab, window, Some(visible));
        assert_eq!(bounds.origin, point(px(700. - 40. - 80.), px(400. - 12. - 5.)));
        assert_eq!(bounds.size, window);
        // Released in the menu bar: the title bar stays below it.
        let top_left = tear_off_bounds(point(px(5.), px(2.)), grab, window, Some(visible));
        assert_eq!(top_left.origin, point(px(5. - 40. - 80.), px(38.)));
        // Near the edges the window is kept reachable, and its title bar clear of the Dock.
        let far_left = tear_off_bounds(point(px(-900.), px(300.)), grab, window, Some(visible));
        assert_eq!(far_left.origin.x, px(160. - 1000.));
        let bottom_right = tear_off_bounds(point(px(1720.), px(1110.)), grab, window, Some(visible));
        assert_eq!(bottom_right.origin, point(px(1728. - 160.), px(38. + 1009. - 60.)));
        // A display with the Dock on its left: the usable part starts further right.
        let docked = Bounds { origin: point(px(80.), px(25.)), size: size(px(2480.), px(1415.)) };
        let left = tear_off_bounds(point(px(-900.), px(300.)), grab, window, Some(docked));
        assert_eq!(left.origin.x, px(80. + 160. - 1000.));
        // On no known display: as asked.
        let unknown = tear_off_bounds(point(px(-300.), px(50.)), grab, window, None);
        assert_eq!(unknown.origin, point(px(-420.), px(33.)));
    }

    #[test]
    fn a_dragged_tab_scrolls_an_overflowing_strip_at_its_ends() {
        // The strip shows x 80..680 and can scroll 400 px.
        let scroll = |x: f32, offset: f32| f32::from(autoscroll(px(x), px(80.), px(680.), px(offset), px(400.)));
        assert_eq!(scroll(400., -100.), -100., "in the middle nothing moves");
        assert_eq!(scroll(670., -100.), -110., "near the right end: towards the last tabs");
        assert_eq!(scroll(700., -100.), -110., "and in the slop beyond it");
        assert_eq!(scroll(90., -100.), -90., "near the left end: back towards the first");
        assert_eq!(scroll(90., -4.), 0., "never past the start");
        assert_eq!(scroll(670., -396.), -400., "never past the end");
        assert_eq!(scroll(670., -400.), -400.);
        // A strip that fits does not scroll.
        assert_eq!(f32::from(autoscroll(px(670.), px(80.), px(680.), px(0.), px(0.))), 0.);
    }

    #[test]
    fn releasing_decides_between_staying_merging_and_tearing_off() {
        let cursor = point(px(10.), px(10.));
        let detached = |over_source| Hover::Detached { cursor, display: None, over_source };
        let tear = Drop::TearOff { cursor, display: None };
        assert_eq!(drop_outcome(Hover::Strip { window: id(1), index: 2 }, id(1), 3), Drop::Stay, "reordered live");
        assert_eq!(
            drop_outcome(Hover::Strip { window: id(2), index: 1 }, id(1), 3),
            Drop::Merge { window: id(2), index: 1 }
        );
        assert_eq!(
            drop_outcome(Hover::Strip { window: id(2), index: 0 }, id(1), 1),
            Drop::Merge { window: id(2), index: 0 },
            "a window's only tab can join another window"
        );
        assert_eq!(drop_outcome(detached(true), id(1), 3), tear, "dropped on its own window's content");
        assert_eq!(drop_outcome(detached(false), id(1), 3), tear);
        assert_eq!(drop_outcome(detached(true), id(1), 1), Drop::Stay, "a lone tab dropped on its own window");
        assert_eq!(drop_outcome(detached(false), id(1), 1), tear, "a lone tab dropped elsewhere moves its window");
    }
}
