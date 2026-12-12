//! Extent X-ray error states: the app's own words for a denied,
//! unsupported or failed command, and the server's message under them.

use super::*;

impl ExtentXrayView {
    /// The server's own text under an error: mono, clamped to three lines
    /// with Show More, and copyable for a ticket.
    pub(super) fn server_message(
        &self,
        which: Request,
        message: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let message = message.trim();
        if message.is_empty() {
            return None;
        }
        let s = Theme::scaled;
        let slot = which as usize;
        let expanded = self.server_expanded[slot];
        let long = message_is_long(message);
        let copy = message.to_string();
        let request_id = model::client_request_id(message);
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .child(
                    div()
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .when(long && !expanded, |d| d.line_clamp(3))
                        .child(message.to_string()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(s(4.0)))
                        .when(long, |d| {
                            d.child(
                                Button::new(("extent-xray-server-more", slot))
                                    .xsmall()
                                    .ghost()
                                    .label(localization::text(if expanded {
                                        "extent_xray.summary.server_show_less_button"
                                    } else {
                                        "extent_xray.summary.server_show_more_button"
                                    }))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.server_expanded[slot] = !this.server_expanded[slot];
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            Button::new(("extent-xray-server-copy", slot))
                                .xsmall()
                                .ghost()
                                .icon(IconName::Copy)
                                .label(localization::text("extent_xray.summary.server_copy_button"))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                })),
                        ),
                )
                // Support asks for the request id first; it can sit deep in
                // a clamped message.
                .children(request_id.map(|id| {
                    let copy_id = id.clone();
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(s(6.0)))
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(localization::text(
                            "extent_xray.summary.client_request_id_label",
                        ))
                        .child(
                            div()
                                .font_family(Theme::editor_font_family())
                                .text_color(Theme::text())
                                .child(id),
                        )
                        .child(
                            Button::new(("extent-xray-request-id-copy", slot))
                                .xsmall()
                                .ghost()
                                .icon(IconName::Copy)
                                .label(localization::text(
                                    "extent_xray.summary.copy_request_id_button",
                                ))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_id.clone(),
                                    ));
                                })),
                        )
                }))
                .into_any_element(),
        )
    }

    /// The error state of one request: what went wrong in the app's words,
    /// then the server's own message. Denied, unsupported and failed look
    /// the same for both requests; only the wording differs.
    pub(super) fn fetch_error(
        &self,
        which: Request,
        error: &FetchError,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (icon, color, message) = match error {
            FetchError::Denied(m) => (IconName::Ban, Theme::error(), m),
            FetchError::Unsupported(m) => (IconName::CircleAlert, Theme::warning(), m),
            FetchError::Failed(m) => (IconName::CircleX, Theme::error(), m),
        };
        let (title, body) = match (which, error) {
            (Request::Details, FetchError::Denied(_)) => (
                localization::text("extent_xray.summary.denied_title"),
                localization::text("extent_xray.summary.denied_body"),
            ),
            (Request::Details, FetchError::Unsupported(_)) => (
                localization::text("extent_xray.summary.unsupported_title"),
                localization::text("extent_xray.summary.unsupported_body"),
            ),
            (Request::Details, FetchError::Failed(_)) => (
                localization::text("extent_xray.summary.failed_title"),
                localization::text("extent_xray.summary.failed_body"),
            ),
            (Request::Extents, FetchError::Denied(_)) => (
                localization::text("extent_xray.extents.denied_title"),
                localization::text("extent_xray.extents.denied_body"),
            ),
            (Request::Extents, FetchError::Unsupported(_)) => (
                localization::text("extent_xray.extents.unsupported_title"),
                localization::text("extent_xray.extents.unsupported_body"),
            ),
            (Request::Extents, FetchError::Failed(_)) => (
                localization::text("extent_xray.extents.failed_title"),
                localization::text("extent_xray.extents.failed_body"),
            ),
        };
        state_block(
            icon,
            color,
            title,
            body,
            self.server_message(which, message, cx),
        )
    }
}

/// A server message worth clamping: more than three lines, or long enough
/// to wrap past three at a typical width.
fn message_is_long(message: &str) -> bool {
    message.lines().count() > 3 || message.chars().count() > 280
}
