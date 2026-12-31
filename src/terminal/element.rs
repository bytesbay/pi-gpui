//! Draws the screen of a terminal: a grid of cells of one size.
//!
//! Neighbouring cells that look the same are shaped as one piece of text with
//! every glyph moved to its cell, and backgrounds are joined into stripes, so
//! a full screen is some hundred pieces instead of ten thousand.

use alacritty_terminal::grid::Dimensions as _;
use alacritty_terminal::index::{Line, Point as Cell};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, ElementInputHandler, Entity, Font,
    FontFeatures, FontStyle, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    IntoElement, LayoutId, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    ScrollWheelEvent, ShapedLine, SharedString, StrikethroughStyle, Style, TextRun, UnderlineStyle,
    Window, fill, font, point, px, relative, size,
};

use super::{ScreenSize, TerminalView, find};
use crate::settings::Settings;
use crate::ui::{ActiveTheme as _, ThemeColors};

/// Around the screen.
const PADDING: f32 = 8.;
const MIN_COLUMNS: usize = 2;

pub struct TerminalElement {
    view: Entity<TerminalView>,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalView>) -> Self {
        Self { view }
    }
}

pub struct Frame {
    hitbox: Hitbox,
    /// Behind the text, in the order they are painted.
    fills: Vec<(Bounds<Pixels>, Hsla)>,
    /// Outlines for the active find match, painted behind the text.
    match_outlines: Vec<gpui::PaintQuad>,
    texts: Vec<(Point<Pixels>, ShapedLine)>,
    /// Over the text: a bar, an underline or an outline.
    cursor: Option<gpui::PaintQuad>,
    /// Text of an input method, over everything.
    composing: Option<(Bounds<Pixels>, ShapedLine)>,
    line_height: Pixels,
    over_link: bool,
}

/// How a cell looks, apart from its background.
#[derive(Clone, PartialEq)]
struct Look {
    color: Hsla,
    bold: bool,
    italic: bool,
    underline: Option<UnderlineStyle>,
    strikethrough: bool,
}

/// Cells of one line that look the same.
struct Piece {
    line: usize,
    column: usize,
    /// How many cells it has so far.
    cells: usize,
    text: String,
    look: Look,
    /// One glyph per cell; not for wide and combined characters.
    in_cells: bool,
}

/// A color by its number: the sixteen of the theme, a cube of 6 x 6 x 6, a
/// ramp of grays, and the ones the emulator counts after them.
pub fn indexed_color(index: usize, colors: &ThemeColors) -> Hsla {
    let from = |r: u8, g: u8, b: u8| to_hsla(Rgb { r, g, b });
    match index {
        0..16 => colors.terminal_ansi[index],
        16..232 => {
            let level = |step: usize| if step == 0 { 0 } else { 55 + step as u8 * 40 };
            let index = index - 16;
            from(level(index / 36), level(index / 6 % 6), level(index % 6))
        }
        232..256 => {
            let gray = 8 + (index - 232) as u8 * 10;
            from(gray, gray, gray)
        }
        _ if index == NamedColor::Background as usize => colors.editor_background,
        _ if index == NamedColor::Cursor as usize => colors.text_accent,
        _ if index == NamedColor::DimForeground as usize => dim(colors.text),
        _ if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&index) => {
            dim(colors.terminal_ansi[index - NamedColor::DimBlack as usize])
        }
        _ => colors.text,
    }
}

fn dim(color: Hsla) -> Hsla {
    color.opacity(0.66)
}

fn to_hsla(color: Rgb) -> Hsla {
    gpui::Rgba {
        r: f32::from(color.r) / 255.,
        g: f32::from(color.g) / 255.,
        b: f32::from(color.b) / 255.,
        a: 1.,
    }
    .into()
}

/// A color as the program means it; it may have changed the palette.
fn resolve(color: Color, changed: &Colors, colors: &ThemeColors) -> Hsla {
    let index = match color {
        Color::Spec(color) => return to_hsla(color),
        Color::Named(name) => name as usize,
        Color::Indexed(index) => usize::from(index),
    };
    changed[index].map_or_else(|| indexed_color(index, colors), to_hsla)
}

fn screen_font(settings: &Settings, bold: bool, italic: bool) -> Font {
    Font {
        // A ligature would join characters of several cells.
        features: FontFeatures::disable_ligatures(),
        weight: if bold {
            FontWeight::BOLD
        } else {
            FontWeight::NORMAL
        },
        style: if italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
        ..font(settings.buffer_font_family.clone())
    }
}

impl IntoElement for TerminalElement {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Frame;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Frame {
        let settings = Settings::get(cx).clone();
        let colors = cx.theme().colors.clone();
        let font_size = px(settings.buffer_font_size);
        let text_system = window.text_system().clone();
        let font_id = text_system.resolve_font(&screen_font(&settings, false, false));
        let cell = size(
            text_system
                .em_advance(font_id, font_size)
                .unwrap_or(font_size * 0.6),
            // The font's own height, whole: lines of box characters meet.
            (text_system.ascent(font_id, font_size)
                + text_system.descent(font_id, font_size).abs())
            .round()
            .max(px(1.)),
        );
        let origin = point(
            (bounds.left() + px(PADDING)).floor(),
            (bounds.top() + px(PADDING / 2.)).floor(),
        );
        let fits = |room: Pixels, one: Pixels| (room / one).floor().max(0.) as usize;
        let screen = ScreenSize {
            columns: fits(bounds.size.width - px(PADDING * 2.), cell.width).max(MIN_COLUMNS),
            lines: fits(bounds.size.height - px(PADDING), cell.height).max(1),
            cell,
        };
        let focus = self.view.read(cx).focus_handle.clone();
        let has_keys = focus.is_focused(window);
        let is_active = window.is_window_active();
        self.view.update(cx, |view, cx| {
            view.set_layout(origin, screen, cx);
            view.report_focus(has_keys && is_active, cx);
        });

        // A stripe of cells. Its edges are whole pixels, so stripes next to
        // each other leave no gap.
        let stripe = |line: usize, from: usize, to: usize| {
            let left = (cell.width * from as f32).floor();
            let right = (cell.width * to as f32).floor();
            Bounds::new(
                origin + point(left, cell.height * line as f32),
                size(right - left, cell.height),
            )
        };
        let shape = |piece: Piece| {
            let look = piece.look;
            let run = TextRun {
                len: piece.text.len(),
                font: screen_font(&settings, look.bold, look.italic),
                color: look.color,
                background_color: None,
                underline: look.underline,
                strikethrough: look.strikethrough.then(|| StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(look.color),
                }),
            };
            let place = point(
                cell.width * piece.column as f32,
                cell.height * piece.line as f32,
            );
            let width = piece.in_cells.then_some(cell.width);
            (
                origin + place,
                text_system.shape_line(SharedString::from(piece.text), font_size, &[run], width),
            )
        };

        let view = self.view.read(cx);
        let hovered_link = view.hovered_link.clone();
        let composing = view.composing.clone();
        let (all_matches, current_match) = view.find_matches();
        let mut fills: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
        let mut found_fills: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
        let mut match_outlines: Vec<gpui::PaintQuad> = Vec::new();
        let mut selected: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
        let mut pieces: Vec<Piece> = Vec::new();
        let mut cursor = None;
        let cursor_place;
        {
            let term = view.term.lock();
            let content = term.renderable_content();
            let offset = content.display_offset as i32;
            let cursor_line = content.cursor.point.line.0 + offset;
            cursor_place = (cursor_line as usize, content.cursor.point.column.0);
            let cursor_shape = match content.cursor.shape {
                // A program hides its cursor; a shell that ended has none.
                CursorShape::Hidden => CursorShape::Hidden,
                _ if view.ended.is_some() || cursor_line >= term.screen_lines() as i32 => {
                    CursorShape::Hidden
                }
                _ if !has_keys => CursorShape::HollowBlock,
                shape => shape,
            };
            let cursor_color = resolve(Color::Named(NamedColor::Cursor), content.colors, &colors);
            // The stripe that grows: line, from, to, color.
            let mut stripe_now: Option<(usize, usize, usize, Hsla)> = None;
            let mut selection_now: Option<(usize, usize, usize)> = None;
            let selection_color = colors.text_accent.opacity(0.25);

            for item in content.display_iter {
                let Cell { line, column } = item.point;
                let (line, column) = ((line.0 + offset) as usize, column.0);
                let flags = item.cell.flags;
                let mut color = resolve(item.cell.fg, content.colors, &colors);
                let mut background = resolve(item.cell.bg, content.colors, &colors);
                let mut is_filled = item.cell.bg != Color::Named(NamedColor::Background);
                if flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut color, &mut background);
                    is_filled = true;
                }
                if flags.contains(Flags::DIM) {
                    color = dim(color);
                }
                let width = if flags.contains(Flags::WIDE_CHAR) {
                    2
                } else {
                    1
                };
                if item.point == content.cursor.point {
                    let bounds = stripe(line, column, column + width);
                    let (left, bottom) = (bounds.left(), bounds.bottom());
                    match cursor_shape {
                        CursorShape::Block => {
                            color = colors.editor_background;
                            background = cursor_color;
                            is_filled = true;
                        }
                        CursorShape::HollowBlock => {
                            cursor = Some(gpui::outline(
                                bounds,
                                cursor_color,
                                gpui::BorderStyle::Solid,
                            ));
                        }
                        CursorShape::Beam => {
                            let bar = Bounds::new(bounds.origin, size(px(2.), cell.height));
                            cursor = Some(fill(bar, cursor_color));
                        }
                        CursorShape::Underline => {
                            let bar = Bounds::new(
                                point(left, bottom - px(2.)),
                                size(bounds.size.width, px(2.)),
                            );
                            cursor = Some(fill(bar, cursor_color));
                        }
                        CursorShape::Hidden => {}
                    }
                }

                let fits_stripe = stripe_now.is_some_and(|(at, _, to, of)| {
                    is_filled && at == line && to == column && of == background
                });
                if fits_stripe {
                    if let Some(now) = &mut stripe_now {
                        now.2 += 1;
                    }
                } else {
                    if let Some((line, from, to, color)) = stripe_now.take() {
                        fills.push((stripe(line, from, to), color));
                    }
                    if is_filled {
                        stripe_now = Some((line, column, column + 1, background));
                    }
                }
                if content
                    .selection
                    .is_some_and(|selection| selection.contains(item.point))
                {
                    match &mut selection_now {
                        Some((at, _, to)) if *at == line && *to == column => *to += 1,
                        now => {
                            if let Some((line, from, to)) = now.take() {
                                selected.push((stripe(line, from, to), selection_color));
                            }
                            *now = Some((line, column, column + 1));
                        }
                    }
                }

                if flags.intersects(
                    Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::HIDDEN,
                ) {
                    continue;
                }
                let in_link = hovered_link
                    .as_ref()
                    .is_some_and(|link| link.contains(item.point));
                let underlined = in_link || flags.intersects(Flags::ALL_UNDERLINES);
                let look = Look {
                    color,
                    bold: flags.contains(Flags::BOLD),
                    italic: flags.contains(Flags::ITALIC),
                    underline: underlined.then(|| UnderlineStyle {
                        thickness: px(1.),
                        color: Some(
                            item.cell
                                .underline_color()
                                .map_or(color, |color| resolve(color, content.colors, &colors)),
                        ),
                        wavy: flags.contains(Flags::UNDERCURL),
                    }),
                    strikethrough: flags.contains(Flags::STRIKEOUT),
                };
                // The emulator keeps a tab as one in the first of its cells.
                let character = if item.cell.c.is_control() {
                    ' '
                } else {
                    item.cell.c
                };
                let is_blank = character == ' ' && !underlined && !look.strikethrough;
                let combined = item.cell.zerowidth();
                let in_cells = width == 1 && combined.is_none();
                if let Some(piece) = pieces.last_mut()
                    && in_cells
                    && piece.in_cells
                    && piece.line == line
                    && piece.column + piece.cells == column
                    // A space has no color of its own.
                    && (is_blank && piece.look.underline.is_none() && !piece.look.strikethrough
                        || piece.look == look)
                {
                    piece.text.push(character);
                    piece.cells += 1;
                } else if !is_blank {
                    let mut text = String::from(character);
                    text.extend(combined.into_iter().flatten());
                    pieces.push(Piece {
                        line,
                        column,
                        cells: width,
                        text,
                        look,
                        in_cells,
                    });
                }
            }
            if let Some((line, from, to, color)) = stripe_now {
                fills.push((stripe(line, from, to), color));
            }
            if let Some((line, from, to)) = selection_now {
                selected.push((stripe(line, from, to), selection_color));
            }
            if !all_matches.is_empty() {
                let top_visible = Line(-offset);
                let bottom_visible = Line(term.screen_lines() as i32 - 1 - offset);
                let columns = term.columns();
                let (first_idx, visible) =
                    find::visible_matches(all_matches, top_visible, bottom_visible);
                let warning = colors.warning;
                for (rel_idx, matched) in visible.iter().enumerate() {
                    let is_current = current_match == Some(first_idx + rel_idx);
                    let color = warning.opacity(if is_current { 0.6 } else { 0.25 });
                    let start_line = matched.start.line.max(top_visible);
                    let end_line = matched.end.line.min(bottom_visible);
                    for line_num in start_line.0..=end_line.0 {
                        let line = Line(line_num);
                        let from = if line == matched.start.line {
                            matched.start.column.0
                        } else {
                            0
                        };
                        let to = if line == matched.end.line {
                            (matched.end.column.0 + 1).min(columns)
                        } else {
                            columns
                        };
                        if from < to {
                            let rect = stripe((line_num + offset) as usize, from, to);
                            found_fills.push((rect, color));
                            if is_current {
                                match_outlines.push(gpui::outline(
                                    rect,
                                    warning,
                                    gpui::BorderStyle::Solid,
                                ));
                            }
                        }
                    }
                }
            }
        }
        fills.extend(found_fills);
        fills.extend(selected);

        let texts = pieces.into_iter().map(shape).collect();
        let composing = composing.map(|text| {
            let run = TextRun {
                len: text.len(),
                font: screen_font(&settings, false, false),
                color: colors.text,
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(colors.text),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line = text_system.shape_line(text.into(), font_size, &[run], None);
            let place = stripe(cursor_place.0, cursor_place.1, cursor_place.1 + 1).origin;
            (Bounds::new(place, size(line.width, cell.height)), line)
        });
        Frame {
            hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
            fills,
            match_outlines,
            texts,
            cursor,
            composing,
            line_height: cell.height,
            over_link: hovered_link.is_some(),
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        frame: &mut Frame,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.view.read(cx).focus_handle.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );
        window.set_cursor_style(
            if frame.over_link {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            },
            &frame.hitbox,
        );
        let line_height = frame.line_height;
        let background = cx.theme().colors.editor_background;
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            for (bounds, color) in frame.fills.drain(..) {
                window.paint_quad(fill(bounds, color));
            }
            for outline in frame.match_outlines.drain(..) {
                window.paint_quad(outline);
            }
            for (origin, line) in frame.texts.drain(..) {
                line.paint(origin, line_height, window, cx).ok();
            }
            if let Some(cursor) = frame.cursor.take() {
                window.paint_quad(cursor);
            }
            if let Some((bounds, line)) = frame.composing.take() {
                window.paint_quad(fill(bounds, background));
                line.paint(bounds.origin, line_height, window, cx).ok();
            }
        });

        window.on_mouse_event({
            let (view, hitbox) = (self.view.clone(), frame.hitbox.clone());
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    let focus = view.read(cx).focus_handle.clone();
                    window.focus(&focus);
                    view.update(cx, |view, cx| view.on_mouse_down(event, cx));
                }
            }
        });
        // Also outside: a selection goes on past the edge.
        window.on_mouse_event({
            let (view, hitbox) = (self.view.clone(), frame.hitbox.clone());
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let hovered = hitbox.is_hovered(window);
                    view.update(cx, |view, cx| view.on_mouse_move(event, hovered, cx));
                }
            }
        });
        window.on_mouse_event({
            let (view, hitbox) = (self.view.clone(), frame.hitbox.clone());
            move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let hovered = hitbox.is_hovered(window);
                    view.update(cx, |view, cx| view.on_mouse_up(event, hovered, cx));
                }
            }
        });
        window.on_mouse_event({
            let (view, hitbox) = (self.view.clone(), frame.hitbox.clone());
            move |event: &ScrollWheelEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    view.update(cx, |view, cx| view.on_scroll(event, cx));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_by_number() {
        let colors = crate::ui::Theme::ayu(true).colors;
        let rgb = |value: u32| Hsla::from(gpui::rgb(value));
        assert_eq!(indexed_color(1, &colors), colors.terminal_ansi[1]);
        assert_eq!(indexed_color(16, &colors), rgb(0x000000));
        assert_eq!(indexed_color(196, &colors), rgb(0xff0000));
        assert_eq!(indexed_color(110, &colors), rgb(0x87afd7));
        assert_eq!(indexed_color(231, &colors), rgb(0xffffff));
        assert_eq!(indexed_color(244, &colors), rgb(0x808080));
        let background = NamedColor::Background as usize;
        assert_eq!(indexed_color(background, &colors), colors.editor_background);
    }
}
