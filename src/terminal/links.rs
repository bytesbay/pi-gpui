//! Web addresses in a terminal: those a program marked as links (OSC 8) and
//! those that are just text, also when they wrap onto the next line.

use std::ops::Range;
use std::sync::LazyLock;

use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::Flags;
use regex::Regex;

/// How many wrapped lines an address is looked for in, up and down.
const MAX_WRAPPED: i32 = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub address: String,
    pub start: Point,
    /// The last cell of it.
    pub end: Point,
}

impl Link {
    pub fn contains(&self, point: Point) -> bool {
        self.start <= point && point <= self.end
    }
}

/// The link at a cell of the terminal.
pub fn at<T>(term: &Term<T>, point: Point) -> Option<Link> {
    let grid = term.grid();
    let last = term.last_column();
    if let Some(marked) = grid[point].hyperlink() {
        let same = |column: usize| {
            grid[Point::new(point.line, Column(column))]
                .hyperlink()
                .as_ref()
                == Some(&marked)
        };
        let start = (0..point.column.0).rev().take_while(|column| same(*column));
        let end = (point.column.0 + 1..=last.0).take_while(|column| same(*column));
        return is_web_address(marked.uri()).then(|| Link {
            address: marked.uri().to_string(),
            start: Point::new(point.line, Column(start.last().unwrap_or(point.column.0))),
            end: Point::new(point.line, Column(end.last().unwrap_or(point.column.0))),
        });
    }

    let wraps = |line: Line| grid[line][last].flags.contains(Flags::WRAPLINE);
    let mut first_line = point.line;
    while first_line > term.topmost_line()
        && first_line > point.line - MAX_WRAPPED as usize
        && wraps(first_line - 1usize)
    {
        first_line -= 1usize;
    }
    let mut text = String::new();
    // Where each byte of the text is on the screen.
    let mut places = Vec::new();
    let mut line = first_line;
    loop {
        for column in 0..=last.0 {
            let cell = &grid[line][Column(column)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            text.push(cell.c);
            places.resize(text.len(), Point::new(line, Column(column)));
        }
        if !wraps(line)
            || line >= term.bottommost_line()
            || line >= point.line + MAX_WRAPPED as usize
        {
            break;
        }
        line += 1usize;
    }
    addresses(&text).into_iter().find_map(|range| {
        let link = Link {
            address: text[range.clone()].to_string(),
            start: places[range.start],
            end: places[range.end - 1],
        };
        link.contains(point).then_some(link)
    })
}

/// What a click may open. A program can put any address behind a link, so
/// nothing that starts an app or opens a file.
fn is_web_address(address: &str) -> bool {
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| address.starts_with(scheme))
}

fn addresses(text: &str) -> Vec<Range<usize>> {
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:https?://|mailto:)[^\s<>"'`{}|\\^\x00-\x1f]+"#).expect("a valid pattern")
    });
    ADDRESS
        .find_iter(text)
        .map(|found| {
            // The end of a sentence, or a bracket around the address, is not
            // part of it.
            let mut address = found.as_str();
            while let Some(last) = address.chars().last() {
                let cut = match last {
                    '.' | ',' | ';' | ':' | '!' | '?' => true,
                    ')' => address.matches(')').count() > address.matches('(').count(),
                    ']' => address.matches(']').count() > address.matches('[').count(),
                    _ => false,
                };
                if !cut {
                    break;
                }
                address = &address[..address.len() - last.len_utf8()];
            }
            found.start()..found.start() + address.len()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::{Config, test::TermSize};
    use alacritty_terminal::vte::ansi::Processor;

    use super::*;

    fn terminal(columns: usize, output: &str) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &TermSize::new(columns, 5), VoidListener);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut term, output.as_bytes());
        term
    }

    fn address(term: &Term<VoidListener>, line: i32, column: usize) -> Option<String> {
        at(term, Point::new(Line(line), Column(column))).map(|link| link.address)
    }

    #[test]
    fn finds_addresses_without_the_text_around_them() {
        let found = |text: &str| {
            let ranges = addresses(text);
            ranges
                .into_iter()
                .map(|range| text[range].to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found("see https://pi.dev/docs. or (http://localhost:3000/a_(b))"),
            ["https://pi.dev/docs", "http://localhost:3000/a_(b)"]
        );
        assert!(found("http:/broken file:///etc/passwd").is_empty());
    }

    #[test]
    fn an_address_wraps() {
        let term = terminal(20, "go https://example.com/a/long/path now");
        let whole = Some("https://example.com/a/long/path".to_string());
        assert_eq!(address(&term, 0, 5), whole);
        assert_eq!(address(&term, 1, 3), whole);
        assert_eq!(address(&term, 0, 0), None);
        assert_eq!(address(&term, 1, 16), None);
    }

    #[test]
    fn a_marked_link_opens_only_web_addresses() {
        let term = terminal(
            40,
            "\x1b]8;;https://pi.dev\x1b\\docs\x1b]8;;\x1b\\ \x1b]8;;file:///etc/hosts\x1b\\bad\x1b]8;;\x1b\\",
        );
        assert_eq!(address(&term, 0, 2).as_deref(), Some("https://pi.dev"));
        assert_eq!(address(&term, 0, 6), None);
    }
}
