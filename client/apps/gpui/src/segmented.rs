//! shadcn-style segmented control: a rounded muted track holding segments,
//! where the active segment is a raised pill on the canvas colour.
//!
//! [`segmented_control`] builds a whole switcher from `(value, label)` pairs.
//! Callers with richer segments (extra buttons, context menus) compose
//! [`segmented_track`] and [`segment_shell`] directly.

use gpui::{
    App, BoxShadow, ElementId, FontWeight, MouseButton, Window, div, point, prelude::*, px,
};

use crate::theme::Theme;

/// The muted rounded container segments sit in (~3px inner padding).
pub fn segmented_track() -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_shrink_0()
        .gap(px(s(2.0)))
        .p(px(s(3.0)))
        .rounded(px(s(6.0)))
        .bg(Theme::row_hover())
}

/// One segment. Active: raised pill (canvas fill, hairline border, small
/// shadow). Inactive: dim text that brightens on hover.
pub fn segment_shell(id: impl Into<ElementId>, is_active: bool) -> gpui::Stateful<gpui::Div> {
    let s = Theme::scaled;
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .h(px(s(22.0)))
        .px(px(s(10.0)))
        .rounded(px(s(4.0)))
        .border_1()
        .cursor_pointer()
        .font(Theme::ui_font())
        .text_size(px(Theme::font_size_ratio(0.9)))
        .font_weight(if is_active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .map(|d| {
            if is_active {
                d.bg(Theme::bg())
                    .border_color(Theme::border())
                    .text_color(Theme::text())
                    .shadow(vec![BoxShadow {
                        color: gpui::black().opacity(0.08),
                        offset: point(px(0.0), px(1.0)),
                        blur_radius: px(2.0),
                        spread_radius: px(0.0),
                        inset: false,
                    }])
            } else {
                d.border_color(gpui::transparent_black())
                    .text_color(Theme::text_dim())
                    .hover(|st| st.text_color(Theme::text()))
            }
        })
}

/// A complete segmented switcher over `items`, highlighting `selected`.
pub fn segmented_control<T: Copy + PartialEq + 'static, L: Into<String>>(
    id: &'static str,
    items: impl IntoIterator<Item = (T, L)>,
    selected: T,
    on_select: impl Fn(T, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let on_select = std::rc::Rc::new(on_select);
    segmented_track()
        .id(id)
        .children(items.into_iter().enumerate().map(|(i, (value, label))| {
            let on_select = on_select.clone();
            segment_shell(
                ElementId::NamedInteger(id.into(), i as u64),
                value == selected,
            )
            .child(label.into())
            .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                on_select(value, window, cx);
            })
        }))
}
