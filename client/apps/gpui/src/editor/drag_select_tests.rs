//! Regression tests for mouse drag-selection. Most drive a rendered editor
//! with window-level mouse events, the way the platform delivers them, so
//! they cover the listener wiring (tracking outside the editor, release
//! anywhere) and not just the handlers.

use super::drag_select::{DRAG_AUTOSCROLL_TICK, drag_autoscroll_speed, drag_selection};
use super::*;
use gpui::{Modifiers, MouseButton, TestAppContext, VisualTestContext};
use std::time::Duration;

type View = Entity<SqlEditor>;

fn numbered_lines(count: usize) -> String {
    (1..=count)
        .map(|i| format!("SELECT {i:03} AS line_{i:03}, alpha beta;"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn editor_with<'a>(cx: &'a mut TestAppContext, text: &str) -> (View, &'a mut VisualTestContext) {
    let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
    view.update(cx, |editor, cx| {
        editor.ddl_nav_prefs.enabled = false;
        editor.set_text(text.to_string(), cx);
    });
    // A drag only lives in the active window; test windows start inactive.
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    view.update_in(cx, |_, window, _| assert!(window.is_window_active()));
    (view, cx)
}

/// A tall document in a window it overflows vertically.
fn tall_editor(cx: &mut TestAppContext) -> (View, &mut VisualTestContext) {
    let (view, cx) = editor_with(cx, &numbered_lines(400));
    view.read_with(cx, |editor, _| {
        assert!(editor.scroll_handle.max_offset().y > px(0.0));
    });
    (view, cx)
}

fn offset_of(view: &View, cx: &mut VisualTestContext, line: usize, col: usize) -> usize {
    view.read_with(cx, |editor, _| editor.line_start_offset(line) + col)
}

/// The window point over `col` of 0-based buffer `line`, which must be on
/// screen. Found by probing the editor's own hit-testing, so it holds for
/// any font metrics and scroll position.
fn point_at(view: &View, cx: &mut VisualTestContext, line: usize, col: usize) -> Point<Pixels> {
    view.read_with(cx, |editor, _| {
        let bounds = editor.last_bounds.expect("editor painted");
        let y = bounds.origin.y + editor.line_height * (editor.display_line_of(line) as f32 + 0.5);
        let target = editor.line_start_offset(line) + col;
        let x0 = bounds.origin.x + editor.line_number_width;
        (0..6000)
            .map(|i| Point::new(x0 + px(i as f32), y))
            .find(|at| editor.byte_offset_for_position(*at) == Some(target))
            .map(|at| Point::new(at.x + px(1.0), at.y))
            .unwrap_or_else(|| panic!("no point maps to line {line} col {col}"))
    })
}

fn viewport(view: &View, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    view.read_with(cx, |editor, _| editor.scroll_handle.bounds())
}

fn scroll_offset(view: &View, cx: &mut VisualTestContext) -> Point<Pixels> {
    view.read_with(cx, |editor, _| editor.scroll_handle.offset())
}

/// `(anchor, cursor)`.
fn selection(view: &View, cx: &mut VisualTestContext) -> (Option<usize>, usize) {
    view.read_with(cx, |editor, _| (editor.selection_anchor, editor.cursor))
}

fn selected(view: &View, cx: &mut VisualTestContext) -> Option<String> {
    view.read_with(cx, |editor, _| editor.selected_text())
}

fn press(cx: &mut VisualTestContext, at: Point<Pixels>) {
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
}

fn press_with_count(cx: &mut VisualTestContext, at: Point<Pixels>, click_count: usize) {
    cx.simulate_event(gpui::MouseDownEvent {
        button: MouseButton::Left,
        position: at,
        modifiers: Modifiers::none(),
        click_count,
        first_mouse: false,
    });
}

fn drag(cx: &mut VisualTestContext, to: Point<Pixels>) {
    cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
}

/// A move with no button held.
fn hover(cx: &mut VisualTestContext, to: Point<Pixels>) {
    cx.simulate_mouse_move(to, None, Modifiers::none());
}

fn release(cx: &mut VisualTestContext, at: Point<Pixels>) {
    cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
}

fn drag_to(view: &View, cx: &mut VisualTestContext, line: usize, col: usize) {
    let at = point_at(view, cx, line, col);
    drag(cx, at);
}

fn hover_to(view: &View, cx: &mut VisualTestContext, line: usize, col: usize) {
    let at = point_at(view, cx, line, col);
    hover(cx, at);
}

fn release_to(view: &View, cx: &mut VisualTestContext, line: usize, col: usize) {
    let at = point_at(view, cx, line, col);
    release(cx, at);
}

fn advance(cx: &mut VisualTestContext, duration: Duration) {
    cx.executor().advance_clock(duration);
    cx.run_until_parked();
}

/// Everything a finished drag must have let go of.
#[track_caller]
fn assert_drag_released(view: &View, cx: &mut VisualTestContext) {
    view.read_with(cx, |editor, _| {
        assert!(!editor.is_selecting, "drag still active");
        assert!(editor.drag_autoscroll.is_none(), "auto-scroll timer alive");
        assert!(editor.drag_pointer.is_none());
        assert!(editor.drag_origin.is_none());
        assert!(editor.rectangular_anchor.is_none());
        assert!(editor.rectangular_target.is_none());
    });
}

/// After a drag ended, moving the pointer around with no button held must
/// not touch the selection, and auto-scroll must not move the view.
#[track_caller]
fn assert_selection_frozen(view: &View, cx: &mut VisualTestContext) {
    let before = selection(view, cx);
    let scroll = scroll_offset(view, cx);
    let viewport = viewport(view, cx);
    let center = viewport.center();
    for at in [
        center,
        Point::new(center.x + px(60.0), center.y - px(80.0)),
        Point::new(viewport.left() + px(5.0), viewport.top() + px(5.0)),
        Point::new(viewport.right() - px(5.0), viewport.bottom() - px(5.0)),
        Point::new(center.x, viewport.bottom() + px(120.0)),
    ] {
        hover(cx, at);
    }
    advance(cx, Duration::from_millis(400));
    assert_eq!(selection(view, cx), before, "selection changed after drag");
    assert_eq!(scroll_offset(view, cx), scroll, "view scrolled after drag");
}

// ---- pure pieces ----------------------------------------------------------

#[test]
fn autoscroll_speed_grows_with_distance_and_is_capped() {
    assert_eq!(drag_autoscroll_speed(0.0), 0.0);
    assert_eq!(drag_autoscroll_speed(-5.0), 0.0);
    let mut last = 0.0;
    for distance in [1.0, 10.0, 50.0, 100.0, 200.0] {
        let speed = drag_autoscroll_speed(distance);
        assert!(speed > last, "speed must rise at {distance}px");
        last = speed;
    }
    // Slow enough at the edge to stop on a chosen line, fast enough far out
    // to cross a long script, and bounded however far the pointer goes.
    assert!(drag_autoscroll_speed(1.0) < 150.0);
    assert!(drag_autoscroll_speed(200.0) > 1000.0);
    assert_eq!(
        drag_autoscroll_speed(5_000.0),
        drag_autoscroll_speed(50_000.0)
    );
    assert!(drag_autoscroll_speed(50_000.0) < 2000.0);
}

#[test]
fn drag_selection_keeps_the_origin_selected_in_both_directions() {
    // Caret origin.
    assert_eq!(drag_selection((10, 10), (25, 25)), (10, 25));
    assert_eq!(drag_selection((10, 10), (3, 3)), (10, 3));
    assert_eq!(drag_selection((10, 10), (10, 10)), (10, 10));
    // Word / line origin: forward keeps its start, backward its end.
    assert_eq!(drag_selection((10, 15), (20, 26)), (10, 26));
    assert_eq!(drag_selection((10, 15), (2, 6)), (15, 2));
    assert_eq!(drag_selection((10, 15), (10, 15)), (10, 15));
    // A target inside the origin never shrinks it.
    assert_eq!(drag_selection((10, 15), (12, 13)), (10, 15));
}

// ---- drags inside the editor ----------------------------------------------

#[gpui::test]
fn drag_selects_from_press_point_forward_and_backward(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let a = point_at(&view, cx, 2, 7);
    let b = point_at(&view, cx, 5, 14);
    let (a_offset, b_offset) = (offset_of(&view, cx, 2, 7), offset_of(&view, cx, 5, 14));

    press(cx, a);
    assert_eq!(selection(&view, cx), (None, a_offset));
    drag_to(&view, cx, 3, 0);
    drag(cx, b);
    assert_eq!(selection(&view, cx), (Some(a_offset), b_offset));
    release(cx, b);
    assert_drag_released(&view, cx);
    assert_eq!(selection(&view, cx), (Some(a_offset), b_offset));
    assert_selection_frozen(&view, cx);

    press(cx, b);
    drag(cx, a);
    assert_eq!(selection(&view, cx), (Some(b_offset), a_offset));
    release(cx, a);
    assert_drag_released(&view, cx);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn drag_contracts_and_crosses_the_anchor(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let anchor = offset_of(&view, cx, 4, 10);
    let start = point_at(&view, cx, 4, 10);
    press(cx, start);
    drag_to(&view, cx, 8, 20);
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 8, 20))
    );
    drag_to(&view, cx, 5, 3);
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 5, 3))
    );
    drag_to(&view, cx, 1, 2);
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 1, 2))
    );
    // Back onto the press point: nothing selected, drag still live.
    drag(cx, start);
    assert_eq!(selection(&view, cx), (None, anchor));
    view.read_with(cx, |editor, _| assert!(editor.is_selecting));
    release(cx, start);
    assert_drag_released(&view, cx);
}

#[gpui::test]
fn first_move_far_from_the_press_keeps_the_anchor_at_the_press(cx: &mut TestAppContext) {
    // A fast drag delivers its first move event well away from the press;
    // the anchor used to be taken from that move instead.
    let (view, cx) = tall_editor(cx);
    let at = point_at(&view, cx, 1, 4);
    let far = point_at(&view, cx, 9, 25);
    press(cx, at);
    drag(cx, far);
    assert_eq!(
        selection(&view, cx),
        (
            Some(offset_of(&view, cx, 1, 4)),
            offset_of(&view, cx, 9, 25)
        )
    );
    release(cx, far);
}

#[gpui::test]
fn click_without_moving_places_the_caret_and_clears_a_selection(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let a = point_at(&view, cx, 2, 3);
    let b = point_at(&view, cx, 3, 9);
    press(cx, a);
    drag(cx, b);
    release(cx, b);
    assert!(selected(&view, cx).is_some());

    let c = point_at(&view, cx, 6, 5);
    press(cx, c);
    release(cx, c);
    assert_eq!(selection(&view, cx), (None, offset_of(&view, cx, 6, 5)));
    assert_drag_released(&view, cx);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn hovering_without_a_press_never_selects(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let before = selection(&view, cx);
    for (line, col) in [(1, 3), (6, 12), (2, 0)] {
        let at = point_at(&view, cx, line, col);
        hover(cx, at);
    }
    assert_eq!(selection(&view, cx), before);
    assert_drag_released(&view, cx);
}

#[gpui::test]
fn shift_click_extends_from_the_caret_and_keeps_dragging(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let caret = point_at(&view, cx, 2, 5);
    press(cx, caret);
    release(cx, caret);
    let anchor = offset_of(&view, cx, 2, 5);

    let target = point_at(&view, cx, 6, 11);
    cx.simulate_mouse_down(target, MouseButton::Left, Modifiers::shift());
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 6, 11))
    );
    let onward = point_at(&view, cx, 8, 2);
    cx.simulate_mouse_move(onward, MouseButton::Left, Modifiers::shift());
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 8, 2))
    );
    cx.simulate_mouse_up(onward, MouseButton::Left, Modifiers::shift());
    assert_drag_released(&view, cx);

    // A second shift+click moves the active end, not the anchor.
    let earlier = point_at(&view, cx, 0, 4);
    cx.simulate_mouse_down(earlier, MouseButton::Left, Modifiers::shift());
    cx.simulate_mouse_up(earlier, MouseButton::Left, Modifiers::shift());
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 0, 4))
    );
}

// ---- leaving the editor ---------------------------------------------------

#[gpui::test]
fn drag_keeps_tracking_vertically_past_the_side_edges(cx: &mut TestAppContext) {
    // The reported bug: once the pointer crossed the editor's left or right
    // edge the selection froze, whatever the pointer did vertically.
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let anchor = offset_of(&view, cx, 2, 9);
    let start = point_at(&view, cx, 2, 9);
    press(cx, start);

    for line in [4usize, 7, 10, 5] {
        let y = point_at(&view, cx, line, 0).y;
        // Past the left edge (and past the window's): start of that line.
        for x in [viewport.left() - px(40.0), px(-300.0)] {
            drag(cx, Point::new(x, y));
            assert_eq!(
                selection(&view, cx),
                (Some(anchor), offset_of(&view, cx, line, 0)),
                "left of the editor on line {line}"
            );
        }
        // Past the right edge: end of that line.
        let line_end = offset_of(&view, cx, line + 1, 0) - 1;
        for x in [viewport.right() + px(40.0), px(9000.0)] {
            drag(cx, Point::new(x, y));
            assert_eq!(
                selection(&view, cx),
                (Some(anchor), line_end),
                "right of the editor on line {line}"
            );
        }
    }
    // Upward past the anchor while outside.
    let y = point_at(&view, cx, 0, 0).y;
    drag(cx, Point::new(viewport.left() - px(40.0), y));
    assert_eq!(selection(&view, cx), (Some(anchor), 0));

    // Back inside: same anchor, exact position again.
    let inside = point_at(&view, cx, 6, 13);
    drag(cx, inside);
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 6, 13))
    );
    release(cx, inside);
    assert_drag_released(&view, cx);
}

#[gpui::test]
fn drag_past_the_top_and_bottom_of_a_short_document_reaches_its_ends(cx: &mut TestAppContext) {
    let text = "alpha one\nbravo two\ncharlie three";
    let (view, cx) = editor_with(cx, text);
    let viewport = viewport(&view, cx);
    let anchor = offset_of(&view, cx, 1, 4);
    let start = point_at(&view, cx, 1, 4);

    press(cx, start);
    // Above and to the right: still the very start of the document.
    drag(
        cx,
        Point::new(viewport.right() - px(20.0), viewport.top() - px(30.0)),
    );
    assert_eq!(selection(&view, cx), (Some(anchor), 0));
    drag(
        cx,
        Point::new(viewport.left() - px(50.0), viewport.top() - px(200.0)),
    );
    assert_eq!(selection(&view, cx), (Some(anchor), 0));
    // Below and to the left: the very end.
    drag(
        cx,
        Point::new(viewport.left() + px(2.0), viewport.bottom() + px(30.0)),
    );
    assert_eq!(selection(&view, cx), (Some(anchor), text.len()));
    drag(cx, Point::new(px(9000.0), px(9000.0)));
    assert_eq!(selection(&view, cx), (Some(anchor), text.len()));
    release(cx, Point::new(px(9000.0), px(9000.0)));
    assert_drag_released(&view, cx);
    assert_eq!(selected(&view, cx).as_deref(), Some("o two\ncharlie three"));
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn release_outside_the_editor_ends_the_drag(cx: &mut TestAppContext) {
    // The release used to be lost when it landed outside the editor, leaving
    // the selection following the pointer until the next click.
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let center = viewport.center();
    let outside = [
        Point::new(viewport.left() - px(60.0), center.y),
        Point::new(viewport.right() + px(60.0), center.y),
        Point::new(center.x, viewport.top() - px(60.0)),
        Point::new(center.x, viewport.bottom() + px(60.0)),
        Point::new(px(-500.0), px(-500.0)),
        Point::new(px(20_000.0), px(20_000.0)),
    ];
    for at in outside {
        view.update(cx, |editor, _| {
            editor.scroll_handle.set_offset(Point::default())
        });
        view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        let start = point_at(&view, cx, 3, 6);
        press(cx, start);
        drag_to(&view, cx, 4, 2);
        drag(cx, at);
        view.read_with(cx, |editor, _| assert!(editor.is_selecting));
        release(cx, at);
        assert_drag_released(&view, cx);
        assert!(selected(&view, cx).is_some(), "selection kept at {at:?}");
        assert_selection_frozen(&view, cx);
    }
}

#[gpui::test]
fn move_without_the_button_ends_a_stale_drag(cx: &mut TestAppContext) {
    // The release happened where the window never saw it (another app, a
    // system dialog). The next button-less move must not keep selecting.
    let (view, cx) = tall_editor(cx);
    let start = point_at(&view, cx, 2, 4);
    let end = point_at(&view, cx, 5, 8);
    press(cx, start);
    drag(cx, end);
    let dragged = selection(&view, cx);

    hover_to(&view, cx, 9, 1);
    assert_drag_released(&view, cx);
    assert_eq!(selection(&view, cx), dragged);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn duplicate_and_stray_releases_are_harmless(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let start = point_at(&view, cx, 2, 4);
    let end = point_at(&view, cx, 5, 8);
    // A release with no drag in progress.
    release(cx, end);
    assert_drag_released(&view, cx);

    press(cx, start);
    drag(cx, end);
    let dragged = selection(&view, cx);
    release(cx, end);
    release(cx, end);
    release(cx, Point::new(px(-50.0), px(-50.0)));
    assert_drag_released(&view, cx);
    assert_eq!(selection(&view, cx), dragged);

    // Other buttons do not end a left-button drag.
    press(cx, start);
    drag(cx, end);
    cx.simulate_mouse_up(end, MouseButton::Right, Modifiers::none());
    view.read_with(cx, |editor, _| assert!(editor.is_selecting));
    release(cx, end);
    assert_drag_released(&view, cx);
}

#[gpui::test]
fn escape_cancels_the_drag(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let start = point_at(&view, cx, 2, 4);
    press(cx, start);
    drag_to(&view, cx, 5, 8);
    drag(
        cx,
        Point::new(viewport.center().x, viewport.bottom() + px(80.0)),
    );
    advance(cx, Duration::from_millis(200));
    let dragged = selection(&view, cx);
    assert!(dragged.0.is_some());

    // Through the key binding, as the app delivers it.
    cx.update(|_, cx| cx.bind_keys([gpui::KeyBinding::new("escape", Dismiss, None)]));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_drag_released(&view, cx);
    // Escape clears a selection, mid-drag as at any other time; the caret
    // stays where the drag had taken it.
    let cancelled = (None, dragged.1);
    assert_eq!(selection(&view, cx), cancelled);
    let scroll = scroll_offset(&view, cx);
    // The button is still physically down; further moves do nothing.
    drag(
        cx,
        Point::new(viewport.center().x, viewport.bottom() + px(200.0)),
    );
    advance(cx, Duration::from_millis(400));
    assert_eq!(selection(&view, cx), cancelled);
    assert_eq!(scroll_offset(&view, cx), scroll);
}

#[gpui::test]
fn window_deactivation_ends_the_drag(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let start = point_at(&view, cx, 2, 4);
    press(cx, start);
    drag(
        cx,
        Point::new(viewport.center().x, viewport.bottom() + px(80.0)),
    );
    advance(cx, Duration::from_millis(200));
    view.read_with(cx, |editor, _| assert!(editor.is_selecting));

    cx.deactivate_window();
    advance(cx, Duration::from_millis(200));
    assert_drag_released(&view, cx);
    let (dragged, scroll) = (selection(&view, cx), scroll_offset(&view, cx));
    advance(cx, Duration::from_millis(500));
    assert_eq!(selection(&view, cx), dragged);
    assert_eq!(scroll_offset(&view, cx), scroll);
}

// ---- auto-scroll ----------------------------------------------------------

#[gpui::test]
fn holding_below_the_editor_scrolls_and_extends_without_moving(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let anchor = offset_of(&view, cx, 2, 4);
    let start = point_at(&view, cx, 2, 4);
    let below = Point::new(viewport.center().x, viewport.bottom() + px(60.0));
    press(cx, start);
    drag(cx, below);
    let (_, at_edge) = selection(&view, cx);
    assert_eq!(scroll_offset(&view, cx).y, px(0.0), "no jump on leaving");

    // The pointer stays put; the timer does the work.
    let mut last_scroll = px(0.0);
    let mut last_cursor = at_edge;
    for _ in 0..4 {
        advance(cx, Duration::from_millis(250));
        let scroll = scroll_offset(&view, cx).y;
        let (anchor_now, cursor) = selection(&view, cx);
        assert!(scroll < last_scroll, "kept scrolling down");
        assert!(cursor > last_cursor, "selection kept extending");
        assert_eq!(anchor_now, Some(anchor), "anchor never moves");
        view.read_with(cx, |editor, _| assert!(editor.drag_autoscroll.is_some()));
        (last_scroll, last_cursor) = (scroll, cursor);
    }

    // Release: scrolling stops at once and stays stopped.
    release(cx, below);
    assert_drag_released(&view, cx);
    assert_eq!(selection(&view, cx), (Some(anchor), last_cursor));
    advance(cx, Duration::from_millis(600));
    assert_eq!(scroll_offset(&view, cx).y, last_scroll);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn autoscroll_runs_to_the_document_end_and_back_to_its_start(cx: &mut TestAppContext) {
    let text = numbered_lines(400);
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let max = view.read_with(cx, |editor, _| editor.scroll_handle.max_offset());
    let anchor = offset_of(&view, cx, 3, 2);
    let start = point_at(&view, cx, 3, 2);
    press(cx, start);
    drag(
        cx,
        Point::new(viewport.center().x, viewport.bottom() + px(400.0)),
    );
    advance(cx, Duration::from_secs(20));
    assert_eq!(scroll_offset(&view, cx).y, -max.y, "clamped at the bottom");
    assert_eq!(selection(&view, cx), (Some(anchor), text.len()));
    advance(cx, Duration::from_secs(2));
    assert_eq!(scroll_offset(&view, cx).y, -max.y, "no overscroll");

    // Reverse without releasing: back up through the anchor to the top.
    drag(
        cx,
        Point::new(viewport.center().x, viewport.top() - px(400.0)),
    );
    advance(cx, Duration::from_secs(20));
    assert_eq!(scroll_offset(&view, cx).y, px(0.0), "clamped at the top");
    assert_eq!(selection(&view, cx), (Some(anchor), 0));
    release(
        cx,
        Point::new(viewport.center().x, viewport.top() - px(400.0)),
    );
    assert_drag_released(&view, cx);
    assert_eq!(
        selected(&view, cx).as_deref(),
        Some(&text[..anchor]),
        "everything from the document start to the anchor"
    );
}

#[gpui::test]
fn autoscroll_is_faster_the_farther_out_the_pointer_is(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let mut scrolled = Vec::new();
    for distance in [4.0, 60.0, 200.0] {
        view.update(cx, |editor, cx| {
            editor.scroll_handle.set_offset(Point::default());
            cx.notify();
        });
        cx.run_until_parked();
        let start = point_at(&view, cx, 2, 4);
        let out = Point::new(viewport.center().x, viewport.bottom() + px(distance));
        press(cx, start);
        drag(cx, out);
        advance(cx, Duration::from_millis(500));
        release(cx, out);
        scrolled.push(-f32::from(scroll_offset(&view, cx).y));
    }
    assert!(scrolled[0] > 0.0, "{scrolled:?}");
    assert!(scrolled[1] > scrolled[0] * 2.0, "{scrolled:?}");
    assert!(scrolled[2] > scrolled[1] * 2.0, "{scrolled:?}");
    // Near the edge it is a crawl: a few lines in half a second, not pages.
    let line_height = view.read_with(cx, |editor, _| f32::from(editor.line_height));
    assert!(scrolled[0] < line_height * 6.0, "{scrolled:?}");
}

#[gpui::test]
fn autoscroll_stops_when_the_pointer_returns_inside(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let viewport = viewport(&view, cx);
    let anchor = offset_of(&view, cx, 2, 4);
    let start = point_at(&view, cx, 2, 4);
    press(cx, start);
    drag(
        cx,
        Point::new(viewport.center().x, viewport.bottom() + px(120.0)),
    );
    advance(cx, Duration::from_millis(400));
    assert!(scroll_offset(&view, cx).y < px(0.0));

    let inside = viewport.center();
    drag(cx, inside);
    view.read_with(cx, |editor, _| {
        assert!(editor.is_selecting);
        assert!(
            editor.drag_autoscroll.is_none(),
            "timer cancelled on re-entry"
        );
    });
    let scroll = scroll_offset(&view, cx);
    let expected = view.read_with(cx, |editor, _| editor.byte_offset_for_position(inside));
    assert_eq!(selection(&view, cx), (Some(anchor), expected.unwrap()));
    advance(cx, Duration::from_millis(500));
    assert_eq!(scroll_offset(&view, cx), scroll);

    // Out the top, back in, out the bottom: still one timer at a time.
    drag(
        cx,
        Point::new(viewport.center().x, viewport.top() - px(120.0)),
    );
    advance(cx, Duration::from_millis(100));
    assert!(scroll_offset(&view, cx).y > scroll.y, "reversed upward");
    drag(cx, inside);
    drag(
        cx,
        Point::new(viewport.center().x, viewport.bottom() + px(120.0)),
    );
    view.read_with(cx, |editor, _| assert!(editor.drag_autoscroll.is_some()));
    release(cx, inside);
    assert_drag_released(&view, cx);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn autoscroll_follows_long_lines_horizontally(cx: &mut TestAppContext) {
    let long = format!("SELECT '{}' AS wide;", "x".repeat(3000));
    let text = format!("{long}\n{long}\n{long}");
    let (view, cx) = editor_with(cx, &text);
    let viewport = viewport(&view, cx);
    let max = view.read_with(cx, |editor, _| editor.scroll_handle.max_offset());
    assert!(max.x > px(0.0));
    let anchor = offset_of(&view, cx, 0, 3);
    let start = point_at(&view, cx, 0, 3);
    let y = point_at(&view, cx, 1, 0).y;
    let right = Point::new(viewport.right() + px(150.0), y);
    press(cx, start);
    drag(cx, right);
    let (_, at_edge) = selection(&view, cx);
    advance(cx, Duration::from_millis(500));
    let scroll = scroll_offset(&view, cx);
    assert!(scroll.x < px(0.0), "scrolled right");
    assert_eq!(scroll.y, px(0.0), "and only right");
    let (anchor_now, cursor) = selection(&view, cx);
    assert_eq!(anchor_now, Some(anchor));
    assert!(cursor > at_edge, "selection followed the scroll");
    assert!(
        cursor < offset_of(&view, cx, 2, 0),
        "still on the second line"
    );

    advance(cx, Duration::from_secs(30));
    assert_eq!(scroll_offset(&view, cx).x, -max.x, "clamped at the right");
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 2, 0) - 1)
    );

    // And back to the left edge.
    drag(cx, Point::new(viewport.left() - px(150.0), y));
    advance(cx, Duration::from_secs(30));
    assert_eq!(scroll_offset(&view, cx).x, px(0.0));
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 1, 0))
    );
    release(cx, Point::new(viewport.left() - px(150.0), y));
    assert_drag_released(&view, cx);
}

#[gpui::test]
fn wheel_scroll_during_a_drag_reselects_under_the_stationary_pointer(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let anchor = offset_of(&view, cx, 2, 4);
    let start = point_at(&view, cx, 2, 4);
    let held = point_at(&view, cx, 6, 10);
    press(cx, start);
    drag(cx, held);
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 6, 10))
    );
    let line_height = view.read_with(cx, |editor, _| editor.line_height);
    view.update(cx, |editor, cx| {
        editor
            .scroll_handle
            .set_offset(Point::new(px(0.0), -line_height * 10.0));
        cx.notify();
    });
    cx.run_until_parked();
    // Ten lines scrolled by under the pointer; no mouse move was needed.
    assert_eq!(
        selection(&view, cx),
        (Some(anchor), offset_of(&view, cx, 16, 10))
    );
    release(cx, held);
    assert_drag_released(&view, cx);
}

// ---- word, line and column drags ------------------------------------------

#[gpui::test]
fn double_click_drag_extends_by_word(cx: &mut TestAppContext) {
    let text = "alpha bravo charlie\ndelta echo foxtrot\ngolf hotel india";
    let (view, cx) = editor_with(cx, text);
    let on_echo = point_at(&view, cx, 1, 8);
    press(cx, on_echo);
    release(cx, on_echo);
    press_with_count(cx, on_echo, 2);
    assert_eq!(selected(&view, cx).as_deref(), Some("echo"));
    view.read_with(cx, |editor, _| assert!(editor.is_selecting));

    // Wobbling inside the word keeps the word.
    drag_to(&view, cx, 1, 7);
    assert_eq!(selected(&view, cx).as_deref(), Some("echo"));
    // Forward: whole words are added as the pointer enters them.
    drag_to(&view, cx, 1, 13);
    assert_eq!(selected(&view, cx).as_deref(), Some("echo foxtrot"));
    drag_to(&view, cx, 2, 6);
    assert_eq!(
        selected(&view, cx).as_deref(),
        Some("echo foxtrot\ngolf hotel")
    );
    // Past the end of a line: up to the line break, not through it.
    let viewport = viewport(&view, cx);
    let y = point_at(&view, cx, 1, 0).y;
    drag(cx, Point::new(viewport.right() + px(50.0), y));
    assert_eq!(selected(&view, cx).as_deref(), Some("echo foxtrot"));
    let y = point_at(&view, cx, 0, 0).y;
    drag(cx, Point::new(viewport.right() + px(50.0), y));
    assert_eq!(selected(&view, cx).as_deref(), Some("\ndelta echo"));
    // Backward past the origin: it stays selected, the other side grows.
    drag_to(&view, cx, 0, 8);
    assert_eq!(
        selected(&view, cx).as_deref(),
        Some("bravo charlie\ndelta echo")
    );
    let cursor = selection(&view, cx).1;
    assert_eq!(
        cursor,
        text.find("bravo").unwrap(),
        "caret at the moving end"
    );
    release_to(&view, cx, 0, 8);
    assert_drag_released(&view, cx);
    assert_eq!(
        selected(&view, cx).as_deref(),
        Some("bravo charlie\ndelta echo")
    );
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn double_click_without_dragging_selects_just_the_word(cx: &mut TestAppContext) {
    let (view, cx) = editor_with(cx, "alpha bravo charlie");
    let at = point_at(&view, cx, 0, 8);
    press(cx, at);
    release(cx, at);
    press_with_count(cx, at, 2);
    release(cx, at);
    assert_eq!(selected(&view, cx).as_deref(), Some("bravo"));
    assert_drag_released(&view, cx);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn triple_click_drag_extends_by_line(cx: &mut TestAppContext) {
    let text = "line zero\nline one\nline two\nline three\nline four";
    let (view, cx) = editor_with(cx, text);
    let at = point_at(&view, cx, 2, 5);
    press(cx, at);
    release(cx, at);
    press_with_count(cx, at, 2);
    release(cx, at);
    press_with_count(cx, at, 3);
    assert_eq!(selected(&view, cx).as_deref(), Some("line two\n"));
    view.read_with(cx, |editor, _| assert!(editor.is_selecting));

    drag_to(&view, cx, 2, 1);
    assert_eq!(selected(&view, cx).as_deref(), Some("line two\n"));
    drag_to(&view, cx, 3, 2);
    assert_eq!(
        selected(&view, cx).as_deref(),
        Some("line two\nline three\n")
    );
    // The last line has no newline to take.
    drag_to(&view, cx, 4, 0);
    assert_eq!(
        selected(&view, cx).as_deref(),
        Some("line two\nline three\nline four")
    );
    drag_to(&view, cx, 0, 6);
    assert_eq!(
        selected(&view, cx).as_deref(),
        Some("line zero\nline one\nline two\n")
    );
    assert_eq!(selection(&view, cx).1, 0);
    release_to(&view, cx, 0, 6);
    assert_drag_released(&view, cx);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn alt_drag_makes_a_column_selection_that_ends_on_release(cx: &mut TestAppContext) {
    let (view, cx) = editor_with(cx, "abcdef\nabcdef\nabcdef\nabcdef");
    let alt = Modifiers {
        alt: true,
        ..Default::default()
    };
    let start = point_at(&view, cx, 0, 1);
    let end = point_at(&view, cx, 2, 4);
    cx.simulate_mouse_down(start, MouseButton::Left, alt);
    cx.simulate_mouse_move(end, MouseButton::Left, alt);
    view.read_with(cx, |editor, _| {
        assert_eq!(editor.extra_cursors.len(), 2, "one caret per row");
        assert!(editor.extra_cursors.iter().all(|c| c.anchor.is_some()));
        assert!(editor.rectangular_anchor.is_some());
    });
    cx.simulate_mouse_up(end, MouseButton::Left, alt);
    assert_drag_released(&view, cx);
    view.read_with(cx, |editor, _| assert_eq!(editor.extra_cursors.len(), 2));
    let cursors = view.read_with(cx, |editor, _| editor.extra_cursors.len());
    hover_to(&view, cx, 3, 5);
    view.read_with(cx, |editor, _| {
        assert_eq!(editor.extra_cursors.len(), cursors)
    });
}

// ---- documents and settings -----------------------------------------------

#[gpui::test]
fn drags_in_empty_and_single_line_documents(cx: &mut TestAppContext) {
    let (view, cx) = editor_with(cx, "");
    let viewport = viewport(&view, cx);
    press(cx, viewport.center());
    for at in [
        Point::new(px(-100.0), px(-100.0)),
        Point::new(px(9000.0), px(9000.0)),
        viewport.center(),
    ] {
        drag(cx, at);
        assert_eq!(selection(&view, cx), (None, 0));
    }
    advance(cx, Duration::from_millis(300));
    release(cx, viewport.center());
    assert_drag_released(&view, cx);

    view.update(cx, |editor, cx| editor.set_text("SELECT 1;", cx));
    cx.run_until_parked();
    let start = point_at(&view, cx, 0, 3);
    press(cx, start);
    drag(cx, Point::new(px(9000.0), viewport.bottom() + px(50.0)));
    assert_eq!(selected(&view, cx).as_deref(), Some("ECT 1;"));
    drag(cx, Point::new(px(-100.0), viewport.top() - px(50.0)));
    assert_eq!(selected(&view, cx).as_deref(), Some("SEL"));
    release(cx, Point::new(px(-100.0), viewport.top() - px(50.0)));
    assert_drag_released(&view, cx);
}

#[gpui::test]
fn drag_over_multibyte_text_stays_on_character_boundaries(cx: &mut TestAppContext) {
    let text = "SELECT 'héllo wörld' AS a;\nSELECT '日本語テキスト' AS b;\nSELECT '👩‍👩‍👧 🎉 x' AS c;\n\tSELECT 4;";
    let (view, cx) = editor_with(cx, text);
    let viewport = viewport(&view, cx);
    let bounds = view.read_with(cx, |editor, _| editor.last_bounds.unwrap());
    let (line_height, gutter) = view.read_with(cx, |editor, _| {
        (editor.line_height, editor.line_number_width)
    });
    let first = point_at(&view, cx, 0, 0);
    press(cx, first);
    for line in 0..4 {
        let y = bounds.origin.y + line_height * (line as f32 + 0.5);
        for step in 0..120 {
            let x = bounds.origin.x + gutter + px(step as f32 * 3.0);
            drag(cx, Point::new(x, y));
            let (_, cursor) = selection(&view, cx);
            assert!(
                text.is_char_boundary(cursor),
                "offset {cursor} splits a character"
            );
            if let Some(selected) = selected(&view, cx) {
                assert_eq!(selected, text[..cursor]);
            }
        }
    }
    drag(
        cx,
        Point::new(viewport.right() + px(50.0), viewport.bottom() + px(50.0)),
    );
    assert_eq!(selected(&view, cx).as_deref(), Some(text));
    release(cx, viewport.center());
    assert_drag_released(&view, cx);
}

#[gpui::test]
fn drag_still_maps_correctly_after_a_font_size_change(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    for size in [9.0, 22.0] {
        view.update(cx, |editor, cx| {
            editor.set_font(&Theme::editor_font_family(), size, cx);
        });
        cx.run_until_parked();
        let viewport = viewport(&view, cx);
        let start = point_at(&view, cx, 1, 5);
        let end = point_at(&view, cx, 4, 12);
        press(cx, start);
        drag(cx, end);
        assert_eq!(
            selection(&view, cx),
            (
                Some(offset_of(&view, cx, 1, 5)),
                offset_of(&view, cx, 4, 12)
            ),
            "at {size}pt"
        );
        let y = point_at(&view, cx, 3, 0).y;
        drag(cx, Point::new(viewport.right() + px(80.0), y));
        assert_eq!(selection(&view, cx).1, offset_of(&view, cx, 4, 0) - 1);
        release(cx, Point::new(viewport.right() + px(80.0), y));
        assert_drag_released(&view, cx);
    }
}

#[gpui::test]
fn drag_survives_a_window_resize(cx: &mut TestAppContext) {
    let (view, cx) = tall_editor(cx);
    let anchor = offset_of(&view, cx, 2, 4);
    let start = point_at(&view, cx, 2, 4);
    press(cx, start);
    drag_to(&view, cx, 5, 8);
    cx.simulate_resize(gpui::size(px(700.0), px(420.0)));
    cx.run_until_parked();
    view.read_with(cx, |editor, _| assert!(editor.is_selecting));
    let viewport = viewport(&view, cx);
    let below = Point::new(viewport.center().x, viewport.bottom() + px(100.0));
    drag(cx, below);
    advance(cx, Duration::from_millis(400));
    assert!(
        scroll_offset(&view, cx).y < px(0.0),
        "new viewport edge used"
    );
    assert_eq!(selection(&view, cx).0, Some(anchor));
    release(cx, below);
    assert_drag_released(&view, cx);
    assert_selection_frozen(&view, cx);
}

#[gpui::test]
fn autoscroll_tick_matches_a_display_frame(_cx: &mut TestAppContext) {
    assert!(DRAG_AUTOSCROLL_TICK <= Duration::from_millis(17));
    assert!(DRAG_AUTOSCROLL_TICK >= Duration::from_millis(8));
}
