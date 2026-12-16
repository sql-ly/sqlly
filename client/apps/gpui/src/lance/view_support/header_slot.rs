//! Whole-point slots for tool header rows.
//!
//! A header row that centres its children (`items_center`) takes the height
//! of its tallest child. When that child is an odd number of points tall (a
//! two-line title, a status line that wraps), a 30-point button centred
//! beside it starts on a half point, and a 2x-to-1x reduction of the window
//! blurs its edge (see `lance::theme`). Instead, the row aligns its
//! children to the top and puts each in a slot of the same even height, so
//! every control centres on a whole point whatever the text beside it does.

use gpui::{AnyElement, IntoElement, ParentElement as _, Styled as _, div, px};

use crate::lance::theme::Theme;

/// The smallest slot a normal-size button (30 points) centres in on a
/// whole point.
pub(in crate::lance) const HEADER_SLOT_HEIGHT: f32 = 32.0;

/// gpui's line box for text of `size` points: the golden ratio times the
/// size, snapped to a Retina half point.
pub(in crate::lance) fn text_line_box(size: f32) -> f32 {
    (size * std::f32::consts::GOLDEN_RATIO * 2.0).round() / 2.0
}

/// `child` centred vertically in a slot at least `height` points tall; a
/// child that wraps taller grows the slot downwards, not the row's other
/// slots.
pub(in crate::lance) fn header_slot(height: f32, child: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_h(px(height))
        .child(child)
}

/// [`super::tab_bar_status`] in a header slot: its lines centre in a slot
/// at least `height` points tall and grow it downwards when they wrap.
pub(in crate::lance) fn tab_bar_status_slot(
    height: f32,
    lines: impl IntoIterator<Item = AnyElement>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_end()
        .justify_center()
        .min_h(px(height))
        .flex_shrink_0()
        .max_w(gpui::relative(0.6))
        .text_size(px(Theme::font_size_ratio(0.85)))
        .children(lines)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_line_boxes_snap_to_half_points() {
        assert_eq!(text_line_box(10.0), 16.0);
        assert_eq!(text_line_box(14.0), 22.5);
    }
}
