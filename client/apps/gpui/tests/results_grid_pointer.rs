//! Pointer behaviour of the results grid (`sqlly-datatable`) as SQLly ships
//! it: a lost mouse-up must not leave a selection rectangle chasing the
//! pointer, and the horizontal scrollbar must stay usable with no hover
//! or overlay fade involved.

use gpui::{MouseButton, TestAppContext, point, px};
use sqlly_datatable::{CellValue, Column, ColumnKind, GridData, SqllyDataTable};

fn grid(columns: usize, rows: usize) -> GridData {
    GridData::new(
        (0..columns)
            .map(|c| Column::new(format!("col_{c}"), ColumnKind::Text, 150.0))
            .collect(),
        (0..rows)
            .map(|r| {
                (0..columns)
                    .map(|c| CellValue::Text(format!("r{r}c{c}")))
                    .collect()
            })
            .collect(),
    )
    .expect("rectangular data")
}

// https://github.com/dbgate/dbgate/issues/1031
#[gpui::test]
fn a_lost_mouse_up_does_not_leave_the_selection_rectangle_following_the_pointer(
    cx: &mut TestAppContext,
) {
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(grid(4, 50)).build(cx));
    cx.run_until_parked();

    view.update(cx, |table, cx| {
        table.state.update(cx, |state, _cx| {
            let row_h = state.row_height;
            let top = state.header_height + row_h * 2.5;
            let start = point(px(state.row_header_width + 40.0), px(top));
            state.handle_mouse_down(start, false);
            state.handle_mouse_move(
                point(px(state.row_header_width + 340.0), px(top + row_h * 4.0)),
                Some(MouseButton::Left),
            );
            assert!(state.is_dragging, "a real drag is under way");
            assert!(state.drag_screen_rect().is_some());

            // The mouse-up landed on an overlay (a modal editor, a menu) and
            // never reached the grid. Moving with no button held ends it.
            state.handle_mouse_move(
                point(px(state.row_header_width + 200.0), px(top + row_h * 8.0)),
                None,
            );
            assert!(!state.is_dragging);
            assert!(state.drag_screen_rect().is_none());
            for step in 0..5 {
                let y = top + row_h * (10.0 + step as f32);
                state.handle_mouse_move(point(px(state.row_header_width + 60.0), px(y)), None);
                assert!(!state.is_dragging, "step {step}");
                assert!(state.drag_screen_rect().is_none(), "step {step}");
            }
        });
    });
}

// https://github.com/jakob/Postico/issues/835
#[gpui::test]
fn horizontal_scrollbar_responds_without_any_hover_first(cx: &mut TestAppContext) {
    let (view, cx) =
        cx.add_window_view(|_window, cx| SqllyDataTable::builder(grid(40, 20)).build(cx));
    cx.run_until_parked();

    view.update(cx, |table, cx| {
        table.state.update(cx, |state, _cx| {
            let width = f32::from(state.bounds.size.width);
            let height = f32::from(state.bounds.size.height);
            assert!(width > 0.0 && height > 0.0, "the grid was laid out");
            assert!(40.0 * 150.0 > width, "content overflows horizontally");
            assert_eq!(f32::from(state.scroll_handle.offset().x), 0.0);

            // Straight to the bottom strip, no hover beforehand: the bar is
            // there and takes the click.
            let bar = point(px(width * 0.75), px(height - 3.0));
            state.handle_mouse_down(bar, false);
            state.handle_mouse_up();
            let after_click = f32::from(state.scroll_handle.offset().x).abs();
            assert!(after_click > 0.0, "the horizontal bar did not scroll");

            // Hovering over and away from it changes nothing about it.
            state.handle_mouse_move(bar, None);
            state.handle_mouse_move(point(px(10.0), px(10.0)), None);
            let left = point(px(state.row_header_width + 2.0), px(height - 3.0));
            state.handle_mouse_down(left, false);
            state.handle_mouse_up();
            assert!(
                f32::from(state.scroll_handle.offset().x).abs() < after_click,
                "the bar stayed clickable after hover"
            );
        });
    });
}
