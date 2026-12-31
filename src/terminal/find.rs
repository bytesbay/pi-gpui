//! Find in the terminal (`⌘F` on macOS, `Ctrl+Shift+F` on Linux and Windows):
//! searches the screen and its scrollback, also across wrapped lines.
//!
//! The shell's thread and the interface share the terminal behind a lock, and
//! a full history takes tens of milliseconds to search. So the lock is held
//! only to copy the characters out ([`Snapshot`]); the search runs on the copy,
//! on a background thread. What is on screen is looked through again for every
//! frame ([`on_screen`]), so the marks are always where the text is.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::atomic::{AtomicBool, Ordering};

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions as _, Scroll};
use alacritty_terminal::index::{Column, Line, Point as Cell};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Flags;

use crate::selectable::find_matches;

/// Cap matches so a one-letter query over a full history stays responsive.
pub const MAX_MATCHES: usize = 10_000;
/// How far a wrapped line is followed beyond the edges of the screen.
const WRAPPED_ROWS: i32 = 50;

/// One match in terminal grid coordinates (inclusive on both ends).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match {
    pub start: Cell,
    /// Last cell of the match (for a wide character, its trailing spacer column).
    pub end: Cell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Next,
    Previous,
}

/// The second cell of a wide character. Control characters are never kept as
/// such, so these two cannot be mixed up with text.
const SPACER: char = '\0';
/// The last cell of a row, left empty because a wide character did not fit.
const FILLER: char = '\u{1}';

/// The characters of some rows, copied out of the terminal.
pub struct Snapshot {
    /// Line of the first row.
    top: i32,
    columns: usize,
    history: usize,
    /// One for every cell, without the empty end of a row.
    cells: Vec<char>,
    /// Where each row starts in `cells`, and where the last one ends.
    starts: Vec<usize>,
    /// Rows that go on in the next one.
    wraps: Vec<bool>,
    /// Characters drawn over that of a cell: accents, parts of emoji.
    combined: Vec<(usize, char)>,
}

impl Snapshot {
    /// Everything there is.
    pub fn new<T>(term: &Term<T>) -> Self {
        Self::of(term, term.topmost_line().0, term.bottommost_line().0)
    }

    fn of<T>(term: &Term<T>, top: i32, bottom: i32) -> Self {
        let grid = term.grid();
        let last_column = term.last_column();
        let rows = (bottom - top + 1).max(0) as usize;
        let mut snapshot = Self {
            top,
            columns: term.columns(),
            history: term.history_size(),
            cells: Vec::new(),
            starts: Vec::with_capacity(rows + 1),
            wraps: Vec::with_capacity(rows),
            combined: Vec::new(),
        };
        for line in top..=bottom {
            let row = &grid[Line(line)];
            let start = snapshot.cells.len();
            snapshot.starts.push(start);
            let wraps = row[last_column].flags.contains(Flags::WRAPLINE);
            snapshot.wraps.push(wraps);
            if row.is_clear() {
                continue;
            }
            // Padding cells at the end of a line are not spaces someone
            // printed: a query with a space must not match there.
            let mut length = start;
            for cell in &row[..] {
                let character = match cell.c {
                    _ if cell.flags.contains(Flags::WIDE_CHAR_SPACER) => SPACER,
                    _ if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) => FILLER,
                    character if character.is_control() => ' ',
                    character => character,
                };
                if let Some(combined) = cell.zerowidth() {
                    let at = snapshot.cells.len();
                    snapshot
                        .combined
                        .extend(combined.iter().map(|character| (at, *character)));
                    length = at + 1;
                }
                snapshot.cells.push(character);
                if character != ' ' {
                    length = snapshot.cells.len();
                }
            }
            if !wraps {
                snapshot.cells.truncate(length);
            }
        }
        snapshot.starts.push(snapshot.cells.len());
        snapshot
    }

    fn rows(&self) -> usize {
        self.wraps.len()
    }

    /// Tells the text of a row from that of another.
    fn hash(&self, row: usize) -> u64 {
        let cells = self.starts[row]..self.starts[row + 1];
        let combined = self.combined_in(&cells);
        let mut hasher = DefaultHasher::new();
        self.cells[cells.clone()].hash(&mut hasher);
        for (at, character) in combined {
            (at - cells.start, character).hash(&mut hasher);
        }
        hasher.finish()
    }

    fn combined_in(&self, cells: &std::ops::Range<usize>) -> &[(usize, char)] {
        let from = self.combined.partition_point(|(at, _)| *at < cells.start);
        let to = self.combined.partition_point(|(at, _)| *at < cells.end);
        &self.combined[from..to]
    }

    /// Finds case-insensitive matches of `query`, sorted top to bottom, and
    /// whether there were more than `max`: then the newest ones, nearest the
    /// prompt, are kept. `None` when `cancelled` in between.
    fn matches(
        &self,
        query: &str,
        max: usize,
        cancelled: &AtomicBool,
    ) -> Option<(Vec<Match>, bool)> {
        let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        let mut matches = Vec::new();
        if needle.is_empty() || max == 0 {
            return Some((matches, false));
        }
        let mut text = String::new();
        // For every byte of `text`, its cell.
        let mut cell_of: Vec<u32> = Vec::new();
        // From the newest line to the oldest: a cap drops ancient history
        // rather than matches on the screen.
        let mut end = self.rows();
        while end > 0 {
            if cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let mut first = end - 1;
            while first > 0 && self.wraps[first - 1] {
                first -= 1;
            }
            let cells = self.starts[first]..self.starts[end];
            text.clear();
            cell_of.clear();
            let mut combined = self.combined_in(&cells).iter().peekable();
            for at in cells.clone() {
                let character = self.cells[at];
                if !matches!(character, SPACER | FILLER) {
                    text.push(character);
                }
                while let Some((_, mark)) = combined.next_if(|(of, _)| *of == at) {
                    text.push(*mark);
                }
                cell_of.resize(text.len(), (at - cells.start) as u32);
            }
            for range in find_matches(&text, &needle).into_iter().rev() {
                if matches.len() == max {
                    matches.reverse();
                    return Some((matches, true));
                }
                let from = cells.start + cell_of[range.start] as usize;
                let mut to = cells.start + cell_of[range.end - 1] as usize;
                if self.cells.get(to + 1) == Some(&SPACER) {
                    to += 1;
                }
                matches.push(Match {
                    start: self.cell(from, first..end),
                    end: self.cell(to, first..end),
                });
            }
            end = first;
        }
        matches.reverse();
        Some((matches, false))
    }

    /// The row, one of `rows`, and the column of a cell.
    fn place(&self, at: usize, rows: std::ops::Range<usize>) -> (usize, usize) {
        let starts = &self.starts[rows.start..rows.end];
        let row = rows.start + starts.partition_point(|start| *start <= at) - 1;
        (row, at - self.starts[row])
    }

    fn cell(&self, at: usize, rows: std::ops::Range<usize>) -> Cell {
        let (row, column) = self.place(at, rows);
        Cell::new(Line(self.top + row as i32), Column(column))
    }
}

/// What a search over everything found, and enough about the text to follow a
/// match when more output moves it.
#[derive(Default)]
pub struct Found {
    /// Top to bottom, in lines as they were counted at that moment.
    pub matches: Vec<Match>,
    /// There were more, further up.
    pub truncated: bool,
    /// Of every row, from the top of the history.
    hashes: Vec<u64>,
    history: usize,
    columns: usize,
}

impl Found {
    /// `None` when `cancelled` before it is done.
    pub fn search(snapshot: &Snapshot, query: &str, cancelled: &AtomicBool) -> Option<Self> {
        let (matches, truncated) = snapshot.matches(query, MAX_MATCHES, cancelled)?;
        Some(Self {
            matches,
            truncated,
            hashes: (0..snapshot.rows()).map(|row| snapshot.hash(row)).collect(),
            history: snapshot.history,
            columns: snapshot.columns,
        })
    }

    /// The match at `index`, to look for it on the screen later.
    pub fn spot(&self, index: usize) -> Option<Spot> {
        let matched = *self.matches.get(index)?;
        Some(Spot {
            matched,
            hash: *self.hashes.get(self.row(matched.start.line)?)?,
            history: self.history,
        })
    }

    fn row(&self, line: Line) -> Option<usize> {
        usize::try_from(line.0 + self.history as i32).ok()
    }

    /// Where the match at `index` of an `older` search is among these: the
    /// same place in the text, or what is nearest to it now.
    pub fn follow(&self, older: &Found, index: usize) -> Option<usize> {
        let last = self.matches.len().checked_sub(1)?;
        let old = older.matches.get(index)?;
        let from_the_end = older.matches.len() - 1 - index;
        if older.columns != self.columns {
            // Another width wraps the lines anew.
            return Some(last.saturating_sub(from_the_end));
        }
        let gone = self.gone_since(older);
        if gone == older.history && gone > 0 {
            // Cleared, or so much came that nothing old is left.
            return Some(last.saturating_sub(from_the_end));
        }
        let Some(row) = older
            .row(old.start.line)
            .and_then(|row| row.checked_sub(gone))
        else {
            return Some(0);
        };
        let place = (row as i32 - self.history as i32, old.start.column);
        let at = self
            .matches
            .partition_point(|matched| (matched.start.line.0, matched.start.column) < place);
        Some(at.min(last))
    }

    /// How many rows the full history dropped at its top since `older`. The
    /// terminal does not count them, but rows of the history never change: the
    /// end of the older one is the start of this one.
    fn gone_since(&self, older: &Found) -> usize {
        let new = &self.hashes[..self.history.min(self.hashes.len())];
        let old = &older.hashes[..older.history.min(older.hashes.len())];
        // Knuth, Morris and Pratt: how much of the start of `new` the text
        // read so far ends with.
        let mut border = vec![0; new.len()];
        let mut length = 0;
        for at in 1..new.len() {
            while length > 0 && new[at] != new[length] {
                length = border[length - 1];
            }
            if new[at] == new[length] {
                length += 1;
            }
            border[at] = length;
        }
        let mut length = 0;
        for hash in old {
            while length > 0 && (length == new.len() || new[length] != *hash) {
                length = border[length - 1];
            }
            if new.get(length) == Some(hash) {
                length += 1;
            }
        }
        old.len() - length
    }
}

/// The match the person is at, as a search found it.
#[derive(Clone, Copy, Debug)]
pub struct Spot {
    matched: Match,
    /// Of the row it starts in.
    hash: u64,
    history: usize,
}

impl Spot {
    /// Its first line now, when output came after the search.
    fn line<T>(&self, term: &Term<T>) -> Line {
        let moved = term.history_size() as i32 - self.history as i32;
        self.matched.start.line - moved
    }

    fn is_at(&self, matched: &Match, hash: u64) -> bool {
        matched.start.column == self.matched.start.column && hash == self.hash
    }

    /// Scrolls the terminal so the match is comfortably in view, clear of the
    /// floating find bar at the top when history allows.
    pub fn reveal<T: EventListener>(&self, term: &mut Term<T>) {
        let screen_lines = term.screen_lines() as i32;
        let history = term.history_size() as i32;
        let current_offset = term.grid().display_offset() as i32;
        let start = self.line(term).max(term.topmost_line());
        let end = start + (self.matched.end.line - self.matched.start.line).0;
        let start_row = start.0 + current_offset;
        let end_row = end.0 + current_offset;
        let top_margin = if screen_lines > 4 { 2 } else { 0 };
        let bottom_margin = if screen_lines > 4 { 1 } else { 0 };
        if start_row >= top_margin && end_row < screen_lines - bottom_margin {
            return;
        }
        let target_row = (screen_lines / 3).max(top_margin);
        let wanted_offset = (target_row - start.0).clamp(0, history);
        if wanted_offset != current_offset {
            term.scroll_display(Scroll::Delta(wanted_offset - current_offset));
        }
    }
}

/// The matches on the screen as it is now, and which of them is `current`.
pub fn on_screen<T>(
    term: &Term<T>,
    query: &str,
    current: Option<Spot>,
) -> (Vec<Match>, Option<usize>) {
    if query.is_empty() {
        return (Vec::new(), None);
    }
    let grid = term.grid();
    let last_column = term.last_column();
    let offset = grid.display_offset() as i32;
    let (first, last) = (-offset, term.screen_lines() as i32 - 1 - offset);
    let wraps = |line: i32| {
        grid[Line(line)][last_column]
            .flags
            .contains(Flags::WRAPLINE)
    };
    let mut top = first;
    while top > term.topmost_line().0 && first - top < WRAPPED_ROWS && wraps(top - 1) {
        top -= 1;
    }
    let mut bottom = last;
    while bottom < term.bottommost_line().0 && bottom - last < WRAPPED_ROWS && wraps(bottom) {
        bottom += 1;
    }
    let snapshot = Snapshot::of(term, top, bottom);
    let (mut matches, _) = snapshot
        .matches(query, usize::MAX, &AtomicBool::new(false))
        .unwrap_or_default();
    matches.retain(|matched| matched.end.line.0 >= first && matched.start.line.0 <= last);
    let current = current.and_then(|spot| {
        // A full history moves lines without saying so. They only move up.
        let line = spot.line(term);
        let is_it = |matched: &Match| {
            let row = (matched.start.line.0 - top) as usize;
            matched.start.line <= line && spot.is_at(matched, snapshot.hash(row))
        };
        matches.iter().rposition(is_it)
    });
    (matches, current)
}

/// Picks the newest match at or above the bottom of the current viewport,
/// falling back to the last match overall.
pub fn initial_match(matches: &[Match], viewport_bottom: Line) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let above_or_in = matches.partition_point(|matched| matched.start.line <= viewport_bottom);
    Some(if above_or_in > 0 {
        above_or_in - 1
    } else {
        matches.len() - 1
    })
}

pub fn step_match(current: Option<usize>, len: usize, step: Step) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (current, step) {
        (Some(index), Step::Next) => (index + 1) % len,
        (Some(index), Step::Previous) => (index + len - 1) % len,
        (None, Step::Next) => 0,
        (None, Step::Previous) => len - 1,
    })
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::{Config, test::TermSize};
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

    use super::*;

    fn terminal(columns: usize, lines: usize, output: &str) -> Term<VoidListener> {
        let config = Config {
            scrolling_history: 200,
            ..Config::default()
        };
        let mut term = Term::new(config, &TermSize::new(columns, lines), VoidListener);
        Processor::<StdSyncHandler>::new().advance(&mut term, output.as_bytes());
        term
    }

    /// A whole search, as the find bar does it.
    fn search<T>(term: &Term<T>, query: &str, max: usize) -> (Vec<Match>, bool) {
        Snapshot::new(term)
            .matches(query, max, &AtomicBool::new(false))
            .unwrap()
    }

    fn found<T>(term: &Term<T>, query: &str) -> Found {
        Found::search(&Snapshot::new(term), query, &AtomicBool::new(false)).unwrap()
    }

    fn print(term: &mut Term<VoidListener>, output: &str) {
        Processor::<StdSyncHandler>::new().advance(term, output.as_bytes());
    }

    fn numbered(lines: std::ops::Range<usize>) -> String {
        lines.map(|line| format!("line {line} x\r\n")).collect()
    }

    /// The text of the row a match starts in.
    fn row_text<T>(term: &Term<T>, line: Line) -> String {
        let row = &term.grid()[line];
        let text: String = row[..].iter().map(|cell| cell.c).collect();
        text.trim_end().to_string()
    }

    #[test]
    fn finds_case_insensitive_matches_in_scrollback_and_screen() {
        let mut output = String::new();
        for i in 1..=15 {
            output.push_str(&format!("line {i}: Foo and BAR\r\n"));
        }
        let term = terminal(40, 5, &output);
        assert!(term.history_size() > 0);
        let (matches, truncated) = search(&term, "foo", MAX_MATCHES);
        assert!(!truncated);
        assert_eq!(matches.len(), 15);
        // Sorted from oldest scrollback line to newest visible line.
        assert!(matches.windows(2).all(|pair| pair[0].start < pair[1].start));
        assert!(matches[0].start.line < Line(0));
    }

    #[test]
    fn matches_across_wrapped_lines() {
        let term = terminal(10, 4, "hello_world_needle_end");
        let (matches, truncated) = search(&term, "world_needle", MAX_MATCHES);
        assert!(!truncated);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start, Cell::new(Line(0), Column(6)));
        assert_eq!(matches[0].end, Cell::new(Line(1), Column(7)));
    }

    #[test]
    fn wide_characters_cover_both_cells() {
        let term = terminal(20, 4, "ab中文cd");
        let (matches, _) = search(&term, "中文", MAX_MATCHES);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start, Cell::new(Line(0), Column(2)));
        // Each wide character spans 2 columns: cols 2..=3 and 4..=5.
        assert_eq!(matches[0].end, Cell::new(Line(0), Column(5)));
    }

    #[test]
    fn truncation_keeps_newest_matches() {
        let mut output = String::new();
        for i in 1..=20 {
            output.push_str(&format!("hit-{i:02}\r\n"));
        }
        let term = terminal(20, 5, &output);
        let (matches, truncated) = search(&term, "hit-", 3);
        assert!(truncated);
        assert_eq!(matches.len(), 3);
        // The last match is on the most recent line before the empty cursor row.
        assert_eq!(matches[2].start.line, Line(3));
    }

    #[test]
    fn scroll_to_match_reveals_scrollback_and_keeps_visible_matches() {
        let mut output = String::new();
        for i in 1..=40 {
            output.push_str(&format!("row {i:02}\r\n"));
        }
        let mut term = terminal(20, 10, &output);
        let result = found(&term, "row 05");
        assert_eq!(result.matches.len(), 1);
        let old = result.matches[0];
        let spot = result.spot(0).unwrap();
        assert!(old.start.line < Line(0));

        spot.reveal(&mut term);
        let offset = term.grid().display_offset() as i32;
        let row_on_screen = old.start.line.0 + offset;
        assert!((2..9).contains(&row_on_screen));

        // Calling again when already comfortably visible does not move scroll.
        spot.reveal(&mut term);
        assert_eq!(term.grid().display_offset() as i32, offset);
    }

    #[test]
    fn initial_and_step_pick_newest_then_wrap() {
        let matches = vec![
            Match {
                start: Cell::new(Line(-5), Column(0)),
                end: Cell::new(Line(-5), Column(2)),
            },
            Match {
                start: Cell::new(Line(1), Column(0)),
                end: Cell::new(Line(1), Column(2)),
            },
            Match {
                start: Cell::new(Line(4), Column(0)),
                end: Cell::new(Line(4), Column(2)),
            },
        ];
        assert_eq!(initial_match(&matches, Line(2)), Some(1));
        assert_eq!(initial_match(&matches, Line(4)), Some(2));
        assert_eq!(step_match(Some(2), 3, Step::Previous), Some(1));
        assert_eq!(step_match(Some(0), 3, Step::Previous), Some(2));
        assert_eq!(step_match(Some(2), 3, Step::Next), Some(0));
    }

    #[test]
    fn a_wide_character_that_did_not_fit_leaves_no_gap() {
        // The last of five columns stays empty: 文 takes two.
        let term = terminal(5, 4, "ab中文c");
        let (matches, _) = search(&term, "中文c", MAX_MATCHES);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start, Cell::new(Line(0), Column(2)));
        assert_eq!(matches[0].end, Cell::new(Line(1), Column(2)));
        let (matches, _) = search(&term, "中", MAX_MATCHES);
        assert_eq!(matches[0].end, Cell::new(Line(0), Column(3)));
    }

    #[test]
    fn finds_accents_and_not_the_empty_end_of_a_line() {
        let term = terminal(20, 4, "cafe\u{301} ole\r\nb");
        let (matches, _) = search(&term, "E\u{301} O", MAX_MATCHES);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start, Cell::new(Line(0), Column(3)));
        assert_eq!(matches[0].end, Cell::new(Line(0), Column(5)));
        assert!(search(&term, "ole ", MAX_MATCHES).0.is_empty());
    }

    #[test]
    fn follows_a_match_when_a_full_history_moves() {
        let mut term = terminal(20, 5, &numbered(0..400));
        assert_eq!(term.history_size(), 200);
        let older = found(&term, "x");
        let index = older
            .matches
            .iter()
            .position(|matched| row_text(&term, matched.start.line) == "line 300 x")
            .unwrap();
        print(&mut term, &numbered(400..450));
        let newer = found(&term, "x");
        assert_eq!(newer.gone_since(&older), 50);
        let now = newer.follow(&older, index).unwrap();
        assert_ne!(now, index);
        assert_eq!(row_text(&term, newer.matches[now].start.line), "line 300 x");
        // One that is gone: the oldest there is.
        assert_eq!(newer.follow(&older, 0), Some(0));
        // Everything is gone: as far from the end as before.
        print(&mut term, &numbered(450..900));
        let last = found(&term, "x");
        let from_the_end = older.matches.len() - 1 - index;
        assert_eq!(
            last.follow(&older, index),
            Some(last.matches.len() - 1 - from_the_end)
        );
    }

    #[test]
    fn follows_a_match_in_a_growing_history_and_through_a_resize() {
        let mut term = terminal(20, 5, &numbered(0..50));
        let older = found(&term, "x");
        print(&mut term, &numbered(50..80));
        let newer = found(&term, "x");
        assert_eq!(newer.gone_since(&older), 0);
        assert_eq!(newer.follow(&older, 20), Some(20));
        term.resize(TermSize::new(7, 5));
        let narrow = found(&term, "x");
        assert_eq!(narrow.matches.len(), newer.matches.len());
        assert_eq!(narrow.follow(&newer, 20), Some(20));
        // Cleared.
        term.grid_mut().clear_history();
        let cleared = found(&term, "x");
        assert!(cleared.follow(&narrow, 20).unwrap() < cleared.matches.len());
        assert_eq!(found(&term, "nothing").follow(&narrow, 20), None);
    }

    #[test]
    fn marks_what_is_on_the_screen_now() {
        let mut term = terminal(20, 5, &numbered(0..400));
        let result = found(&term, "x");
        let index = result.matches.len() - 30;
        let spot = result.spot(index).unwrap();
        spot.reveal(&mut term);
        let text = row_text(&term, result.matches[index].start.line);
        // The full history moves under the search; the view stays at the text.
        print(&mut term, &numbered(400..420));
        let (matches, current) = on_screen(&term, "x", Some(spot));
        assert_eq!(matches.len(), 5);
        let current = matches[current.unwrap()];
        assert_eq!(row_text(&term, current.start.line), text);
        assert!(on_screen(&term, "", Some(spot)).0.is_empty());
    }

    #[test]
    fn a_match_that_starts_above_the_screen_is_marked() {
        let mut term = terminal(10, 3, "start_of_a_very_long_line_that_wraps\r\n");
        assert_eq!(term.history_size(), 2);
        let (matches, _) = on_screen(&term, "wraps", None);
        assert_eq!(matches.len(), 1);
        let (matches, _) = on_screen(&term, "very_long_line", None);
        assert_eq!(matches.len(), 1);
        assert!(matches[0].start.line < Line(0));
        term.scroll_display(Scroll::Top);
        assert_eq!(on_screen(&term, "start", None).0.len(), 1);
    }

    #[test]
    fn a_cancelled_search_has_no_result() {
        let term = terminal(20, 5, "hello");
        let cancelled = AtomicBool::new(true);
        assert!(Found::search(&Snapshot::new(&term), "hello", &cancelled).is_none());
    }
}
