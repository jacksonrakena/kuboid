//! The ordered tabs of one window and which of them is active. Pure: no UI types, so every rule
//! (where a new tab goes, which tab takes over when one closes, what a move does to the active
//! tab) is unit-tested here.

/// An ordered list with one active item. `active` is meaningless while the list is empty.
pub struct TabList<T> {
    items: Vec<T>,
    active: usize,
    /// Tabs opened from the active tab since it became active: the next one goes after them,
    /// so links opened in a row appear in the order they were opened.
    run: usize,
}

impl<T> Default for TabList<T> {
    fn default() -> Self {
        Self { items: Vec::new(), active: 0, run: 0 }
    }
}

impl<T> TabList<T> {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn active_item(&self) -> Option<&T> {
        self.items.get(self.active)
    }

    pub fn get(&self, index: usize) -> Option<&T> {
        self.items.get(index)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }

    pub fn position(&self, found: impl FnMut(&T) -> bool) -> Option<usize> {
        self.items.iter().position(found)
    }

    /// Inserts at `index` (clamped). Without `activate` the active item stays the same one.
    pub fn insert(&mut self, index: usize, item: T, activate: bool) -> usize {
        let index = self.place(index, item, activate);
        self.run = 0;
        index
    }

    fn place(&mut self, index: usize, item: T, activate: bool) -> usize {
        let index = index.min(self.items.len());
        let first = self.items.is_empty();
        self.items.insert(index, item);
        if activate || first {
            self.active = index;
        } else if index <= self.active {
            self.active += 1;
        }
        index
    }

    /// Inserts a tab opened from `opener`: right after it, or after the tabs it has already
    /// opened since it became active. Returns where it went.
    pub fn insert_after(&mut self, opener: usize, item: T, activate: bool) -> usize {
        let from_active = opener == self.active;
        let run = if from_active { self.run } else { 0 };
        let index = self.place(opener.saturating_add(1).saturating_add(run), item, activate);
        if activate {
            self.run = 0;
        } else if from_active {
            self.run += 1;
        }
        index
    }

    /// Removes the item at `index`. When it was the active one, its right neighbour takes over,
    /// else its left one. Panics when out of bounds.
    pub fn remove(&mut self, index: usize) -> T {
        let item = self.items.remove(index);
        if index < self.active || (index == self.active && self.active == self.items.len()) {
            self.active = self.active.saturating_sub(1);
        }
        self.run = 0;
        item
    }

    /// Moves the item at `from` so that it ends up at `to` (clamped). The active item stays the
    /// same item, wherever it lands.
    pub fn move_to(&mut self, from: usize, to: usize) {
        if from >= self.items.len() {
            return;
        }
        let to = to.min(self.items.len() - 1);
        if from == to {
            return;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        self.active = if self.active == from {
            to
        } else if from < self.active && self.active <= to {
            self.active - 1
        } else if to <= self.active && self.active < from {
            self.active + 1
        } else {
            self.active
        };
        self.run = 0;
    }

    /// Rearranges the items: the one at `order[n]` becomes the `n`-th. The active item stays the
    /// same item, wherever it lands. False (and nothing happens) unless `order` names every
    /// item exactly once and moves at least one.
    pub fn reorder(&mut self, order: &[usize]) -> bool {
        let len = self.items.len();
        let mut seen = vec![false; len];
        let permutation =
            order.len() == len && order.iter().all(|&at| at < len && !std::mem::replace(&mut seen[at], true));
        if !permutation || order.iter().enumerate().all(|(new, old)| new == *old) {
            return false;
        }
        let mut old: Vec<Option<T>> = std::mem::take(&mut self.items).into_iter().map(Some).collect();
        self.items = order.iter().filter_map(|&at| old[at].take()).collect();
        self.active = order.iter().position(|&at| at == self.active).unwrap_or(0);
        self.run = 0;
        true
    }

    /// Makes `index` the active item; false when it already was, or does not exist.
    pub fn activate(&mut self, index: usize) -> bool {
        if index >= self.items.len() || index == self.active {
            return false;
        }
        self.active = index;
        self.run = 0;
        true
    }

    /// The item that is active once every item `close` picks is closed: the active one when
    /// it stays (or when nothing would), else the nearest that stays, the right one on a tie.
    /// Whoever closes several items activates this one first, so that no item is shown merely
    /// because its neighbour was closed a moment before it.
    pub fn survivor(&self, close: impl Fn(usize) -> bool) -> usize {
        if !close(self.active) {
            return self.active;
        }
        let stays = (0..self.items.len()).filter(|index| !close(*index));
        stays.min_by_key(|index| (index.abs_diff(self.active), *index < self.active)).unwrap_or(self.active)
    }

    /// The item after the active one, wrapping.
    pub fn next(&self) -> usize {
        if self.items.is_empty() { 0 } else { (self.active + 1) % self.items.len() }
    }

    /// The item before the active one, wrapping.
    pub fn prev(&self) -> usize {
        if self.items.is_empty() { 0 } else { (self.active + self.items.len() - 1) % self.items.len() }
    }

    /// `cmd-1`..`cmd-8` select that tab if it exists; `cmd-9` always selects the last one.
    pub fn nth(&self, n: usize) -> Option<usize> {
        match n {
            1..=8 => (n <= self.items.len()).then(|| n - 1),
            9 => self.items.len().checked_sub(1),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&'static str], active: usize) -> TabList<&'static str> {
        let mut list = TabList::default();
        for (index, item) in items.iter().enumerate() {
            list.insert(index, *item, false);
        }
        list.activate(active);
        list
    }

    fn show(list: &TabList<&'static str>) -> String {
        list.iter()
            .enumerate()
            .map(|(i, item)| if i == list.active() { format!("[{item}]") } else { item.to_string() })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn inserting_keeps_or_takes_the_active_tab() {
        let mut tabs = TabList::default();
        assert!(tabs.is_empty() && tabs.active_item().is_none());
        tabs.insert(7, "a", false);
        assert_eq!(show(&tabs), "[a]", "the first tab is active whatever was asked");
        tabs.insert(1, "b", false);
        assert_eq!(show(&tabs), "[a] b");
        tabs.insert(0, "c", false);
        assert_eq!(show(&tabs), "c [a] b", "a tab inserted before the active one does not change which is active");
        tabs.insert(1, "d", true);
        assert_eq!(show(&tabs), "c [d] a b");
        tabs.insert(99, "e", true);
        assert_eq!(show(&tabs), "c d a b [e]", "the index is clamped");
        assert_eq!((tabs.len(), tabs.get(2).copied(), tabs.position(|t| *t == "b")), (5, Some("a"), Some(3)));
    }

    #[test]
    fn tabs_opened_from_a_tab_line_up_after_it_in_order() {
        let mut tabs = list(&["a", "b", "c"], 1);
        assert_eq!(tabs.insert_after(1, "b1", false), 2);
        assert_eq!(tabs.insert_after(1, "b2", false), 3);
        assert_eq!(show(&tabs), "a [b] b1 b2 c", "background tabs keep the order they were opened in");
        // Switching away and back starts a new run right after the opener.
        tabs.activate(0);
        tabs.activate(1);
        assert_eq!(tabs.insert_after(1, "b3", false), 2);
        assert_eq!(show(&tabs), "a [b] b3 b1 b2 c");
        // A foreground tab becomes active and ends the run.
        assert_eq!(tabs.insert_after(1, "b4", true), 3);
        assert_eq!(show(&tabs), "a b b3 [b4] b1 b2 c");
        // Opened from a tab that is not the active one: right after it.
        assert_eq!(tabs.insert_after(0, "a1", false), 1);
        assert_eq!(show(&tabs), "a a1 b b3 [b4] b1 b2 c");
        assert_eq!(tabs.insert_after(99, "z", false), 8, "an opener that is gone appends");
    }

    #[test]
    fn closing_the_active_tab_activates_the_right_neighbour_else_the_left() {
        let mut tabs = list(&["a", "b", "c", "d"], 1);
        assert_eq!(tabs.remove(1), "b");
        assert_eq!(show(&tabs), "a [c] d", "the right neighbour takes over");
        assert_eq!(tabs.remove(0), "a");
        assert_eq!(show(&tabs), "[c] d", "closing a tab before the active one keeps it active");
        assert_eq!(tabs.remove(1), "d");
        assert_eq!(show(&tabs), "[c]", "closing a tab after it too");
        let mut tabs = list(&["a", "b", "c"], 2);
        assert_eq!(tabs.remove(2), "c");
        assert_eq!(show(&tabs), "a [b]", "the last tab falls back to the left");
        tabs.remove(1);
        tabs.remove(0);
        assert!(tabs.is_empty());
    }

    #[test]
    fn closing_several_tabs_names_the_one_that_takes_over_first() {
        // "Close Others" on a background tab: that tab, not the neighbours on the way to it.
        let tabs = list(&["a", "b", "c", "d", "e"], 4);
        assert_eq!(tabs.survivor(|index| index != 0), 0);
        // "Close Tabs to the Right" of b while d is shown: b.
        let tabs = list(&["a", "b", "c", "d", "e"], 3);
        assert_eq!(tabs.survivor(|index| index > 1), 1);
        // The active tab stays: nothing else is shown.
        assert_eq!(tabs.survivor(|index| index != 3), 3);
        assert_eq!(tabs.survivor(|index| index > 3), 3);
        // The nearest tab that stays, the right one on a tie.
        assert_eq!(tabs.survivor(|index| index == 3), 4);
        assert_eq!(tabs.survivor(|index| index == 3 || index == 4), 2);
        assert_eq!(tabs.survivor(|index| (2..=3).contains(&index)), 4);
        // Nothing would be left: the active tab is the one to keep.
        assert_eq!(tabs.survivor(|_| true), 3);
    }

    #[test]
    fn moving_a_tab_keeps_the_same_tab_active() {
        let mut tabs = list(&["a", "b", "c", "d"], 0);
        tabs.move_to(0, 2);
        assert_eq!(show(&tabs), "b c [a] d", "the active tab is the one moved");
        tabs.move_to(3, 0);
        assert_eq!(show(&tabs), "d b c [a]", "a tab moved in front of it");
        tabs.move_to(0, 3);
        assert_eq!(show(&tabs), "b c [a] d", "a tab moved from before it to after it");
        tabs.move_to(1, 0);
        assert_eq!(show(&tabs), "c b [a] d", "a move that does not cross it");
        tabs.move_to(1, 99);
        assert_eq!(show(&tabs), "c [a] d b", "the target is clamped");
        tabs.move_to(2, 2);
        tabs.move_to(42, 0);
        assert_eq!(show(&tabs), "c [a] d b", "no-ops");
    }

    /// "Group tabs by cluster": the strip is rearranged in one go and the tab being shown is
    /// still the one being shown.
    #[test]
    fn reordering_keeps_the_same_tab_active_and_refuses_what_is_not_a_permutation() {
        let mut tabs = list(&["a1", "b1", "a2", "c1", "b2"], 2);
        assert!(tabs.reorder(&[0, 2, 1, 4, 3]));
        assert_eq!(show(&tabs), "a1 [a2] b1 b2 c1");
        assert!(!tabs.reorder(&[0, 1, 2, 3, 4]), "nothing moves");
        assert!(!tabs.reorder(&[0, 1, 2, 3]), "too short");
        assert!(!tabs.reorder(&[0, 1, 2, 3, 3]), "an item twice");
        assert!(!tabs.reorder(&[0, 1, 2, 3, 5]), "out of range");
        assert_eq!(show(&tabs), "a1 [a2] b1 b2 c1", "a refused order changes nothing");
        assert!(tabs.reorder(&[4, 3, 2, 1, 0]));
        assert_eq!(show(&tabs), "c1 b2 b1 [a2] a1");
        // A run of background tabs ends with the reorder: the next one goes right after its opener.
        tabs.insert_after(3, "a3", false);
        assert!(tabs.reorder(&[1, 0, 2, 3, 4, 5]));
        assert_eq!(tabs.insert_after(tabs.active(), "a4", false), tabs.active() + 1);
        assert!(!TabList::<&str>::default().reorder(&[]));
    }

    #[test]
    fn selecting_by_key_wraps_and_cmd_9_is_the_last_tab() {
        let mut tabs = list(&["a", "b", "c"], 0);
        assert_eq!((tabs.next(), tabs.prev()), (1, 2));
        assert!(tabs.activate(2) && !tabs.activate(2) && !tabs.activate(3));
        assert_eq!((tabs.next(), tabs.prev()), (0, 1));
        assert_eq!((tabs.nth(1), tabs.nth(3), tabs.nth(4), tabs.nth(8)), (Some(0), Some(2), None, None));
        assert_eq!((tabs.nth(9), tabs.nth(0), tabs.nth(10)), (Some(2), None, None));
        let empty = TabList::<&str>::default();
        assert_eq!((empty.next(), empty.prev(), empty.nth(9), empty.nth(1)), (0, 0, None, None));
    }
}
