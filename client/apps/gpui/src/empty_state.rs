//! Shared empty-state block for the main shell: a glyph in a small muted
//! rounded square, a semibold title, one dim line of description and a
//! single outline button for the primary action.

use gpui::{FontWeight, ParentElement, Styled, div, px};
use gpui_component::button::Button;
use gpui_component::{Icon, Sizable as _};

use crate::icon_catalog::AppIcon;
use crate::theme::Theme;

/// Side of the muted icon square, before UI scale.
pub const ICON_TILE: f32 = 40.0;

/// Center the icon / title / description / action column in its parent.
/// `action` is styled `.outline()` here so every caller gets the same button.
pub fn render(
    icon: AppIcon,
    title: impl Into<gpui::SharedString>,
    description: impl Into<gpui::SharedString>,
    action: Button,
) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .font(Theme::ui_font())
        .child(
            div()
                .w(px(s(ICON_TILE)))
                .h(px(s(ICON_TILE)))
                .rounded(px(s(8.0)))
                .bg(Theme::row_hover())
                .flex()
                .items_center()
                .justify_center()
                .text_color(Theme::text_dim())
                .child(Icon::empty().path(icon.path()).size(px(s(20.0)))),
        )
        .child(
            div()
                .mt(px(s(14.0)))
                .text_size(px(Theme::font_size()))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(Theme::text())
                .child(title.into()),
        )
        .child(
            div()
                .mt(px(s(4.0)))
                .text_size(px(Theme::font_size_ratio(0.92)))
                .text_color(Theme::text_dim())
                .child(description.into()),
        )
        .child(div().mt(px(s(14.0))).child(action.outline().small()))
}
