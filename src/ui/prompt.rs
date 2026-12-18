//! A replacement for gpui's built-in prompt overlay.
//!
//! gpui's `FallbackPromptRenderer` — used on every platform without a native
//! prompt (Linux, and any app that does not register its own builder) — puts
//! the message and detail in a fixed 288 px column with `overflow_hidden` and
//! no wrapping. A long title or detail is therefore cut off instead of
//! wrapping, which is what the delete/close confirmations hit on Linux.
//!
//! This renderer keeps gpui's prompt contract (a `Prompt` view that answers
//! with [`PromptResponse`]) but bounds the text to the window and lets it
//! wrap, so long messages stay readable. It is registered once with
//! [`gpui::App::set_prompt_builder`]; gpui then routes every `window.prompt`
//! here instead of the platform or fallback renderer.

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Pixels, PromptButton,
    PromptHandle, PromptResponse, Render, SharedString, Window, div, prelude::*, px,
};

use super::theme::ActiveTheme as _;
use super::{Color, Label, LabelSize};

/// The widest the dialog grows before it wraps. gpui wraps text once a width
/// is known, so bounding the column is what turns the clip into a wrap.
/// 380 px matches the widest popup in the app (the model picker).
const MAX_WIDTH: Pixels = px(380.);

/// gpui's prompt renderer, minus the clipping: the message and detail wrap
/// inside a column bounded by the window instead of being cut at 288 px.
struct PromptOverlay {
    message: SharedString,
    detail: Option<SharedString>,
    actions: Vec<PromptButton>,
    focus: FocusHandle,
}

impl PromptOverlay {
    fn new(
        message: &str,
        detail: Option<&str>,
        actions: &[PromptButton],
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| Self {
            message: SharedString::from(message.to_string()),
            detail: detail.map(|d| SharedString::from(d.to_string())),
            actions: actions.to_vec(),
            focus: cx.focus_handle(),
        })
    }
}

impl EventEmitter<PromptResponse> for PromptOverlay {}

impl Focusable for PromptOverlay {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for PromptOverlay {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        let message = self.message.clone();
        let detail = self.detail.clone();
        let actions = self.actions.clone();

        // A dim scrim over the whole window; the dialog is centered on top.
        let scrim = div()
            .size_full()
            .absolute()
            .top_0()
            .left_0()
            .bg(gpui::black())
            .opacity(0.45);

        // The card is a block container, like gpui's original fallback prompt.
        // A flex column would mis-size its content height around the trailing
        // action row (Taffy drops the last child's extent), which paints the
        // final button past the card's border; block flow sizes to fit every
        // child, including the last one's margin.
        let card = div()
            .w_full()
            .max_w(MAX_WIDTH)
            .p(px(16.))
            .rounded_lg()
            .bg(colors.elevated_surface_background)
            .border_1()
            .border_color(colors.border_variant)
            .child(
                div().whitespace_normal().mb(px(12.)).child(
                    Label::new(message)
                        .size(LabelSize::Default)
                        .color(Color::Default),
                ),
            )
            .when_some(detail, |this, detail| {
                this.child(
                    div().whitespace_normal().mb(px(12.)).child(
                        Label::new(detail)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            // Actions match the original gpui fallback renderer: full-width
            // bordered rows stacked under the text, rather than inline pills.
            .children(actions.into_iter().enumerate().map(|(index, action)| {
                let label = action.label().clone();
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_color(colors.border)
                    .mt(px(8.))
                    .rounded_sm()
                    .py(px(4.))
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.element_hover))
                    .child(
                        Label::new(label)
                            .size(LabelSize::Small)
                            .color(Color::Default),
                    )
                    .id(("prompt-action", index))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(PromptResponse(index));
                    }))
            }));

        div()
            .size_full()
            .track_focus(&self.focus)
            .child(scrim)
            .child(
                div()
                    .size_full()
                    .absolute()
                    .top_0()
                    .left_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(card),
            )
            .into_any_element()
    }
}

/// The builder handed to [`gpui::App::set_prompt_builder`]. It renders
/// [`PromptOverlay`] and wires its answer back to gpui's prompt channel.
pub fn install(app: &mut App) {
    app.set_prompt_builder(
        move |_level: gpui::PromptLevel,
              message: &str,
              detail: Option<&str>,
              actions: &[PromptButton],
              handle: PromptHandle,
              window: &mut Window,
              cx: &mut App| {
            let view = PromptOverlay::new(message, detail, actions, cx);
            handle.with_view(view, window, cx)
        },
    );
}
