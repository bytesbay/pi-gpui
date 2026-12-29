//! Which split of the main area a tab is in, and which tab is in front.
//!
//! There are at most two splits, side by side. Everything follows the one
//! that had the keyboard last, as Zed's panes do: new tabs open there, and
//! the shortcuts for tabs are about its tabs.

/// One half of the main area; without a second one, all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Split {
    First,
    Second,
}

impl Split {
    pub(super) const ALL: [Self; 2] = [Self::First, Self::Second];
}

/// Generic over the tab so the rules can be tested without a window.
pub(super) struct Splits<T> {
    /// The tabs in the second split; every other tab is in the first.
    second: Vec<T>,
    /// Tabs that were in front, the last one at the end. The newest tab of a
    /// split is the one it shows. Tabs opened in the background are missing.
    recent: Vec<T>,
    focused: Split,
}

impl<T: Clone + PartialEq> Splits<T> {
    pub(super) fn new() -> Self {
        Self {
            second: Vec::new(),
            recent: Vec::new(),
            focused: Split::First,
        }
    }

    pub(super) fn focused(&self) -> Split {
        self.focused
    }

    pub(super) fn split_of(&self, tab: &T) -> Split {
        if self.second.contains(tab) {
            Split::Second
        } else {
            Split::First
        }
    }

    /// The tab on screen in `split`.
    pub(super) fn front(&self, split: Split) -> Option<&T> {
        self.recent
            .iter()
            .rev()
            .find(|tab| self.split_of(tab) == split)
    }

    /// Tabs that were in front, the last one first.
    pub(super) fn recent(&self) -> impl Iterator<Item = &T> {
        self.recent.iter().rev()
    }

    /// Puts a tab into `split`, without showing it.
    pub(super) fn place(&mut self, tab: &T, split: Split) {
        self.second.retain(|other| other != tab);
        if split == Split::Second {
            self.second.push(tab.clone());
        }
    }

    /// Shows a tab in its split, which gets the keyboard.
    pub(super) fn activate(&mut self, tab: &T) {
        self.recent.retain(|other| other != tab);
        self.recent.push(tab.clone());
        self.focused = self.split_of(tab);
    }

    /// The keyboard went into `split`.
    pub(super) fn focus(&mut self, split: Split) {
        if self.focused == split {
            return;
        }
        self.focused = split;
        if let Some(front) = self.front(split).cloned() {
            self.activate(&front);
        }
    }

    /// Shows nothing in `split`; its tabs stay.
    pub(super) fn clear(&mut self, split: Split) {
        let second = &self.second;
        self.recent
            .retain(|tab| second.contains(tab) != (split == Split::Second));
        self.focused = split;
    }

    /// `neighbour` takes over from a tab that closes, unless it was on
    /// screen later than that one.
    pub(super) fn replace(&mut self, closed: &T, neighbour: T) {
        let place = |wanted: &T, tabs: &[T]| tabs.iter().position(|tab| tab == wanted);
        let Some(at) = place(closed, &self.recent) else {
            return;
        };
        match place(&neighbour, &self.recent) {
            Some(older) if older < at => {
                self.recent.remove(older);
                self.recent[at - 1] = neighbour;
            }
            Some(_) => {}
            None => self.recent[at] = neighbour,
        }
    }

    /// Call after tabs closed or moved. `open` is every open tab, in order.
    /// The second split takes the place of an empty first one, except for the
    /// tabs that `stay` in it.
    pub(super) fn settle(&mut self, open: &[T], stay: impl Fn(&T) -> bool) {
        self.second.retain(|tab| open.contains(tab));
        self.recent.retain(|tab| open.contains(tab));
        let in_first = open.iter().any(|tab| self.split_of(tab) == Split::First);
        if !in_first && !self.second.iter().all(&stay) {
            let moved = |tab: &T| !stay(tab);
            if self.front(Split::Second).is_some_and(moved) {
                self.focused = Split::First;
            }
            self.second.retain(stay);
        }
        if self.second.is_empty() {
            self.focused = Split::First;
        }
        for split in Split::ALL {
            if self.front(split).is_none()
                && let Some(tab) = open.iter().find(|tab| self.split_of(tab) == split)
            {
                // As the oldest one, so the other split's tab stays newer.
                self.recent.insert(0, tab.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE_STAY: fn(&&str) -> bool = |_| false;

    /// `a` and `b` in the first split, `c` and `d` in the second.
    fn two_splits() -> Splits<&'static str> {
        let mut splits = Splits::new();
        for tab in ["a", "b"] {
            splits.activate(&tab);
        }
        for tab in ["c", "d"] {
            splits.place(&tab, Split::Second);
            splits.activate(&tab);
        }
        splits
    }

    #[test]
    fn each_split_shows_its_newest_tab() {
        let mut splits = two_splits();
        assert_eq!(splits.front(Split::First), Some(&"b"));
        assert_eq!(splits.front(Split::Second), Some(&"d"));
        assert_eq!(splits.focused(), Split::Second);

        splits.activate(&"a");
        assert_eq!(splits.front(Split::First), Some(&"a"));
        assert_eq!(splits.front(Split::Second), Some(&"d"));
        assert_eq!(splits.focused(), Split::First);
    }

    #[test]
    fn a_focused_split_has_the_newest_tab() {
        let mut splits = two_splits();
        splits.focus(Split::First);
        assert_eq!(splits.focused(), Split::First);
        assert_eq!(splits.recent().next(), Some(&"b"));
        // What the splits show is the same as before.
        assert_eq!(splits.front(Split::Second), Some(&"d"));
    }

    #[test]
    fn a_tab_opened_in_the_background_is_not_shown() {
        let mut splits = two_splits();
        splits.place(&"e", Split::Second);
        assert_eq!(splits.front(Split::Second), Some(&"d"));
        assert_eq!(splits.focused(), Split::Second);
    }

    #[test]
    fn the_neighbour_or_the_last_tab_takes_over() {
        let mut splits = two_splits();
        splits.settle(&["a", "b", "c"], NONE_STAY);
        assert_eq!(splits.front(Split::Second), Some(&"c"));

        // `x` was never on screen, but is next to the closed tab.
        splits.replace(&"b", "x");
        splits.settle(&["a", "x", "c"], NONE_STAY);
        assert_eq!(splits.front(Split::First), Some(&"x"));

        // Closed behind another tab: that one stays in front.
        splits.replace(&"a", "x");
        splits.settle(&["x", "c"], NONE_STAY);
        assert_eq!(splits.front(Split::First), Some(&"x"));
        assert_eq!(splits.focused(), Split::Second);
    }

    #[test]
    fn an_older_neighbour_takes_the_place_of_the_closed_tab() {
        let mut splits = two_splits();
        splits.activate(&"b");
        splits.replace(&"b", "a");
        splits.settle(&["a", "c", "d"], NONE_STAY);
        assert_eq!(splits.front(Split::First), Some(&"a"));
        assert_eq!(splits.recent().next(), Some(&"a"));
        assert_eq!(splits.focused(), Split::First);
    }

    #[test]
    fn an_empty_second_split_goes() {
        let mut splits = two_splits();
        splits.settle(&["a", "b"], NONE_STAY);
        assert_eq!(splits.focused(), Split::First);
        assert_eq!(splits.front(Split::First), Some(&"b"));
        assert_eq!(splits.front(Split::Second), None);
    }

    #[test]
    fn the_second_split_takes_the_place_of_an_empty_first() {
        let mut splits = two_splits();
        splits.settle(&["c", "d"], NONE_STAY);
        assert_eq!(splits.split_of(&"d"), Split::First);
        assert_eq!(splits.front(Split::First), Some(&"d"));
        assert_eq!(splits.focused(), Split::First);
    }

    #[test]
    fn files_stay_in_a_pane_of_their_own() {
        let mut splits = two_splits();
        // Only `c` is a file.
        splits.settle(&["c", "d"], |tab| *tab == "c");
        assert_eq!(splits.front(Split::First), Some(&"d"));
        assert_eq!(splits.front(Split::Second), Some(&"c"));
        assert_eq!(splits.focused(), Split::First);

        // Nothing but files: the first split is empty and stays.
        splits.settle(&["c"], |tab| *tab == "c");
        assert_eq!(splits.front(Split::First), None);
        assert_eq!(splits.split_of(&"c"), Split::Second);
    }

    #[test]
    fn a_cleared_split_shows_nothing_until_a_tab_is_picked() {
        let mut splits = two_splits();
        splits.clear(Split::First);
        assert_eq!(splits.front(Split::First), None);
        assert_eq!(splits.front(Split::Second), Some(&"d"));
        assert_eq!(splits.focused(), Split::First);
        splits.activate(&"a");
        assert_eq!(splits.front(Split::First), Some(&"a"));
    }

    #[test]
    fn a_split_with_tabs_shows_one_after_the_last_was_closed() {
        let mut splits = Splits::new();
        splits.activate(&"settings");
        splits.settle(&["background"], NONE_STAY);
        assert_eq!(splits.front(Split::First), Some(&"background"));
    }
}
