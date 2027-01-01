//! Cheap loading animations.
//!
//! gpui's `with_animation` requests a frame on every display refresh (120 Hz on
//! ProMotion), and a frame re-renders the animated view and all its ancestors.
//! A single spinner then cost ~30% of a core. Instead, animated components
//! derive their phase from wall time, and the owning view re-renders on a
//! slow tick only while something is actually loading.
//!
//! The tick is shared: every animating view registers with one conductor task
//! instead of running its own loop, so a window full of spinners still costs
//! one notify per tick — one redraw — rather than a redraw per view.

use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gpui::{AsyncApp, Context};

/// 8 frames per second: smooth enough for a spinner, a fraction of the
/// cost of display-rate animation. Idle views do not tick at all.
pub const ANIMATION_TICK: Duration = Duration::from_millis(125);

/// Fraction (0..1) of a cycle of `period`, shared by all components so that
/// every spinner on screen turns in sync.
pub fn phase(period: Duration) -> f32 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let elapsed = EPOCH.get_or_init(Instant::now).elapsed();
    (elapsed.as_secs_f32() / period.as_secs_f32()).fract()
}

/// One view's notify, erased to a function so the conductor does not need to
/// know the view's type. Returns false when the view is gone.
type Notifier = Box<dyn FnMut(&mut AsyncApp) -> bool>;

thread_local! {
    /// Registered views, in registration order.
    static NOTIFIERS: RefCell<Vec<(u64, Notifier)>> = const { RefCell::new(Vec::new()) };
    static NEXT_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Whether the conductor is running. It stops itself once nothing is
    /// left to animate, and the next registration starts it again.
    static CONDUCTOR_RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Keeps a view re-rendering while it shows loading indicators.
///
/// Call [`AnimationTicker::set_active`] at the end of `render` with whether
/// anything in the view is animating; the ticker starts and stops itself.
#[derive(Default)]
pub struct AnimationTicker {
    registration: Option<u64>,
}

impl AnimationTicker {
    pub fn set_active<V: 'static>(&mut self, active: bool, cx: &mut Context<V>) {
        if active {
            if self.registration.is_none() {
                self.registration = Some(register(cx));
            }
        } else if let Some(id) = self.registration.take() {
            unregister(id);
        }
    }
}

impl Drop for AnimationTicker {
    fn drop(&mut self) {
        if let Some(id) = self.registration.take() {
            unregister(id);
        }
    }
}

fn register<V: 'static>(cx: &mut Context<V>) -> u64 {
    let weak = cx.weak_entity();
    let id = NEXT_ID.with(|next| {
        let id = next.get();
        next.set(id + 1);
        id
    });
    NOTIFIERS.with(|notifiers| {
        notifiers.borrow_mut().push((
            id,
            Box::new(move |cx: &mut AsyncApp| weak.update(cx, |_, cx| cx.notify()).is_ok()),
        ));
    });
    start_conductor::<V>(cx);
    id
}

fn unregister(id: u64) {
    NOTIFIERS.with(|notifiers| {
        notifiers
            .borrow_mut()
            .retain(|(registered, _)| *registered != id);
    });
}

/// Calls `keep` on each item in order, removing the ones it returns false
/// for. Used to drop animation notifiers whose view is gone, without
/// disturbing the order of the rest.
fn prune<T>(items: &mut Vec<T>, mut keep: impl FnMut(&mut T) -> bool) {
    let mut ix = 0;
    while ix < items.len() {
        if keep(&mut items[ix]) {
            ix += 1;
        } else {
            let _ = items.remove(ix);
        }
    }
}

/// Starts the conductor unless one is already running. The conductor notifies
/// every registered view on one tick, dropping the ones whose view is gone,
/// and stops itself once nothing is left to animate.
fn start_conductor<V: 'static>(cx: &mut Context<V>) {
    if CONDUCTOR_RUNNING.with(|running| running.get()) {
        return;
    }
    CONDUCTOR_RUNNING.with(|running| running.set(true));
    // Detached: the conductor stops itself, so nothing needs its handle.
    cx.spawn(async move |_this, cx| {
        loop {
            cx.background_executor().timer(ANIMATION_TICK).await;
            let animating = NOTIFIERS.with(|notifiers| {
                let mut notifiers = notifiers.borrow_mut();
                prune(&mut notifiers, |(_, notify)| notify(&mut *cx));
                !notifiers.is_empty()
            });
            if !animating {
                CONDUCTOR_RUNNING.with(|running| running.set(false));
                break;
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::prune;

    /// `prune` keeps the items `keep` accepts, in order, and removes the
    /// rest — scattered, consecutive, or at either end alike.
    #[test]
    fn prune_removes_rejected_items_and_keeps_the_rest_in_order() {
        let mut items = vec![1, 2, 3, 4, 5, 6];
        prune(&mut items, |n| *n % 2 == 0);
        assert_eq!(items, vec![2, 4, 6]);

        let mut rejected = vec![1, 3, 5];
        prune(&mut rejected, |_| false);
        assert!(rejected.is_empty());

        let mut kept = vec![2, 4];
        prune(&mut kept, |_| true);
        assert_eq!(kept, vec![2, 4]);
    }
}
