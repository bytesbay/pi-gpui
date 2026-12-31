//! Find in the terminal (`⌘F` on macOS, `Ctrl+Shift+F` on Linux and Windows):
//! searches the screen and its scrollback, also across wrapped lines.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions as _, Scroll};
use alacritty_terminal::index::{Column, Line, Point as Cell};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Flags;

use crate::selectable::find_matches;

/// Cap matches so a one-letter query over a full history stays responsive.
pub const MAX_MATCHES: usize = 10_000;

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

/// Finds case-insensitive matches of `query` across the terminal's scrollback
/// and visible screen. Returns matches sorted top-to-bottom and whether the
/// result was capped at `max_matches` (keeping the newest matches nearest the
/// prompt).
pub fn search<T>(term: &Term<T>, query: &str, max_matches: usize) -> (Vec<Match>, bool) {
    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() || max_matches == 0 {
        return (Vec::new(), false);
    }

    let grid = term.grid();
    let last_col = term.last_column();
    let top = term.topmost_line().0;
    let bottom = term.bottommost_line().0;

    let mut matches = Vec::new();
    let mut truncated = false;
    let mut text = String::new();
    let mut cells: Vec<(Cell, Cell)> = Vec::new();

    // Scan logical lines from newest to oldest so truncation drops ancient
    // scrollback rather than matches on or near the current screen.
    let mut end_line = bottom;
    while end_line >= top {
        let mut start_line = end_line;
        while start_line > top
            && grid[Line(start_line - 1)][last_col]
                .flags
                .contains(Flags::WRAPLINE)
        {
            start_line -= 1;
        }

        text.clear();
        cells.clear();
        for line_idx in start_line..=end_line {
            let line = Line(line_idx);
            let wraps = line_idx < end_line;
            let mut col_limit = last_col.0 + 1;
            if !wraps {
                // Ignore unused padding cells at the end of a logical line so
                // queries containing spaces do not match empty right margins.
                while col_limit > 0 {
                    let cell = &grid[line][Column(col_limit - 1)];
                    if cell.c == ' '
                        && cell.zerowidth().is_none()
                        && !cell.flags.intersects(
                            Flags::WIDE_CHAR
                                | Flags::WIDE_CHAR_SPACER
                                | Flags::LEADING_WIDE_CHAR_SPACER,
                        )
                    {
                        col_limit -= 1;
                    } else {
                        break;
                    }
                }
            }
            for col in 0..col_limit {
                let cell = &grid[line][Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let character = if cell.c.is_control() { ' ' } else { cell.c };
                let start_cell = Cell::new(line, Column(col));
                let end_col = if cell.flags.contains(Flags::WIDE_CHAR) && col < last_col.0 {
                    col + 1
                } else {
                    col
                };
                let end_cell = Cell::new(line, Column(end_col));
                text.push(character);
                if let Some(extra) = cell.zerowidth() {
                    text.extend(extra.iter().copied());
                }
                cells.resize(text.len(), (start_cell, end_cell));
            }
        }

        if !text.is_empty() {
            let line_matches = find_matches(&text, &needle);
            for range in line_matches.into_iter().rev() {
                if matches.len() >= max_matches {
                    truncated = true;
                    break;
                }
                let start = cells[range.start].0;
                let end = cells[range.end - 1].1;
                matches.push(Match { start, end });
            }
            if truncated {
                break;
            }
        }

        end_line = start_line - 1;
    }

    matches.reverse();
    (matches, truncated)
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

/// Scrolls the terminal so `matched` is comfortably in view, clear of the
/// floating find bar at the top when history allows.
pub fn scroll_to_match<T: EventListener>(term: &mut Term<T>, matched: Match) {
    let screen_lines = term.screen_lines() as i32;
    let history = term.history_size() as i32;
    let current_offset = term.grid().display_offset() as i32;
    let start_row = matched.start.line.0 + current_offset;
    let end_row = matched.end.line.0 + current_offset;
    let top_margin = if screen_lines > 4 { 2 } else { 0 };
    let bottom_margin = if screen_lines > 4 { 1 } else { 0 };
    if start_row >= top_margin && end_row < screen_lines - bottom_margin {
        return;
    }
    let target_row = (screen_lines / 3).max(top_margin);
    let wanted_offset = (target_row - matched.start.line.0).clamp(0, history);
    if wanted_offset != current_offset {
        term.scroll_display(Scroll::Delta(wanted_offset - current_offset));
    }
}

/// Returns the subslice of sorted `matches` that overlap `top..=bottom` along
/// with its starting index in `matches`.
pub fn visible_matches(matches: &[Match], top: Line, bottom: Line) -> (usize, &[Match]) {
    let first = matches.partition_point(|matched| matched.end.line < top);
    let rest = &matches[first..];
    let count = rest.partition_point(|matched| matched.start.line <= bottom);
    (first, &rest[..count])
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
        let (matches, _) = search(&term, "row 05", MAX_MATCHES);
        assert_eq!(matches.len(), 1);
        let old = matches[0];
        assert!(old.start.line < Line(0));

        scroll_to_match(&mut term, old);
        let offset = term.grid().display_offset() as i32;
        let row_on_screen = old.start.line.0 + offset;
        assert!((2..9).contains(&row_on_screen));

        // Calling again when already comfortably visible does not move scroll.
        scroll_to_match(&mut term, old);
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
}
