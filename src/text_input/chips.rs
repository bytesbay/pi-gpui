//! The tags in a message, in the field and sent: a file, a folder, an image, a skill, a
//! command or another session, drawn as an icon and a name in one shape for all of them.
//!
//! The text itself stays what pi gets (`/skill:commit`, `@src/main.rs`,
//! `[photo.png]`). Only what is drawn differs, so offsets are mapped between
//! the two, as for the tabs of the editor.

use std::ops::Range;
use std::rc::Rc;

use gpui::{App, Bounds, Hsla, PaintQuad, Pixels, SharedString, TextRun, Window, point, px, size};

use super::TextLayout;
use crate::quote::{QuotedLine, Quotes};
use crate::ui::{ActiveTheme as _, IconName, ThemeColors, ui_px};

/// Room for the icon before the name: spaces, so it grows with the text.
const ICON_SPACE: &str = "\u{2009}\u{2003}";
/// Air between the name and the edge of the tag.
const END_SPACE: &str = "\u{2009}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChipKind {
    File,
    Folder,
    Image,
    Skill,
    Command,
    Session,
}

impl ChipKind {
    pub(crate) fn icon(self) -> IconName {
        match self {
            Self::File => IconName::File,
            Self::Folder => IconName::Folder,
            Self::Image => IconName::Image,
            Self::Skill => IconName::Sparkle,
            Self::Command => IconName::Slash,
            Self::Session => IconName::Message,
        }
    }

    pub(crate) fn color(self, colors: &ThemeColors) -> Hsla {
        let chips = colors.chips();
        match self {
            Self::File | Self::Folder => chips.file,
            Self::Image => chips.image,
            Self::Skill => chips.skill,
            Self::Command => chips.command,
            Self::Session => chips.session,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chip {
    pub kind: ChipKind,
    /// The whole token in the text.
    pub range: Range<usize>,
    /// The part of it that is shown.
    pub name: Range<usize>,
    /// The attachment it stands for, if it does.
    pub attachment: Option<usize>,
}

impl Chip {
    /// `[photo.png]`.
    pub(crate) fn attachment(range: Range<usize>, index: usize, is_image: bool) -> Self {
        Self {
            kind: if is_image {
                ChipKind::Image
            } else {
                ChipKind::File
            },
            name: range.start + 1..range.end - 1,
            range,
            attachment: Some(index),
        }
    }

    /// `& PR monitor`, in brackets in the field, where it is an attachment.
    pub(crate) fn session(range: Range<usize>, attachment: Option<usize>) -> Self {
        let bracket = usize::from(attachment.is_some());
        let sign = crate::session_refs::token("").len();
        Self {
            kind: ChipKind::Session,
            name: range.start + bracket + sign..range.end - bracket,
            range,
            attachment,
        }
    }

    /// `@src/main.rs` or `@"with spaces.md"`. `None` for what is no path, like
    /// `@Override`, unless it was picked from the list of files.
    pub(crate) fn mention(text: &str, range: Range<usize>, was_picked: bool) -> Option<Self> {
        let token = &text[range.clone()];
        let path = crate::chat::mention::parse_mention_path(token);
        if path.is_empty() || !(was_picked || path.contains(['/', '.'])) {
            return None;
        }
        let start = range.start + if token.starts_with("@\"") { 2 } else { 1 };
        Some(Self {
            kind: if path.ends_with('/') {
                ChipKind::Folder
            } else {
                ChipKind::File
            },
            name: start..start + path.len(),
            range,
            attachment: None,
        })
    }

    /// `/skill:commit` or `/compact`.
    pub(crate) fn command(range: Range<usize>, is_skill: bool) -> Self {
        let prefix = if is_skill { "/skill:" } else { "/" };
        Self {
            kind: if is_skill {
                ChipKind::Skill
            } else {
                ChipKind::Command
            },
            name: range.start + prefix.len()..range.end,
            range,
            attachment: None,
        }
    }

    /// The tags of a sent message: files, attachments at `attached`, other
    /// `sessions`, and the `skills` it loaded, where it names them.
    pub(crate) fn in_message(
        text: &str,
        attached: &[Range<usize>],
        sessions: &[Range<usize>],
        skills: &[&str],
    ) -> Chips {
        let is_image = |name: &str| {
            name == "Image" || crate::attachments::is_image(std::path::Path::new(name))
        };
        let mut chips: Vec<Self> = attached
            .iter()
            .map(|range| {
                let name = &text[range.start + 1..range.end - 1];
                Self::attachment(range.clone(), 0, is_image(name))
            })
            .collect();
        chips.extend(sessions.iter().map(|at| Self::session(at.clone(), None)));
        let mentions = crate::chat::mention::find_mentions(text);
        chips.extend(
            mentions
                .into_iter()
                .filter_map(|range| Self::mention(text, range, false)),
        );
        for skill in skills {
            let command = format!("/skill:{skill}");
            chips.extend(text.match_indices(&command).filter_map(|(start, _)| {
                let range = start..start + command.len();
                let is_edge = |next: Option<char>| {
                    next.is_none_or(|next| !next.is_alphanumeric() && !"-_/".contains(next))
                };
                (is_edge(text[..start].chars().next_back())
                    && is_edge(text[range.end..].chars().next()))
                .then(|| Self::command(range, true))
            }));
        }
        Chips::new(chips)
    }

    /// What is drawn for it.
    pub(crate) fn shown_text(&self, text: &str) -> String {
        format!("{ICON_SPACE}{}{END_SPACE}", &text[self.name.clone()])
    }

    fn shown_len(&self) -> usize {
        ICON_SPACE.len() + self.name.len() + END_SPACE.len()
    }
}

/// The tags of a text, sorted, none over another.
#[derive(Clone, Debug, Default)]
pub(crate) struct Chips(pub Vec<Chip>);

impl Chips {
    pub(crate) fn new(mut chips: Vec<Chip>) -> Self {
        chips.sort_by_key(|chip| chip.range.start);
        let mut end = 0;
        chips.retain(|chip| {
            let is_free = chip.range.start >= end;
            if is_free {
                end = chip.range.end;
            }
            is_free
        });
        Self(chips)
    }

    /// Text offset → offset in what is drawn.
    pub(crate) fn shown(&self, offset: usize) -> usize {
        // Where the drawn text is relative to the real one so far.
        let mut shift = 0isize;
        for chip in &self.0 {
            if offset <= chip.range.start {
                break;
            }
            let start = chip.range.start.saturating_add_signed(shift);
            if offset < chip.range.end {
                if offset < chip.name.start {
                    return start;
                }
                let inside = (offset - chip.name.start).min(chip.name.len());
                return start + ICON_SPACE.len() + inside;
            }
            shift += chip.shown_len() as isize - chip.range.len() as isize;
        }
        offset.saturating_add_signed(shift)
    }

    /// Offset in what is drawn → text offset.
    pub(crate) fn real(&self, shown: usize) -> usize {
        let mut shift = 0isize;
        for chip in &self.0 {
            let start = chip.range.start.saturating_add_signed(shift);
            if shown <= start {
                break;
            }
            if shown < start + chip.shown_len() {
                let name = start + ICON_SPACE.len();
                if shown < name {
                    return chip.range.start;
                }
                if shown >= name + chip.name.len() {
                    return chip.range.end;
                }
                return chip.name.start + (shown - name);
            }
            shift += chip.shown_len() as isize - chip.range.len() as isize;
        }
        shown.saturating_add_signed(-shift)
    }

    /// The quotes of the text where they are in what is drawn. No tag covers
    /// a marker.
    pub(crate) fn shown_quotes(&self, quotes: &Rc<Quotes>) -> Rc<Quotes> {
        if self.0.is_empty() || quotes.lines.is_empty() {
            return quotes.clone();
        }
        let shown = |range: &Range<usize>| self.shown(range.start)..self.shown(range.end);
        let lines = quotes.lines.iter().map(|line| QuotedLine {
            marker: shown(&line.marker),
            depth: line.depth,
        });
        Rc::new(Quotes {
            ranges: quotes.ranges.iter().map(shown).collect(),
            lines: lines.collect(),
        })
    }

    /// Where the drawn tag starts, where its name does, and where it ends.
    pub(crate) fn shown_places(&self, chip: &Chip) -> [usize; 3] {
        let start = self.shown(chip.range.start);
        [start, start + ICON_SPACE.len(), start + chip.shown_len()]
    }
}

/// `text` with its tags as they are drawn, and `runs` to match.
pub(crate) fn draw(
    text: &str,
    runs: &[TextRun],
    chips: &Chips,
    colors: &ThemeColors,
) -> (SharedString, Vec<TextRun>) {
    let mut shown = String::with_capacity(text.len());
    let mut drawn = Vec::with_capacity(runs.len() + chips.0.len() * 2);
    // The part of each run that is in `range`.
    let parts = |range: Range<usize>| {
        let mut start = 0;
        runs.iter().filter_map(move |run| {
            let part = start.max(range.start)..(start + run.len).min(range.end);
            start += run.len;
            (part.start < part.end).then_some((part, run))
        })
    };
    let mut position = 0;
    let end = text.len()..text.len();
    let tags = chips.0.iter().map(|chip| (chip.range.clone(), Some(chip)));
    for (range, chip) in tags.chain([(end, None)]) {
        for (part, run) in parts(position..range.start) {
            drawn.push(TextRun {
                len: part.len(),
                ..run.clone()
            });
            shown.push_str(&text[part]);
        }
        position = range.end;
        let Some((chip, (_, run))) = chip.zip(parts(range).next()) else {
            continue;
        };
        let name = chip.shown_text(text);
        drawn.push(TextRun {
            len: name.len(),
            font: run.font.clone(),
            color: chip.kind.color(colors),
            background_color: None,
            underline: None,
            strikethrough: None,
        });
        shown.push_str(&name);
    }
    (shown.into(), drawn)
}

/// A tag on screen: its background, on every row it is on, and its icon.
pub(crate) struct PaintedChip {
    pub pills: Vec<PaintQuad>,
    icon: Option<(Bounds<Pixels>, IconName)>,
    color: Hsla,
    pub attachment: Option<usize>,
}

impl PaintedChip {
    /// The tags of `layout` in `bounds`, those of the rows in `shown`.
    pub(crate) fn all(
        layout: &TextLayout,
        bounds: Bounds<Pixels>,
        shown: &Range<Pixels>,
        cx: &App,
    ) -> Vec<Self> {
        let colors = &cx.theme().colors;
        let line_height = layout.line_height;
        let chips = layout.chips.0.iter();
        chips
            .map(|chip| {
                let color = chip.kind.color(colors);
                let [start, name, end] = layout.chip_places(chip);
                let mut pills = Vec::new();
                let mut row_top = start.y;
                while row_top <= end.y {
                    let left = if row_top == start.y {
                        start.x
                    } else {
                        layout.row_left(row_top)
                    };
                    let right = if row_top == end.y {
                        end.x
                    } else {
                        layout.row_end(row_top)
                    };
                    // Less than a letter is only the air at the end.
                    if right - left > line_height / 4. && shown.contains(&row_top) {
                        let pill = Bounds::from_corners(
                            bounds.origin + point(left - px(1.), row_top + px(1.)),
                            bounds.origin + point(right + px(1.), row_top + line_height - px(1.)),
                        );
                        pills.push(gpui::quad(
                            pill,
                            px(4.),
                            color.opacity(0.12),
                            px(1.),
                            color.opacity(0.3),
                            gpui::BorderStyle::Solid,
                        ));
                    }
                    row_top = layout.next_row(row_top);
                }
                let icon = shown.contains(&start.y).then(|| {
                    let side = ui_px(12., cx);
                    let gap = ((name.x - start.x - side) / 2.).max(px(0.));
                    let place = point(start.x + gap, start.y + (line_height - side) / 2.);
                    let bounds = Bounds::new(bounds.origin + place, size(side, side));
                    (bounds, chip.kind.icon())
                });
                Self {
                    pills,
                    icon,
                    color,
                    attachment: chip.attachment,
                }
            })
            .collect()
    }

    pub(crate) fn paint_icon(&self, window: &mut Window, cx: &App) {
        let Some((bounds, icon)) = self.icon else {
            return;
        };
        let transformation = gpui::TransformationMatrix::default();
        if let Err(error) =
            window.paint_svg(bounds, icon.path().into(), transformation, self.color, cx)
        {
            eprintln!("pi-gpui: failed to paint the icon of a tag: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "run /skill:commit on @\"a b.rs\" ok";

    fn chips() -> Chips {
        Chips(vec![
            Chip::command(4..17, true),
            Chip::mention(TEXT, 21..30, false).unwrap(),
        ])
    }

    fn drawn(text: &str, chips: &Chips) -> String {
        let mut out = String::new();
        let mut position = 0;
        for chip in &chips.0 {
            out += &text[position..chip.range.start];
            out += &chip.shown_text(text);
            position = chip.range.end;
        }
        out + &text[position..]
    }

    #[test]
    fn the_runs_cover_what_is_drawn() {
        let run = |len| TextRun {
            len,
            font: gpui::font("Any"),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let colors = crate::ui::Theme::ayu(true).colors;
        // The first run ends in the middle of a tag.
        let runs = [run(10), run(TEXT.len() - 10)];
        let (shown, runs) = draw(TEXT, &runs, &chips(), &colors);
        assert_eq!(shown.as_ref(), drawn(TEXT, &chips()));
        let lengths: Vec<usize> = runs.iter().map(|run| run.len).collect();
        assert_eq!(lengths, [4, 15, 4, 15, 3]);
    }

    #[test]
    fn a_quote_after_a_tag_moves_with_the_text() {
        let text = "see /skill:commit\n> in @a/b.rs\n> end";
        let chips = Chip::in_message(text, &[], &[], &["commit"]);
        let quotes = chips.shown_quotes(&Rc::new(Quotes::of(text)));
        let drawn = drawn(text, &chips);
        assert_eq!(chips.0.len(), 2);
        assert_eq!(quotes.lines.len(), 2);
        for line in &quotes.lines {
            assert_eq!(&drawn[line.marker.clone()], "> ");
            assert!(drawn[..line.marker.start].ends_with('\n'));
        }
    }

    #[test]
    fn a_tag_shows_only_the_name() {
        let shown = drawn(TEXT, &chips())
            .replace(ICON_SPACE, "|")
            .replace(END_SPACE, "|");
        assert_eq!(shown, "run |commit| on |a b.rs| ok");
    }

    #[test]
    fn offsets_outside_and_in_the_name_map_both_ways() {
        let (chips, drawn) = (chips(), drawn(TEXT, &chips()));
        for (offset, character) in TEXT.char_indices() {
            let chip = chips.0.iter().find(|chip| chip.range.contains(&offset));
            let hidden = chip.is_some_and(|chip| !chip.name.contains(&offset));
            if hidden {
                continue;
            }
            let shown = chips.shown(offset);
            assert!(drawn[shown..].starts_with(character), "{offset}");
            assert_eq!(chips.real(shown), offset);
        }
        assert_eq!(chips.shown(TEXT.len()), drawn.len());
        assert_eq!(chips.real(drawn.len()), TEXT.len());
    }

    #[test]
    fn every_drawn_offset_is_a_place_in_the_text() {
        let (chips, drawn) = (chips(), drawn(TEXT, &chips()));
        let mut last = 0;
        for (shown, _) in drawn.char_indices() {
            let real = chips.real(shown);
            assert!(TEXT.is_char_boundary(real) && real >= last, "{shown}");
            last = real;
        }
    }

    #[test]
    fn the_edges_of_a_tag_are_the_edges_of_its_token() {
        let chips = chips();
        let [start, name, end] = chips.shown_places(&chips.0[0]);
        assert_eq!(chips.real(start), 4);
        assert_eq!(chips.real(name), 11);
        assert_eq!(chips.real(end), 17);
        assert_eq!(chips.shown(17), end);
    }

    #[test]
    fn a_sent_message_has_the_same_tags() {
        let text = "[Image] /skill:commit, not /skill:commit-all, @a/b.rs [x] &\u{a0}ask @c/d.rs";
        let attached = 0.."[Image]".len();
        let session = text.find('&').unwrap()..text.len();
        let one = std::slice::from_ref;
        let kinds: Vec<_> = Chip::in_message(text, one(&attached), one(&session), &["commit"])
            .0
            .into_iter()
            .map(|chip| (chip.kind, &text[chip.name]))
            .collect();
        assert_eq!(
            kinds,
            [
                (ChipKind::Image, "Image"),
                (ChipKind::Skill, "commit"),
                (ChipKind::File, "a/b.rs"),
                (ChipKind::Session, "ask @c/d.rs")
            ]
        );
    }

    #[test]
    fn a_session_in_the_field_shows_its_title() {
        let text = "ask [&\u{a0}PR monitor] now";
        let chip = Chip::session(4..text.len() - 4, Some(0));
        assert_eq!(&text[chip.name.clone()], "PR monitor");
        assert!(drawn(text, &Chips(vec![chip])).contains("PR monitor"));
    }

    #[test]
    fn only_paths_are_files() {
        let mention = |token: &str| Chip::mention(token, 0..token.len(), false);
        assert_eq!(mention("@src/main.rs").unwrap().kind, ChipKind::File);
        assert_eq!(mention("@src/").unwrap().kind, ChipKind::Folder);
        assert_eq!(mention("@README.md").unwrap().name, 1..10);
        assert!(mention("@Override").is_none());
        assert!(Chip::mention("@Makefile", 0..9, true).is_some());
    }
}
