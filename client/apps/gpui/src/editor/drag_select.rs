//! Mouse drag-selection: the state that lives between a press and its
//! release. The press starts a drag, window-level listeners (registered by
//! `EditorElement::paint`) keep it tracking wherever the pointer goes, and
//! exactly one of release / lost button / Escape / window deactivation ends
//! it. While the pointer sits outside the viewport a single timer scrolls
//! the document toward it.

use super::*;

/// What a drag extends by: set by the click count that started it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DragGranularity {
    #[default]
    Char,
    /// Double-click and drag: whole tokens.
    Word,
    /// Triple-click and drag: whole lines.
    Line,
}

/// Auto-scroll frame interval while the pointer is held outside the viewport.
pub(super) const DRAG_AUTOSCROLL_TICK: std::time::Duration = std::time::Duration::from_millis(16);

/// Auto-scroll speed in pixels per second for a pointer `distance` pixels
/// outside the viewport: a slow crawl right at the edge, faster the farther
/// out, capped so a pointer parked a screen away stays controllable.
pub(super) fn drag_autoscroll_speed(distance: f32) -> f32 {
    const EDGE_SPEED: f32 = 90.0;
    const SPEED_PER_PIXEL: f32 = 6.0;
    const MAX_DISTANCE: f32 = 220.0;
    if distance <= 0.0 {
        return 0.0;
    }
    EDGE_SPEED + SPEED_PER_PIXEL * distance.min(MAX_DISTANCE)
}

/// The selection `(anchor, cursor)` for a drag that started on `origin`
/// (the pressed caret, word or line) and now targets `target` (the caret,
/// word or line under the pointer). Dragging backward past the origin flips
/// the anchor to the origin's far end, so the origin stays selected.
pub(super) fn drag_selection(origin: (usize, usize), target: (usize, usize)) -> (usize, usize) {
    if target.0 < origin.0 {
        (origin.1, target.0)
    } else {
        (origin.0, target.1.max(origin.1))
    }
}

impl SqlEditor {
    /// A press started a selection drag anchored on `origin`.
    pub(super) fn begin_drag(&mut self, origin: (usize, usize), granularity: DragGranularity) {
        self.is_selecting = true;
        self.drag_origin = Some(origin);
        self.drag_granularity = granularity;
        self.drag_pointer = None;
        self.drag_autoscroll = None;
    }

    /// End the drag and release everything it held. Idempotent: a duplicate
    /// mouse-up, or a release after the drag was already cancelled, is a
    /// no-op. The selection itself stays.
    pub(crate) fn end_drag(&mut self, cx: &mut Context<Self>) {
        let was_selecting = self.is_selecting;
        self.is_selecting = false;
        self.rectangular_anchor = None;
        self.rectangular_target = None;
        self.drag_origin = None;
        self.drag_granularity = DragGranularity::Char;
        self.drag_pointer = None;
        self.drag_autoscroll = None;
        if was_selecting {
            cx.notify();
        }
    }

    /// The left button came up, anywhere in the window or outside it.
    pub(super) fn finish_drag(&mut self, cx: &mut Context<Self>) {
        if !self.is_selecting {
            return;
        }
        self.end_drag(cx);
        // X11/Wayland convention: completing a mouse selection places it in
        // the primary selection for middle-click paste. The primary-selection
        // APIs only exist in gpui on Linux, so this must be a compile-time
        // gate, not a runtime `cfg!`.
        #[cfg(target_os = "linux")]
        if let Some(text) = self.selected_text() {
            cx.write_to_primary(gpui::ClipboardItem::new_string(text));
        }
    }

    /// A mouse-move while a drag is active, from the window-level listener
    /// (any pointer position) or the editor's own (pointer over it). A move
    /// that arrives without the left button held means the release was never
    /// delivered (it happened in another app, say): the drag is stale and
    /// ends here. Returns whether the drag is still active.
    pub(super) fn track_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_selecting {
            return false;
        }
        if event.pressed_button != Some(gpui::MouseButton::Left) {
            self.end_drag(cx);
            return false;
        }
        // The window-level listener and the editor's own both see a move
        // over the editor; the second one has nothing left to do.
        if self.drag_pointer != Some(event.position) {
            self.drag_pointer = Some(event.position);
            self.apply_drag(cx);
            self.sync_drag_autoscroll(window, cx);
        }
        true
    }

    /// Re-evaluate the selection for the pointer's last drag position. Also
    /// called after the content scrolled under a stationary pointer
    /// (auto-scroll, mouse wheel), which changes what the pointer is over.
    pub(super) fn apply_drag(&mut self, cx: &mut Context<Self>) {
        if !self.is_selecting {
            return;
        }
        let Some(position) = self.drag_pointer else {
            return;
        };
        let Some(offset) = self.drag_offset_for_position(position) else {
            return;
        };
        if self.rectangular_anchor.is_some() {
            self.update_rectangular_selection(offset, cx);
            return;
        }
        let origin = self.drag_origin.unwrap_or_else(|| {
            let anchor = self.selection_anchor.unwrap_or(self.cursor);
            (anchor, anchor)
        });
        let target = match self.drag_granularity {
            DragGranularity::Char => (offset, offset),
            // Past the end of a line there is no word to take, and the line
            // break is not one.
            DragGranularity::Word
                if matches!(
                    self.content[offset..].chars().next(),
                    None | Some('\n' | '\r')
                ) =>
            {
                (offset, offset)
            }
            DragGranularity::Word => token_range_at(&self.content, offset),
            DragGranularity::Line => {
                let (line, _) = self.line_col_for_offset(offset);
                let end = if line + 1 < self.line_count() {
                    self.line_start_offset(line + 1)
                } else {
                    self.content.len()
                };
                (self.line_start_offset(line), end)
            }
        };
        let (anchor, cursor) = drag_selection(origin, target);
        // A plain press that has not moved off its caret selects nothing.
        let anchor = (anchor != cursor).then_some(anchor);
        if anchor != self.selection_anchor || cursor != self.cursor {
            self.selection_anchor = anchor;
            self.cursor = cursor;
            cx.notify();
        }
    }

    /// The byte offset a drag at `position` (window space, possibly far
    /// outside the editor) selects to. The pointer is clamped into the
    /// viewport so it always maps to a line that is laid out; auto-scroll
    /// then brings the rest of the document under that edge. Past the top of
    /// the first line the drag reaches the document start, past the bottom
    /// of the last line its end.
    fn drag_offset_for_position(&self, position: Point<Pixels>) -> Option<usize> {
        let viewport = self.scroll_handle.bounds();
        if viewport.size.width <= px(0.0) || viewport.size.height <= px(0.0) {
            // Not laid out through a window yet (handlers driven directly).
            return self.byte_offset_for_position(position);
        }
        let clamped = Point::new(
            position
                .x
                .clamp(viewport.left(), viewport.right() - px(1.0)),
            position
                .y
                .clamp(viewport.top(), viewport.bottom() - px(1.0)),
        );
        let offset = self.byte_offset_for_position(clamped)?;
        let display = self.display_line_of(self.line_col_for_offset(offset).0);
        if position.y < viewport.top() && display == 0 {
            return Some(0);
        }
        if position.y >= viewport.bottom() && display + 1 >= self.display_line_count() {
            return Some(self.content.len());
        }
        Some(offset)
    }

    /// How far outside the viewport the pointer is on each axis, signed
    /// (negative = above / left). Zero while it is inside.
    fn drag_overshoot(&self, position: Point<Pixels>) -> (f32, f32) {
        let viewport = self.scroll_handle.bounds();
        if viewport.size.width <= px(0.0) || viewport.size.height <= px(0.0) {
            return (0.0, 0.0);
        }
        let outside = |at: Pixels, low: Pixels, high: Pixels| {
            if at < low {
                f32::from(at - low)
            } else if at > high {
                f32::from(at - high)
            } else {
                0.0
            }
        };
        (
            outside(position.x, viewport.left(), viewport.right()),
            outside(position.y, viewport.top(), viewport.bottom()),
        )
    }

    /// Start the auto-scroll timer when the pointer is outside the viewport
    /// and stop it the moment it is back inside. Never more than one.
    fn sync_drag_autoscroll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let outside = self
            .drag_pointer
            .is_some_and(|position| self.drag_overshoot(position) != (0.0, 0.0));
        if !outside || !self.is_selecting {
            self.drag_autoscroll = None;
            return;
        }
        if self.drag_autoscroll.is_some() {
            return;
        }
        self.drag_autoscroll = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(DRAG_AUTOSCROLL_TICK).await;
                let running = this
                    .update_in(cx, |this, window, cx| this.drag_autoscroll_tick(window, cx))
                    .unwrap_or(false);
                if !running {
                    break;
                }
            }
        }));
    }

    /// One auto-scroll frame: move the scroll position toward the pointer by
    /// a distance-scaled step, clamped to the scrollable range. The repaint
    /// re-evaluates the selection against the scrolled content (see
    /// `apply_drag`). Returns `false` once the timer should stop.
    fn drag_autoscroll_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.is_selecting {
            return false;
        }
        if !window.is_window_active() {
            // The app was switched away mid-drag: nothing tracks the button
            // any more, so do not keep scrolling on its behalf.
            self.end_drag(cx);
            return false;
        }
        let Some(position) = self.drag_pointer else {
            return false;
        };
        let (over_x, over_y) = self.drag_overshoot(position);
        if (over_x, over_y) == (0.0, 0.0) {
            // Finishing from inside the task: let it run out, not cancel itself.
            if let Some(task) = self.drag_autoscroll.take() {
                task.detach();
            }
            return false;
        }
        let step = |over: f32| {
            px(over.signum()
                * drag_autoscroll_speed(over.abs())
                * DRAG_AUTOSCROLL_TICK.as_secs_f32())
        };
        let offset = self.scroll_handle.offset();
        let max = self.scroll_handle.max_offset();
        // gpui scroll offsets are ≤ 0: scrolling down/right makes them more
        // negative, down to -max.
        let scrolled = Point::new(
            (offset.x - step(over_x)).clamp(-max.x, px(0.0)),
            (offset.y - step(over_y)).clamp(-max.y, px(0.0)),
        );
        if scrolled != offset {
            self.scroll_handle.set_offset(scrolled);
            cx.notify();
        }
        true
    }

    /// Drop a drag whose window stopped being the active one.
    pub(super) fn end_drag_if_window_inactive(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.is_selecting && !window.is_window_active() {
            self.end_drag(cx);
        }
    }
}
