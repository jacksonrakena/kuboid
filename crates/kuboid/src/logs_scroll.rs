// Pod logs feature: developed concurrently with the tabs work. Other agents: do not modify or delete.

//! Where the Logs tab's list is scrolled to: following the newest line, and holding the
//! viewport still on a line while the rows above it come and go.
//!
//! This is the part of the tab that decides; `logs_view.rs` reads the list's scroll position
//! before a frame, asks here, and moves the list as told. Nothing in this file needs a window,
//! so all of it is tested.
//!
//! # What the list tells us, and when it lies
//!
//! Once per frame, before the list is built, [`Viewport::sync`] is given the scroll position
//! "as the last paint and the user left it". That is how a drag of the scrollbar is noticed
//! (the position is no longer at the end, so following pauses), and how the viewport is kept
//! on its line (the row that was at the top has a new index, so the position moves with it).
//!
//! Two things make that position say something else than what the user did, and both are
//! handled here:
//!
//! * **An explicit request for the newest line** (the pill, `end`, the Follow button, a new
//!   session) is made while the list is still scrolled away. Until the list has been painted
//!   at the bottom, "not at the end" is not the user scrolling away, and must not pause
//!   following again.
//! * **A list painted without rows** (a filter that matches nothing, no container selected, a
//!   selection being applied) has its position reset to zero by GPUI. When the rows come back
//!   the position is put where the remembered top line is, instead of being adjusted
//!   relative to a position that is no longer the one the line was painted at.

/// Whether new lines are scrolled into view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Follow {
    On,
    /// The user scrolled up or picked a row: following resumes at the bottom.
    Paused,
    /// The user turned following off.
    Off,
}

/// The row that was at the top of the viewport when the list was last painted with rows:
/// what the viewport is anchored to while not following.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Top<M> {
    pub mark: M,
    pub index: usize,
    /// How far that row was scrolled past the top edge, in pixels (less than a row).
    within: f32,
}

/// The list's scroll position as the last paint and the user left it, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Painted {
    /// Scrolled this far from the top.
    pub scroll_top: f32,
    /// The furthest it could be scrolled.
    pub max_scroll_top: f32,
}

/// What a frame does to the list's scroll position before the list is painted.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Scroll {
    Keep,
    /// Bring the newest row to the bottom edge.
    ToLatest,
    /// Put the list this many pixels from the top (the list clamps it to what exists).
    To(f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Synced {
    pub scroll: Scroll,
    /// Following stopped in this frame, because the list was found scrolled away from the
    /// newest row.
    pub stopped: bool,
}

/// The scroll state of the list. `M` identifies a line across frames.
pub(super) struct Viewport<M> {
    follow: Follow,
    /// The newest line was asked for and the list has not been painted with rows since.
    to_latest: bool,
    top: Option<Top<M>>,
    /// Rows at the last [`Self::sync`].
    len: usize,
    at_end: bool,
}

impl<M: Copy> Viewport<M> {
    /// A list that has not been painted yet.
    pub(super) fn new(follow: bool) -> Self {
        Self {
            follow: if follow { Follow::On } else { Follow::Off },
            to_latest: follow,
            top: None,
            len: 0,
            at_end: true,
        }
    }

    #[cfg(test)]
    pub(super) fn follow(&self) -> Follow {
        self.follow
    }

    pub(super) fn following(&self) -> bool {
        self.follow == Follow::On
    }

    /// The list was at its end when it was last looked at.
    pub(super) fn at_end(&self) -> bool {
        self.at_end
    }

    pub(super) fn top(&self) -> Option<Top<M>> {
        self.top
    }

    /// Once per frame, before the list is built. `len` is the number of rows it will have,
    /// `locate` the row a line is at now (or would be at by its time, when it is not shown).
    pub(super) fn sync(
        &mut self,
        len: usize,
        row_height: f32,
        painted: Painted,
        locate: impl FnOnce(M) -> usize,
    ) -> Synced {
        let was_empty = std::mem::replace(&mut self.len, len) == 0;
        self.at_end = painted.scroll_top >= painted.max_scroll_top - 1.0;
        let mut stopped = false;
        // Scrolled away without a wheel event to tell us (the scrollbar was dragged). Not
        // while a request for the newest line is waiting to be painted: the list is still
        // where it was when the request was made.
        if self.follow == Follow::On && !self.at_end && !self.to_latest {
            self.follow = Follow::Paused;
            stopped = true;
        }
        if self.follow == Follow::On {
            let scroll = if len > 0 { Scroll::ToLatest } else { Scroll::Keep };
            return Synced { scroll, stopped };
        }
        // Not following: lines dropped or added above the viewport must not move what is in
        // it, so the position follows the row that was at the top.
        let mut scroll = Scroll::Keep;
        if let Some(top) = &mut self.top {
            if !was_empty {
                // The position is still the one `top` was painted at, give or take what the
                // user has scrolled since: within a row, that is where in the row we are.
                let within = painted.scroll_top - row_height * top.index as f32;
                if (0.0..row_height).contains(&within) {
                    top.within = within;
                }
            }
            if len > 0 {
                let now_at = locate(top.mark);
                if was_empty {
                    // The list was last painted without rows, which reset its position:
                    // nothing relative to it means anything. Go where the line is.
                    let within = top.within.clamp(0.0, (row_height - 1.0).max(0.0));
                    scroll = Scroll::To(row_height * now_at as f32 + within);
                } else if now_at != top.index {
                    let rows = now_at as f32 - top.index as f32;
                    scroll = Scroll::To(painted.scroll_top + row_height * rows);
                }
                top.index = now_at;
            }
        }
        Synced { scroll, stopped }
    }

    /// The list has painted rows `first..`, of which `mark` is the first (`None` when it
    /// painted none). It asks for one row to measure before it asks for the visible ones, so
    /// what is recorded last is what is on screen.
    pub(super) fn painted(&mut self, first: Option<(M, usize)>) {
        // Where in the row the viewport starts is read off the list's position by the next
        // `sync`, which is the first to see it.
        self.top = first.map(|(mark, index)| Top { mark, index, within: 0.0 });
        if first.is_some() {
            // Whatever `sync` asked for in this frame is on screen now.
            self.to_latest = false;
        }
    }

    /// The pill, `end`, the Follow button: show the newest line and keep showing it, from
    /// wherever the list is scrolled to.
    pub(super) fn jump_to_latest(&mut self) {
        self.follow = Follow::On;
        self.to_latest = true;
    }

    /// The user scrolled up or picked a row. False when new lines were not being followed.
    pub(super) fn pause(&mut self) -> bool {
        if self.follow != Follow::On {
            return false;
        }
        self.follow = Follow::Paused;
        self.to_latest = false;
        true
    }

    /// The user turned following off.
    pub(super) fn turn_off(&mut self) {
        self.follow = Follow::Off;
        self.to_latest = false;
    }

    /// The user scrolled back down to the newest line: a pause ends there. False when
    /// following was not paused.
    pub(super) fn resume_at_end(&mut self) -> bool {
        let paused = self.follow == Follow::Paused;
        if paused {
            self.follow = Follow::On;
        }
        paused
    }

    /// The viewport is about to be moved on purpose (to a row, to the oldest line): the old
    /// top is no anchor for it.
    pub(super) fn forget_top(&mut self) {
        self.top = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROW: f32 = 18.0;
    /// Rows that fit in the list.
    const FIT: usize = 20;

    /// The list as GPUI keeps it, and the lines of a log: line numbers, oldest first.
    struct List {
        viewport: Viewport<u64>,
        lines: Vec<u64>,
        scroll_top: f32,
        max_scroll_top: f32,
    }

    impl List {
        fn new(follow: bool) -> Self {
            Self { viewport: Viewport::new(follow), lines: Vec::new(), scroll_top: 0.0, max_scroll_top: 0.0 }
        }

        /// Where a line is, or where it would be by its number when it is not shown.
        fn locate(lines: &[u64], line: u64) -> usize {
            lines.partition_point(|shown| *shown < line).min(lines.len().saturating_sub(1))
        }

        /// One frame, as `LogsView::render` and the uniform list do it. Returns what `sync`
        /// said.
        fn frame(&mut self) -> Synced {
            let painted = Painted { scroll_top: self.scroll_top, max_scroll_top: self.max_scroll_top };
            let lines = &self.lines;
            let synced = self.viewport.sync(lines.len(), ROW, painted, |line| Self::locate(lines, line));
            if let Scroll::To(top) = synced.scroll {
                self.scroll_top = top;
            }
            // GPUI clamps the position to the content, then scrolls to an item if asked.
            self.max_scroll_top = (self.lines.len() as f32 * ROW - FIT as f32 * ROW).max(0.0);
            self.scroll_top = self.scroll_top.clamp(0.0, self.max_scroll_top);
            if synced.scroll == Scroll::ToLatest {
                self.scroll_top = self.max_scroll_top;
            }
            if !self.lines.is_empty() {
                // The row it measures, then the visible ones.
                self.viewport.painted(Some((self.lines[0], 0)));
                let first = (self.scroll_top / ROW).floor() as usize;
                self.viewport.painted(self.lines.get(first).map(|line| (*line, first)));
            }
            synced
        }

        fn top_line(&self) -> Option<u64> {
            self.lines.get((self.scroll_top / ROW).floor() as usize).copied()
        }

        fn at_bottom(&self) -> bool {
            self.scroll_top >= self.max_scroll_top - 1.0
        }

        /// The wheel, or a drag of the scrollbar: the list moves without the viewport being
        /// asked.
        fn scroll_by(&mut self, pixels: f32) {
            self.scroll_top = (self.scroll_top + pixels).clamp(0.0, self.max_scroll_top);
        }
    }

    fn following() -> List {
        let mut list = List::new(true);
        list.lines = (0..1000).collect();
        list.frame();
        assert!(list.at_bottom() && list.viewport.following());
        list
    }

    #[test]
    fn new_lines_are_followed_until_the_list_is_scrolled_away() {
        let mut list = following();
        for burst in 0..5 {
            list.lines.extend(1000 + burst * 50..1050 + burst * 50);
            let synced = list.frame();
            assert_eq!(synced, Synced { scroll: Scroll::ToLatest, stopped: false });
            assert!(list.at_bottom() && list.viewport.at_end());
        }
        // The scrollbar is dragged up: noticed by the next frame, which stays where it is.
        list.scroll_by(-900.0);
        let synced = list.frame();
        assert!(synced.stopped && list.viewport.follow() == Follow::Paused);
        assert!(!list.at_bottom() && !list.viewport.at_end());
        // Paused only once.
        assert!(!list.frame().stopped);
        // Back at the bottom, the wheel handler resumes; other states are left alone.
        list.scroll_by(1e9);
        assert!(list.viewport.resume_at_end() && list.viewport.following());
        assert!(!list.viewport.resume_at_end());
        list.viewport.turn_off();
        assert!(!list.viewport.resume_at_end() && list.viewport.follow() == Follow::Off);
    }

    /// Regression: asking for the newest line while scrolled away only set the flag; the next
    /// frame saw the list "not at the end", took that for the user scrolling, and paused
    /// again before anything moved. The pill, `end`, `shift-g` and `f` did nothing.
    #[test]
    fn asking_for_the_newest_line_works_from_wherever_the_list_is() {
        for turned_off in [false, true] {
            let mut list = following();
            list.scroll_by(-5000.0);
            assert!(list.frame().stopped);
            if turned_off {
                list.viewport.turn_off();
            }
            list.lines.extend(1000..1200);
            list.frame();
            assert!(!list.at_bottom());

            list.viewport.jump_to_latest();
            let synced = list.frame();
            assert_eq!(synced, Synced { scroll: Scroll::ToLatest, stopped: false }, "off: {turned_off}");
            assert!(list.at_bottom() && list.viewport.following());
            // And it keeps following, frame after frame, as lines arrive.
            for burst in 0..3 {
                list.lines.extend(1200 + burst * 10..1210 + burst * 10);
                assert!(!list.frame().stopped);
                assert!(list.at_bottom() && list.viewport.following());
            }
            // The request does not outlive its frame: scrolling away pauses as ever.
            list.scroll_by(-300.0);
            assert!(list.frame().stopped);
        }
    }

    #[test]
    fn a_request_for_the_newest_line_waits_for_rows_and_yields_to_the_user() {
        // A session that starts over (other history, the previous instance) while the list
        // is scrolled away: no rows for a few frames, then the new ones.
        let mut list = following();
        list.scroll_by(-5000.0);
        list.frame();
        list.viewport = Viewport::new(true);
        list.lines.clear();
        // The list is not even painted while the pod is looked up: its position is stale.
        let stale = Painted { scroll_top: 3000.0, max_scroll_top: 17_640.0 };
        for _ in 0..3 {
            let synced = list.viewport.sync(0, ROW, stale, |_| unreachable!("no top to locate"));
            assert_eq!(synced, Synced { scroll: Scroll::Keep, stopped: false });
        }
        list.scroll_top = 0.0;
        list.lines = (5000..5300).collect();
        assert_eq!(list.frame().scroll, Scroll::ToLatest);
        assert!(list.at_bottom() && list.viewport.following());

        // Picking a row (or the wheel) while a request is pending cancels it.
        list.scroll_by(-2000.0);
        list.frame();
        list.viewport.jump_to_latest();
        assert!(list.viewport.pause());
        assert!(!list.viewport.pause(), "already paused");
        assert_eq!(list.frame(), Synced { scroll: Scroll::Keep, stopped: false });
        assert!(!list.at_bottom() && list.viewport.follow() == Follow::Paused);

        // A tab that opens with following turned off stays at the oldest line.
        let mut list = List::new(false);
        list.lines = (0..500).collect();
        assert_eq!(list.frame().scroll, Scroll::Keep);
        assert_eq!((list.top_line(), list.viewport.follow()), (Some(0), Follow::Off));
    }

    #[test]
    fn the_viewport_stays_on_its_line_while_rows_above_it_come_and_go() {
        let mut list = following();
        // Up to line 400, a third of a row past its top edge.
        list.scroll_top = 400.0 * ROW + 6.0;
        list.frame();
        assert_eq!((list.top_line(), list.viewport.follow()), (Some(400), Follow::Paused));

        // The oldest 150 lines are evicted and new ones arrive, flush after flush.
        for flush in 0..3u64 {
            list.lines.drain(..50);
            list.lines.extend(1000 + flush * 80..1080 + flush * 80);
            let synced = list.frame();
            assert!(matches!(synced.scroll, Scroll::To(_)), "{synced:?}");
            assert_eq!(list.top_line(), Some(400));
            assert_eq!(list.scroll_top - (350 - flush * 50) as f32 * ROW, 6.0, "to the pixel");
        }
        // Nothing changed above: nothing is moved.
        assert_eq!(list.frame().scroll, Scroll::Keep);

        // The user's own scrolling between frames is kept, also when rows go at the same time.
        list.scroll_by(-10.0 * ROW);
        list.lines.drain(..30);
        list.frame();
        assert_eq!(list.top_line(), Some(390));
        // The top line itself is evicted: the viewport goes to the oldest line there is.
        list.lines.drain(..300);
        list.frame();
        assert_eq!(list.top_line(), list.lines.first().copied());
    }

    /// Regression: with the list painted empty, GPUI resets its position to zero. The anchor
    /// was only ever applied relative to the position, so when the rows came back the reader
    /// was at the oldest line.
    #[test]
    fn the_reading_position_survives_the_list_being_empty() {
        for (frames_empty, turned_off) in [(1, false), (4, false), (2, true)] {
            let mut list = following();
            list.scroll_top = 700.0 * ROW + 11.0;
            list.frame();
            if turned_off {
                list.viewport.turn_off();
            }
            list.frame();
            assert_eq!(list.top_line(), Some(700));

            // A filter that matches nothing, "None", a tab left and come back to: no rows.
            let all = std::mem::take(&mut list.lines);
            for _ in 0..frames_empty {
                assert_eq!(list.frame().scroll, Scroll::Keep);
                assert_eq!(list.scroll_top, 0.0, "the list resets its position when it has no rows");
            }
            // The rows come back, less what was evicted and plus what arrived meanwhile.
            list.lines = all;
            list.lines.drain(..120);
            list.lines.extend(1000..1300);
            let synced = list.frame();
            assert_eq!(synced.scroll, Scroll::To(580.0 * ROW + 11.0), "empty for {frames_empty} frames");
            assert_eq!(list.top_line(), Some(700));
            assert!(!synced.stopped && !list.viewport.following());
            // And from there it is anchored as before.
            list.lines.drain(..80);
            list.frame();
            assert_eq!((list.top_line(), list.scroll_top), (Some(700), 500.0 * ROW + 11.0));
        }

        // The line read last is itself gone when the rows return: its place by time.
        let mut list = following();
        list.scroll_top = 200.0 * ROW;
        list.frame();
        let all = std::mem::take(&mut list.lines);
        list.frame();
        list.lines = all.into_iter().filter(|line| line % 7 == 0).collect();
        list.frame();
        assert_eq!(list.top_line(), Some(203), "the first line shown at or after line 200");

        // While following, coming back from empty goes to the newest line.
        let mut list = following();
        let all = std::mem::take(&mut list.lines);
        list.frame();
        list.lines = all;
        assert_eq!(list.frame().scroll, Scroll::ToLatest);
        assert!(list.at_bottom() && list.viewport.following());
    }

    #[test]
    fn a_viewport_moved_on_purpose_forgets_its_anchor() {
        let mut list = following();
        list.scroll_top = 300.0 * ROW;
        list.frame();
        assert_eq!(list.viewport.top().map(|top| (top.mark, top.index)), Some((300, 300)));
        // `home`: the list is told to go to the first row; the old top must not pull it back.
        list.viewport.forget_top();
        list.scroll_top = 0.0;
        list.lines.drain(..10);
        assert_eq!(list.frame().scroll, Scroll::Keep);
        assert_eq!(list.top_line(), Some(10));
        assert_eq!(list.viewport.top().map(|top| (top.mark, top.index)), Some((10, 0)));
    }
}
