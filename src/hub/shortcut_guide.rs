//! The keyboard shortcuts guide (⌘/): the shortcuts worth knowing, by area.
//!
//! A row names an English message id and a GPUI binding; both platforms see
//! their own key names (`⌘⇧]` on macOS, `Ctrl+Shift+]` elsewhere), translated
//! like every other text of the app.

use gpui::{
    AnyElement, Context, FontWeight, MouseButton, StatefulInteractiveElement, Window, div, px,
    relative,
};

use crate::i18n::text;
use crate::keys;
use crate::plugins::display_keys;
use crate::ui::prelude::*;

use super::{CloseShortcuts, HubView};

/// Escape closes the guide; the binding lives in the hub's `bind_keys`, and
/// the hub's own Escape cancels a run.
pub(super) const CONTEXT: &str = "Shortcuts";

/// Full screen is Ctrl+Cmd+F on macOS and F11 elsewhere.
#[cfg(target_os = "macos")]
const FULLSCREEN_KEYS: &str = "ctrl-cmd-f";
#[cfg(not(target_os = "macos"))]
const FULLSCREEN_KEYS: &str = "f11";

struct Section {
    title: &'static str,
    rows: &'static [Row],
}

/// A label message id and its binding; several bindings, space-separated,
/// show as several key hints.
struct Row {
    label: &'static str,
    keys: &'static str,
}

const GUIDE: &[Section] = &[
    Section {
        title: "shortcuts-section-general",
        rows: &[
            Row {
                label: "menu-new-session",
                keys: "cmd-n",
            },
            Row {
                label: "menu-add-project",
                keys: "cmd-o",
            },
            Row {
                label: "menu-close-session",
                keys: "cmd-w",
            },
            Row {
                label: "hub-close-all-tabs",
                keys: "cmd-shift-w",
            },
            Row {
                label: "menu-search-sessions",
                keys: "cmd-shift-f",
            },
            Row {
                label: "menu-reload-sessions",
                keys: "cmd-shift-r",
            },
            Row {
                label: "menu-reload-all-sessions",
                keys: "alt-cmd-r",
            },
            Row {
                label: "menu-settings",
                keys: "cmd-,",
            },
            Row {
                label: "menu-enter-full-screen",
                keys: FULLSCREEN_KEYS,
            },
            Row {
                label: "shortcuts-text-size",
                keys: "cmd-= cmd-+ cmd-- cmd-0",
            },
        ],
    },
    Section {
        title: "shortcuts-section-tabs",
        rows: &[
            Row {
                label: "shortcuts-next-tab",
                keys: "cmd-shift-]",
            },
            Row {
                label: "shortcuts-previous-tab",
                keys: "cmd-shift-[",
            },
            Row {
                label: "shortcuts-select-tab",
                keys: "cmd-1 cmd-9",
            },
        ],
    },
    Section {
        title: "shortcuts-section-panes",
        rows: &[
            Row {
                label: "menu-left-panel",
                keys: "cmd-b",
            },
            Row {
                label: "menu-right-panel",
                keys: "cmd-r",
            },
            Row {
                label: "menu-files",
                keys: "cmd-e",
            },
            Row {
                label: "menu-changes",
                keys: "cmd-d",
            },
            Row {
                label: "menu-tasks",
                keys: "cmd-t",
            },
            Row {
                label: "shortcuts-move-focus-left",
                keys: "cmd-alt-left",
            },
            Row {
                label: "shortcuts-move-focus-right",
                keys: "cmd-alt-right",
            },
        ],
    },
    Section {
        title: "shortcuts-section-chat",
        rows: &[
            Row {
                label: "shortcuts-send-message",
                keys: "enter",
            },
            Row {
                label: "shortcuts-queue-message",
                keys: "alt-enter",
            },
            Row {
                label: "shortcuts-cancel-run",
                keys: "escape",
            },
            Row {
                label: "menu-change-model",
                keys: "cmd-shift-m",
            },
            Row {
                label: "menu-session-tree",
                keys: "cmd-shift-t",
            },
            Row {
                label: "chat-compact-context",
                keys: "cmd-shift-c",
            },
            Row {
                label: "menu-toggle-details",
                keys: "cmd-shift-e",
            },
            Row {
                label: "shortcuts-jump-to-top",
                keys: "cmd-up",
            },
            Row {
                label: "chat-jump-to-latest",
                keys: "cmd-down ctrl-end",
            },
        ],
    },
    Section {
        title: "shortcuts-section-find",
        rows: &[
            Row {
                label: "menu-find",
                keys: "cmd-f",
            },
            Row {
                label: "menu-find-next",
                keys: "cmd-g",
            },
            Row {
                label: "menu-find-previous",
                keys: "cmd-shift-g",
            },
        ],
    },
    Section {
        title: "shortcuts-section-terminal",
        rows: &[
            Row {
                label: "menu-new-terminal",
                keys: "ctrl-`",
            },
            Row {
                label: "shortcuts-add-to-message",
                keys: "cmd->",
            },
        ],
    },
];

impl HubView {
    pub(super) fn render_shortcut_guide(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.45))
            .occlude()
            .key_context(CONTEXT)
            .track_focus(&self.shortcuts_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_shortcuts(&CloseShortcuts, window, cx)
                }),
            )
            .child(
                v_flex()
                    .id("shortcut-guide")
                    .w(px(620.))
                    .max_w(relative(0.92))
                    .max_h(relative(0.85))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.elevated_surface_background)
                    .shadow_lg()
                    .overflow_hidden()
                    // A press in the guide is not one on what is behind it.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .flex_none()
                            .gap(px(8.))
                            .px(px(16.))
                            .py(px(10.))
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(Label::new(t!("shortcuts-title")).weight(FontWeight::MEDIUM))
                            .child(div().flex_1())
                            .child(KeyHint::new(keys::label(&display_keys("escape")))),
                    )
                    .child(
                        v_flex()
                            .id("shortcut-guide-body")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .px(px(16.))
                            .py(px(10.))
                            .gap(px(12.))
                            .children(GUIDE.iter().enumerate().map(|(position, section)| {
                                // Rows are numbered across the whole guide, so
                                // that no two of them share an id.
                                let first_row: usize =
                                    GUIDE[..position].iter().map(|s| s.rows.len()).sum();
                                v_flex()
                                    .id(("shortcut-section", position))
                                    .gap(px(3.))
                                    .child(
                                        Label::new(text(section.title, None))
                                            .size(LabelSize::XSmall)
                                            .color(Color::Placeholder)
                                            .weight(FontWeight::MEDIUM),
                                    )
                                    .children(section.rows.iter().enumerate().map(
                                        |(index, row)| {
                                            h_flex()
                                                .id(("shortcut-row", first_row + index))
                                                .py(px(2.))
                                                .gap(px(8.))
                                                .child(
                                                    Label::new(text(row.label, None))
                                                        .size(LabelSize::Small),
                                                )
                                                .child(div().flex_1())
                                                .child(h_flex().gap(px(4.)).children(
                                                    row.keys.split_whitespace().map(|keys_name| {
                                                        KeyHint::new(keys::label(&display_keys(
                                                            keys_name,
                                                        )))
                                                    }),
                                                ))
                                        },
                                    ))
                            })),
                    )
                    .into_any_element(),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::GUIDE;

    /// Every binding of the guide must parse, or `KeyBinding::new` would panic
    /// at startup.
    #[test]
    fn guide_bindings_are_valid() {
        for section in GUIDE {
            for row in section.rows {
                for keys in row.keys.split_whitespace() {
                    gpui::Keystroke::parse(keys).unwrap_or_else(|error| panic!("{keys}: {error}"));
                }
            }
        }
    }

    /// The rows name their texts at runtime, so the scan of `t!` uses does
    /// not see them; check the names against English here.
    #[test]
    fn guide_names_are_messages_of_english() {
        let english = include_str!("../../assets/languages/en.ftl");
        let mut names = vec!["shortcuts-title"];
        for section in GUIDE {
            names.push(section.title);
            for row in section.rows {
                names.push(row.label);
            }
        }
        for name in names {
            let found = english
                .lines()
                .any(|line| line.starts_with(&format!("{name} =")));
            assert!(found, "{name} is not in en.ftl");
        }
    }
}
