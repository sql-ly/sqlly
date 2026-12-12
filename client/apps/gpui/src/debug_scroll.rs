//! Debug builds only: `SQLLY_DEBUG_SCROLL_TO=<anchor>` scrolls a long panel
//! to a named section when that section first appears, so the screenshot
//! harness (whose synthetic wheel input the app ignores) can capture what
//! sits below the fold. Anchors: `join-fixes` (Join Detective candidate
//! fixes), `xray-charts` (Extent X-ray charts), `try-change-diff` (Try a
//! Change row differences). Release builds get a no-op [`marker`].

use gpui::{AnyElement, ScrollHandle};

/// Whether the variable names `anchor`; the panel then tracks its scroll
/// container with the handle it passes to [`marker`] (only then, so normal
/// runs keep the element-owned scroll state).
#[cfg(debug_assertions)]
pub fn wants(anchor: &str) -> bool {
    std::env::var("SQLLY_DEBUG_SCROLL_TO").ok().as_deref() == Some(anchor)
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub fn wants(_anchor: &str) -> bool {
    false
}

/// A zero-size element to put inside the section named `anchor`, in a
/// container that tracks `scroll`. It is `None` unless the variable names
/// this anchor (and always `None` in release builds), so normal layout never
/// sees it.
///
/// It keeps pulling the section to the top of the viewport every frame until
/// the section has sat still (or the container could scroll no further) for
/// [`Settle::STABLE_FRAMES`] frames in a row with the content height
/// unchanged, so grids and probe answers that lay out after the section first
/// appears are followed. [`Settle::MAX_FRAMES`] stops it if nothing settles.
#[cfg(debug_assertions)]
pub fn marker(anchor: &'static str, scroll: &ScrollHandle) -> Option<AnyElement> {
    marker_while_busy(anchor, scroll, false)
}

/// [`marker`] for a panel that knows when it still has work in flight
/// (Join Detective probes): while `busy`, the section is never counted as
/// settled, so a quiet gap between two probes does not end the follow.
#[cfg(debug_assertions)]
pub fn marker_while_busy(
    anchor: &'static str,
    scroll: &ScrollHandle,
    busy: bool,
) -> Option<AnyElement> {
    use gpui::{IntoElement as _, Styled as _, canvas};
    use std::sync::Mutex;

    static SETTLE: Mutex<Settle> = Mutex::new(Settle::new());

    if !wants(anchor) || SETTLE.lock().map(|s| s.done).unwrap_or(true) {
        return None;
    }
    let scroll = scroll.clone();
    Some(
        canvas(
            move |bounds, window, _| {
                let delta = bounds.top() - scroll.bounds().top();
                let max = scroll.max_offset().y;
                let Ok(mut settle) = SETTLE.lock() else {
                    return;
                };
                match settle.step(f32::from(delta), f32::from(max), busy) {
                    Step::Done => return,
                    Step::Wait => {}
                    Step::Scroll => {
                        let offset = scroll.offset();
                        scroll.set_offset(gpui::point(offset.x, offset.y - delta));
                    }
                }
                window.request_animation_frame();
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_0()
        .into_any_element(),
    )
}

/// What the marker does on one frame.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Move the section to the top of the viewport and look again next frame.
    Scroll,
    /// In place (or as far as the container goes); look again next frame.
    Wait,
    /// Settled, or out of frames: stop.
    Done,
}

/// Decides, frame by frame, when the anchor has stopped moving.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
#[derive(Debug)]
struct Settle {
    frames: u32,
    stable: u32,
    /// The anchor's distance from the viewport top and the container's
    /// maximum scroll on the previous frame.
    last: Option<(f32, f32)>,
    done: bool,
}

#[cfg_attr(not(debug_assertions), allow(dead_code))]
impl Settle {
    /// Consecutive unchanged frames that count as settled.
    const STABLE_FRAMES: u32 = 20;
    /// Hard stop (about 30 s at 60 fps) so a panel that never settles is
    /// not pinned forever.
    const MAX_FRAMES: u32 = 1800;
    const EPSILON: f32 = 0.5;

    const fn new() -> Self {
        Self {
            frames: 0,
            stable: 0,
            last: None,
            done: false,
        }
    }

    /// `delta`: the anchor's top minus the viewport's top; `max`: the
    /// container's maximum scroll (it changes while content still lays out);
    /// `busy`: the panel still has work in flight, so nothing counts as
    /// settled yet.
    fn step(&mut self, delta: f32, max: f32, busy: bool) -> Step {
        if self.done {
            return Step::Done;
        }
        self.frames += 1;
        if self.frames > Self::MAX_FRAMES {
            self.done = true;
            return Step::Done;
        }
        let in_place = delta.abs() < Self::EPSILON;
        let unchanged = self.last.is_some_and(|(last_delta, last_max)| {
            (last_max - max).abs() < Self::EPSILON
                // Already in place, or the container is clamped at its end
                // and the last scroll moved nothing.
                && (in_place || (last_delta - delta).abs() < Self::EPSILON)
        });
        self.stable = if unchanged && !busy {
            self.stable + 1
        } else {
            0
        };
        self.last = Some((delta, max));
        if self.stable >= Self::STABLE_FRAMES {
            self.done = true;
            return Step::Done;
        }
        if in_place { Step::Wait } else { Step::Scroll }
    }
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub fn marker(_anchor: &'static str, _scroll: &ScrollHandle) -> Option<AnyElement> {
    None
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub fn marker_while_busy(
    _anchor: &'static str,
    _scroll: &ScrollHandle,
    _busy: bool,
) -> Option<AnyElement> {
    None
}

#[cfg(test)]
mod tests {
    use super::{Settle, Step};

    fn run_until_done(settle: &mut Settle, mut frame: impl FnMut(u32) -> (f32, f32)) -> u32 {
        let mut n = 0;
        loop {
            let (delta, max) = frame(n);
            if settle.step(delta, max, false) == Step::Done {
                return n;
            }
            n += 1;
        }
    }

    fn run_until_done_busy(
        settle: &mut Settle,
        mut frame: impl FnMut(u32) -> (f32, f32, bool),
    ) -> u32 {
        let mut n = 0;
        loop {
            let (delta, max, busy) = frame(n);
            if settle.step(delta, max, busy) == Step::Done {
                return n;
            }
            n += 1;
        }
    }

    #[test]
    fn keeps_following_while_content_above_still_lays_out() {
        // Grids above the anchor keep growing for 40 frames, each pushing it
        // 24 px down and raising max scroll; the old 12-frame cap gave up
        // part way, leaving the view on the key checks.
        let mut settle = Settle::new();
        let mut scrolls = 0;
        let done = run_until_done(&mut settle, |n| {
            if n < 40 {
                (24.0, 400.0 + n as f32 * 24.0)
            } else {
                (0.0, 400.0 + 40.0 * 24.0)
            }
        });
        assert!(done >= 40 + Settle::STABLE_FRAMES - 1, "stopped at {done}");
        let mut again = Settle::new();
        for n in 0..40 {
            if again.step(24.0, 400.0 + n as f32 * 24.0, false) == Step::Scroll {
                scrolls += 1;
            }
        }
        assert_eq!(scrolls, 40, "every growth frame is followed");
    }

    #[test]
    fn settles_once_in_place_and_height_is_stable() {
        let mut settle = Settle::new();
        assert_eq!(settle.step(300.0, 900.0, false), Step::Scroll);
        let done = run_until_done(&mut settle, |_| (0.0, 900.0));
        assert_eq!(done, Settle::STABLE_FRAMES - 1);
        assert_eq!(settle.step(0.0, 900.0, false), Step::Done);
    }

    #[test]
    fn settles_when_clamped_at_the_end_of_the_container() {
        // The section sits near the bottom: the container cannot scroll it
        // all the way up, so delta stays at 120 px.
        let mut settle = Settle::new();
        let done = run_until_done(&mut settle, |_| (120.0, 500.0));
        assert_eq!(done, Settle::STABLE_FRAMES);
    }

    #[test]
    fn waits_while_the_panel_is_busy() {
        // Join Detective: in place and still between probes for 60 frames
        // (longer than the settle window), then the probes finish.
        let mut settle = Settle::new();
        let done = run_until_done_busy(&mut settle, |n| (0.0, 900.0, n < 60));
        assert_eq!(done, 60 + Settle::STABLE_FRAMES - 1);
    }

    #[test]
    fn gives_up_after_the_frame_cap() {
        let mut settle = Settle::new();
        let done = run_until_done(&mut settle, |n| {
            (if n % 2 == 0 { 10.0 } else { -10.0 }, 500.0)
        });
        assert_eq!(done, Settle::MAX_FRAMES);
    }
}
