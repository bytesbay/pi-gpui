//! What the menu over a selection offers: copy it, or quote it into the
//! composer.

use gpui::{AnyElement, Entity, Pixels, Point, SharedString};

use crate::selectable::{SelectionEvent, TextSelection};
use crate::ui::prelude::*;

/// The menu at `position`, over a selection in a rendered answer.
pub(crate) fn menu(
    position: Point<Pixels>,
    markdown: SharedString,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let dismiss = selection.clone();
    let copy = selection.clone();
    let quote = selection.clone();
    let quoted = markdown.clone();
    PopupMenu::new("selection-menu", position)
        .on_dismiss(move |_, _, cx| {
            dismiss.update(cx, |selection, cx| {
                selection.dismiss_menu(cx);
            });
        })
        .item(
            "copy-selection",
            IconName::Copy,
            t!("chat-copy-as-markdown"),
            move |_, _, cx| {
                crate::platform::write_clipboard(cx, markdown.to_string());
                copy.update(cx, |selection, cx| {
                    selection.dismiss_menu(cx);
                });
            },
        )
        .item(
            "quote-selection",
            IconName::Quote,
            t!("chat-quote-selection"),
            move |_, _, cx| {
                let text = quoted.clone();
                quote.update(cx, |selection, cx| {
                    selection.dismiss_menu(cx);
                    cx.emit(SelectionEvent::Quote(text));
                });
            },
        )
        .into_any_element()
}
