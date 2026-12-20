//! A vertical scrollbar laid over the right edge of a scrolling area.
//!
//! gpui 0.2.2 draws none. This one shows where the view is, can be dragged,
//! and jumps to a place on a click on its track. The `scrollbar` setting
//! decides when it shows: as the system does (on macOS the "Show scroll bars"
//! preference: overlay scrollbars appear while scrolling; on Windows and
//! Linux always), always, or never.
//!
//! Put it last in a `relative()` container that also holds the scrolling
//! element, so it is painted on top: `.child(list(…)).child(Scrollbar::new(…))`.
// objc's macros check a cfg this crate does not declare.
#![allow(unexpected_cfgs)]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, LayoutId, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, ScrollHandle, Style, UniformListScrollHandle, Window, point, px, size,
};

use crate::settings::{ScrollbarShow, Settings};
use crate::ui::ActiveTheme;

/// Width of the strip that takes the pointer.
const STRIP: f32 = 12.;
/// Width of the thumb, and while it is hovered or dragged.
const THUMB: f32 = 6.;
const THUMB_ACTIVE: f32 = 8.;
const MIN_THUMB: f32 = 24.;
/// How long an overlay scrollbar stays after the view stops moving.
const LINGER: Duration = Duration::from_millis(1000);

/// What a scrollbar reads and moves: how far down the view is, out of how
/// far it can go.
pub trait ScrollSource: 'static {
    /// How far the content reaches past the bottom of the view; zero when
    /// it all fits.
    fn overflow(&self) -> Pixels;
    /// How far the view is scrolled down, from 0 to `overflow`.
    fn scroll_top(&self) -> Pixels;
    fn set_scroll_top(&self, top: Pixels);
    fn drag_started(&self) {}
    fn drag_ended(&self) {}
}

impl ScrollSource for ListState {
    fn overflow(&self) -> Pixels {
        self.max_offset_for_scrollbar().y
    }

    fn scroll_top(&self) -> Pixels {
        -self.scroll_px_offset_for_scrollbar().y
    }

    fn set_scroll_top(&self, top: Pixels) {
        self.set_offset_from_scrollbar(point(px(0.), top));
    }

    // While dragging, items measured for the first time must not move the
    // thumb away from the pointer.
    fn drag_started(&self) {
        self.scrollbar_drag_started();
    }

    fn drag_ended(&self) {
        self.scrollbar_drag_ended();
    }
}

impl ScrollSource for ScrollHandle {
    fn overflow(&self) -> Pixels {
        self.max_offset().y
    }

    fn scroll_top(&self) -> Pixels {
        -self.offset().y
    }

    fn set_scroll_top(&self, top: Pixels) {
        let offset = self.offset();
        self.set_offset(point(offset.x, -top));
    }
}

impl ScrollSource for UniformListScrollHandle {
    fn overflow(&self) -> Pixels {
        self.0.borrow().base_handle.overflow()
    }

    fn scroll_top(&self) -> Pixels {
        self.0.borrow().base_handle.scroll_top()
    }

    fn set_scroll_top(&self, top: Pixels) {
        self.0.borrow().base_handle.set_scroll_top(top);
    }
}

/// The scrollbar of one scrolling area; see the module comment.
pub struct Scrollbar {
    id: ElementId,
    source: Rc<dyn ScrollSource>,
}

impl Scrollbar {
    pub fn new(id: impl Into<ElementId>, source: impl ScrollSource) -> Self {
        Self {
            id: id.into(),
            source: Rc::new(source),
        }
    }
}

/// What a scrollbar remembers between frames.
#[derive(Default)]
struct State {
    /// The scroll position of the last frame, to see that the view moved.
    last_top: Option<Pixels>,
    /// Until when an overlay scrollbar shows after the view moved.
    shown_until: Option<Instant>,
    /// A repaint is already planned for when it should hide.
    hide_planned: bool,
    hovered: bool,
    /// Where on the thumb it was grabbed, while it is dragged.
    grab: Option<Pixels>,
}

/// The thumb's place in the track, for `overflow` past a view as tall as
/// the track.
fn thumb(track: Bounds<Pixels>, overflow: Pixels, top: Pixels) -> (Pixels, Pixels) {
    let height = track.size.height;
    let length = (height * (height / (height + overflow)))
        .max(px(MIN_THUMB))
        .min(height);
    let progress = if overflow > px(0.) {
        (top / overflow).clamp(0., 1.)
    } else {
        0.
    };
    (track.top() + (height - length) * progress, length)
}

/// The scroll position that puts the thumb's top at `thumb_top`.
fn scroll_top_for(
    track: Bounds<Pixels>,
    overflow: Pixels,
    length: Pixels,
    thumb_top: Pixels,
) -> Pixels {
    let room = track.size.height - length;
    if room <= px(0.) {
        return px(0.);
    }
    let progress = ((thumb_top - track.top()) / room).clamp(0., 1.);
    overflow * progress
}

/// Whether scrollbars show only while scrolling: the macOS preference picks
/// overlay scrollers when it is "When scrolling", or "Automatically" with a
/// trackpad.
fn system_overlays() -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc::{class, msg_send, sel, sel_impl};
        // NSScrollerStyleOverlay.
        // SAFETY: a class method of AppKit without arguments.
        let style: isize = unsafe { msg_send![class!(NSScroller), preferredScrollerStyle] };
        style == 1
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

impl Element for Scrollbar {
    type RequestLayoutState = ();
    type PrepaintState = Option<Hitbox>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        // A strip along the right edge of the container, over its content.
        let mut style = Style {
            position: gpui::Position::Absolute,
            ..Style::default()
        };
        style.inset.top = px(0.).into();
        style.inset.bottom = px(0.).into();
        style.inset.right = px(0.).into();
        style.size.width = px(STRIP).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let shown =
            Settings::get(cx).scrollbar != ScrollbarShow::Never && self.source.overflow() >= px(1.);
        // Clicks on the strip belong to the scrollbar; the wheel still
        // scrolls what is under it.
        shown.then(|| window.insert_hitbox(bounds, HitboxBehavior::BlockMouseExceptScroll))
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(hitbox) = hitbox.take() else {
            return;
        };
        let Some(id) = id else {
            return;
        };
        let state = window.with_element_state::<Rc<RefCell<State>>, _>(id, |state, _| {
            let state = state.unwrap_or_default();
            (state.clone(), state)
        });
        let source = self.source.clone();
        let overflow = source.overflow();
        let top = source.scroll_top();
        let track = Bounds::new(
            point(bounds.left(), bounds.top() + px(2.)),
            size(bounds.size.width, (bounds.size.height - px(4.)).max(px(0.))),
        );
        let (thumb_top, length) = thumb(track, overflow, top);

        // Overlay scrollbars show while the view moves, a moment after, and
        // while the pointer is on them.
        let overlay = match Settings::get(cx).scrollbar {
            ScrollbarShow::System => system_overlays(),
            ScrollbarShow::Always | ScrollbarShow::Never => false,
        };
        let now = Instant::now();
        let visible = {
            let mut state = state.borrow_mut();
            if state.last_top.is_some_and(|last| last != top) {
                state.shown_until = Some(now + LINGER);
            }
            state.last_top = Some(top);
            !overlay
                || state.hovered
                || state.grab.is_some()
                || state.shown_until.is_some_and(|until| until > now)
        };
        // Read into a local first: a borrow in the condition would last
        // through the block and clash with the `borrow_mut` in it.
        let hide_at = {
            let state = state.borrow();
            (overlay && visible && !state.hide_planned)
                .then_some(state.shown_until)
                .flatten()
                .filter(|until| *until > now)
        };
        if let Some(until) = hide_at {
            state.borrow_mut().hide_planned = true;
            let state = state.clone();
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(until - now).await;
                    state.borrow_mut().hide_planned = false;
                    cx.update(|window, _| window.refresh()).ok();
                })
                .detach();
        }

        let active = {
            let state = state.borrow();
            state.hovered || state.grab.is_some()
        };
        if visible {
            window.set_cursor_style(CursorStyle::Arrow, &hitbox);
            let width = px(if active { THUMB_ACTIVE } else { THUMB });
            let text = cx.theme().colors.text;
            window.paint_quad(
                gpui::fill(
                    Bounds::new(
                        point(bounds.right() - width - px(2.), thumb_top),
                        size(width, length),
                    ),
                    text.opacity(if active { 0.4 } else { 0.22 }),
                )
                .corner_radii(width / 2.),
            );
        }

        // The pointer over the strip shows an overlay scrollbar and widens
        // the thumb.
        window.on_mouse_event({
            let state = state.clone();
            let hitbox = hitbox.clone();
            move |_: &MouseMoveEvent, phase, window, _| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let hovered = hitbox.is_hovered(window);
                let changed = {
                    let mut state = state.borrow_mut();
                    let changed = state.hovered != hovered;
                    state.hovered = hovered;
                    changed
                };
                if changed {
                    window.refresh();
                }
            }
        });

        // Press on the thumb to drag it; press on the track to jump there,
        // with the thumb centered under the pointer, and keep dragging.
        window.on_mouse_event({
            let state = state.clone();
            let source = source.clone();
            let hitbox = hitbox.clone();
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || event.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let y = event.position.y;
                let grab = if y >= thumb_top && y <= thumb_top + length {
                    y - thumb_top
                } else {
                    let grab = length / 2.;
                    source.set_scroll_top(scroll_top_for(track, overflow, length, y - grab));
                    grab
                };
                source.drag_started();
                state.borrow_mut().grab = Some(grab);
                cx.stop_propagation();
                window.refresh();
            }
        });

        window.on_mouse_event({
            let state = state.clone();
            let source = source.clone();
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                let Some(grab) = state.borrow().grab else {
                    return;
                };
                if event.pressed_button != Some(MouseButton::Left) {
                    return;
                }
                // The overflow of this frame: it does not change while
                // dragging a list (`drag_started`).
                let overflow = source.overflow();
                let (_, length) = thumb(track, overflow, source.scroll_top());
                source.set_scroll_top(scroll_top_for(
                    track,
                    overflow,
                    length,
                    event.position.y - grab,
                ));
                // Text under the pointer must not be selected meanwhile.
                cx.stop_propagation();
                window.refresh();
            }
        });

        window.on_mouse_event(move |_: &MouseUpEvent, phase, window, _| {
            if phase != DispatchPhase::Capture || state.borrow().grab.is_none() {
                return;
            }
            state.borrow_mut().grab = None;
            source.drag_ended();
            window.refresh();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Bounds<Pixels> {
        Bounds::new(point(px(0.), px(100.)), size(px(12.), px(400.)))
    }

    #[test]
    fn the_thumb_shows_how_much_is_in_view_and_where() {
        // 400 visible of 1600: a quarter of the track.
        let (top, length) = thumb(track(), px(1200.), px(0.));
        assert_eq!((top, length), (px(100.), px(100.)));
        // At the end the thumb touches the bottom of the track.
        let (top, length) = thumb(track(), px(1200.), px(1200.));
        assert_eq!(top + length, px(500.));
        // A very long content keeps a thumb big enough to grab.
        let (_, length) = thumb(track(), px(1_000_000.), px(0.));
        assert_eq!(length, px(MIN_THUMB));
    }

    #[test]
    fn dragging_the_thumb_maps_back_to_the_same_position() {
        let overflow = px(1200.);
        for top in [0., 300., 1200.] {
            let (thumb_top, length) = thumb(track(), overflow, px(top));
            let back = scroll_top_for(track(), overflow, length, thumb_top);
            assert!((back - px(top)).abs() < px(0.5), "{top}: {back:?}");
        }
        // Past the ends it stops at them.
        let (_, length) = thumb(track(), overflow, px(0.));
        assert_eq!(scroll_top_for(track(), overflow, length, px(-50.)), px(0.));
        assert_eq!(
            scroll_top_for(track(), overflow, length, px(900.)),
            overflow
        );
    }
}
