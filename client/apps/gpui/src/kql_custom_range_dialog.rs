//! Custom… on a Kusto tab's time range chip: two UTC bounds typed as
//! ISO-8601, validated before the chip writes a `between` filter.

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, prelude::*, px,
};
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_lang::kql::format::TimeRange;

use crate::dialog::{Dialog, DialogFrame};
use crate::kql_productivity::{CustomRangeError, custom_range, custom_range_preview};
use crate::theme::Theme;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KqlCustomRangeEvent {
    Apply(TimeRange),
    Dismissed,
}

impl EventEmitter<KqlCustomRangeEvent> for KqlCustomRangeDialog {}

pub struct KqlCustomRangeDialog {
    from_input: Entity<InputState>,
    to_input: Entity<InputState>,
    from: String,
    to: String,
    /// The time column the filter is written on, for the preview line.
    column: String,
    error: Option<CustomRangeError>,
    focus_handle: FocusHandle,
    focus_requested: bool,
    frame: DialogFrame,
    _subscriptions: Vec<Subscription>,
}

impl gpui::Focusable for KqlCustomRangeDialog {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl KqlCustomRangeDialog {
    /// `current` pre-fills both bounds when the query already has a custom
    /// range; otherwise they start at the last 24 hours (UTC). `column` is
    /// the time column the filter goes on.
    pub fn new(
        current: Option<(String, String)>,
        column: String,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let (from, to) = current
            .unwrap_or_else(|| crate::kql_productivity::default_custom_bounds(chrono::Utc::now()));
        let make = |value: &str, window: &mut Window, cx: &mut gpui::Context<Self>| {
            let value = value.to_string();
            cx.new(|cx| {
                let placeholder = crate::localization::input_placeholder(
                    window,
                    cx,
                    "kql_pack.custom_range.bound_placeholder",
                );
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let from_input = make(&from, window, cx);
        let to_input = make(&to, window, cx);
        let mut subs = Vec::new();
        for (input, is_from) in [(&from_input, true), (&to_input, false)] {
            subs.push(cx.subscribe_in(
                input,
                window,
                move |this: &mut Self, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        let value = input.read(cx).value().to_string();
                        if is_from {
                            this.from = value;
                        } else {
                            this.to = value;
                        }
                        this.error = None;
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.submit(cx),
                    _ => {}
                },
            ));
        }
        Self {
            from_input,
            to_input,
            from,
            to,
            column,
            error: None,
            focus_handle: cx.focus_handle(),
            focus_requested: false,
            frame: DialogFrame::new_auto(Theme::scaled(420.0)),
            _subscriptions: subs,
        }
    }

    fn submit(&mut self, cx: &mut gpui::Context<Self>) {
        match custom_range(&self.from, &self.to) {
            Ok(range) => cx.emit(KqlCustomRangeEvent::Apply(range)),
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    fn close(&mut self, cx: &mut gpui::Context<Self>) {
        cx.emit(KqlCustomRangeEvent::Dismissed);
    }

    fn error_text(error: &CustomRangeError) -> String {
        match error {
            CustomRangeError::From => {
                crate::localization::text("kql_pack.custom_range.invalid_from")
            }
            CustomRangeError::To => crate::localization::text("kql_pack.custom_range.invalid_to"),
            CustomRangeError::Order => {
                crate::localization::text("kql_pack.custom_range.invalid_order")
            }
        }
        .to_string()
    }
}

impl Render for KqlCustomRangeDialog {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        if !self.focus_requested {
            self.focus_requested = true;
            self.from_input
                .update(cx, |state, cx| state.focus(window, cx));
        }
        let s = Theme::scaled;
        let field = |label: String, control: gpui::AnyElement| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .child(
                    div()
                        .w(px(s(78.0)))
                        .flex_shrink_0()
                        .text_size(px(Theme::font_size_ratio(0.87)))
                        .text_color(Theme::text_dim())
                        .child(label),
                )
                .child(div().flex_1().min_w(px(0.0)).child(control))
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(field(
                crate::localization::text("kql_pack.custom_range.from_label").to_string(),
                Input::new(&self.from_input).into_any_element(),
            ))
            .child(field(
                crate::localization::text("kql_pack.custom_range.to_label").to_string(),
                Input::new(&self.to_input).into_any_element(),
            ))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("kql_pack.custom_range.help")),
            )
            // The stage Apply will write, in the editor's font, while both
            // bounds parse; it disappears instead of showing a stale filter.
            .children(
                custom_range_preview(&self.column, &self.from, &self.to).map(|preview| {
                    div()
                        .id("kql-custom-range-preview")
                        .px(px(s(8.0)))
                        .py(px(s(4.0)))
                        .rounded(px(s(4.0)))
                        .border_1()
                        .border_color(Theme::border())
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.87)))
                        .text_color(Theme::text())
                        .overflow_x_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(preview)
                }),
            );
        let error = self.error.as_ref().map(|e| {
            div()
                .text_size(px(Theme::font_size_ratio(0.80)))
                .text_color(Theme::error())
                .child(Self::error_text(e))
                .into_any_element()
        });
        let focus_handle = self.focus_handle.clone();
        Dialog::new("kql-custom-range-dialog", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("kql_pack.custom_range.title"))
            .key_context("KqlCustomRangeDialog")
            .track_focus(&focus_handle)
            .use_default_close(false)
            .on_close(|this, _window, cx| this.close(cx))
            .child(body)
            .children_body(error)
            .button(
                Button::new("kql-custom-range-cancel")
                    .label(crate::localization::text(
                        "kql_pack.custom_range.cancel_button",
                    ))
                    .on_click(cx.listener(|this, _, _window, cx| this.close(cx))),
            )
            .button(
                Button::new("kql-custom-range-apply")
                    .label(crate::localization::text(
                        "kql_pack.custom_range.apply_button",
                    ))
                    .outline()
                    .on_click(cx.listener(|this, _, _window, cx| this.submit(cx))),
            )
            .build(self, window, cx)
    }
}
