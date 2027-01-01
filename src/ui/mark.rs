//! The app's chrome mark on empty screens.

use std::sync::{Arc, OnceLock};

use gpui::{App, Image, ImageFormat, Window, img, prelude::*};

use super::scale::ui_px;
use super::theme::ActiveTheme as _;

/// Side of the mark on an empty screen, at scale 1.
const MARK_SIZE: f32 = 144.;
/// A window lower than this has no room for the mark above the texts.
const MARK_MIN_WINDOW: f32 = 480.;

macro_rules! marks {
    ($theme:literal) => {
        [
            (
                144.,
                include_bytes!(concat!("../../assets/logo/", $theme, "-144.png")).as_slice(),
            ),
            (
                216.,
                include_bytes!(concat!("../../assets/logo/", $theme, "-216.png")).as_slice(),
            ),
            (
                288.,
                include_bytes!(concat!("../../assets/logo/", $theme, "-288.png")).as_slice(),
            ),
            (
                432.,
                include_bytes!(concat!("../../assets/logo/", $theme, "-432.png")).as_slice(),
            ),
        ]
    };
}

/// Pixels of the picture to draw at `wanted` pixels: the smallest one that is
/// not stretched. gpui has no mipmaps, so a much larger one gets ragged edges.
fn mark_index(widths: [f32; 4], wanted: f32) -> usize {
    widths
        .iter()
        .position(|width| *width + 0.5 >= wanted)
        .unwrap_or(widths.len() - 1)
}

/// The app's chrome mark, for empty screens: bright metal on a dark theme,
/// dark metal on a light one. `None` in a window too low for it.
pub fn app_mark(window: &Window, cx: &App) -> Option<gpui::Img> {
    type Marks = [OnceLock<Arc<Image>>; 4];
    static DARK: Marks = [const { OnceLock::new() }; 4];
    static LIGHT: Marks = [const { OnceLock::new() }; 4];
    if window.viewport_size().height < ui_px(MARK_MIN_WINDOW, cx) {
        return None;
    }
    let (images, files): (_, [(f32, &'static [u8]); 4]) = if cx.theme().is_dark() {
        (&DARK, marks!("dark"))
    } else {
        (&LIGHT, marks!("light"))
    };
    let size = ui_px(MARK_SIZE, cx);
    let wanted = f32::from(size) * window.scale_factor();
    let index = mark_index(files.map(|(width, _)| width), wanted);
    let image = images[index]
        .get_or_init(|| Arc::new(Image::from_bytes(ImageFormat::Png, files[index].1.to_vec())));
    Some(img(image.clone()).flex_none().size(size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_is_never_stretched_while_a_larger_one_exists() {
        let widths = marks!("dark").map(|(width, _)| width);
        assert_eq!(widths, marks!("light").map(|(width, _)| width));
        for (wanted, width) in [
            (130., 144.),
            (144., 144.),
            (158.4, 216.),
            (288., 288.),
            (316.8, 432.),
            (600., 432.),
        ] {
            assert_eq!(widths[mark_index(widths, wanted)], width, "{wanted}");
        }
    }
}
