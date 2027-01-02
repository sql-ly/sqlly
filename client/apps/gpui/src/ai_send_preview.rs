//! Shows a request to an AI model before it is sent: where it goes, which
//! model, and the exact body. Closing the window sends nothing.

use futures::StreamExt as _;
use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, FocusHandle, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Textarea, TextareaState};
use sqlly_ai::outbound::{Answer, NotSent, Preview, take_previews};
use sqlly_services::ai_privacy::{describe, readable};

use crate::localization;
use crate::theme::Theme;

/// Show every request that waits for an answer, one window each.
pub fn install(cx: &mut App) {
    let mut previews = take_previews();
    cx.spawn(async move |cx| {
        while let Some(preview) = previews.next().await {
            // A window that cannot open drops the preview, which sends nothing.
            cx.update(|cx| open(preview, cx));
        }
    })
    .detach();
}

/// `message` with the reason why a request was not sent in the language of the
/// app. The reason travels as English text inside the provider's error.
pub fn in_app_language(mut message: String) -> String {
    for (why, key) in [
        (NotSent::Offline, "workbench.privacy.stopped_offline"),
        (
            NotSent::OfflineCloudModel,
            "workbench.privacy.not_sent_cloud_model",
        ),
        (NotSent::Declined, "workbench.privacy.not_sent_declined"),
        (NotSent::Paused, "workbench.privacy.not_sent_paused"),
    ] {
        let english = why.to_string();
        if message.contains(&english) {
            message = message.replace(&english, &localization::text(key));
        }
    }
    message
}

fn open(preview: Preview, cx: &mut App) {
    if preview.is_abandoned() {
        return;
    }
    let bounds = Bounds::centered(None, size(px(720.), px(620.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(localization::text(
                "workbench.privacy.review_title",
            ))),
            ..Default::default()
        }),
        app_id: Some(crate::about::APP_ID.into()),
        ..Default::default()
    };
    let opened = cx.open_window(options, |window, cx| {
        localization::register_window_title_key(
            window.window_handle(),
            "workbench.privacy.review_title",
        );
        let view = cx.new(|cx| SendPreview::new(preview, window, cx));
        cx.new(|cx| gpui_component::Root::new(view, window, cx))
    });
    if let Err(error) = opened {
        tracing::warn!(%error, "could not show an AI request, so it was not sent");
    }
}

struct SendPreview {
    /// Taken by the answer. Dropped with the window otherwise.
    preview: Option<Preview>,
    summary: String,
    exact: bool,
    exact_body: Entity<TextareaState>,
    readable_body: Entity<TextareaState>,
    focus: FocusHandle,
}

impl SendPreview {
    fn new(preview: Preview, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let feature = localization::message(&describe(preview.feature).name);
        let summary = localization::format(
            if preview.elsewhere {
                "workbench.privacy.review_elsewhere"
            } else {
                "workbench.privacy.review_local"
            },
            &[
                ("feature", feature.as_str()),
                ("host", preview.host.as_str()),
                ("model", preview.model.as_str()),
            ],
        );
        let text = |text: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| TextareaState::new(window, cx).default_value(text))
        };
        let exact_body = text(preview.body.clone(), window, cx);
        let readable_body = text(readable(&preview.body), window, cx);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        // The feature may give up while the window is open.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(500))
                    .await;
                let closed = this.update_in(cx, |this, window, _| {
                    let gone = this.preview.as_ref().is_none_or(Preview::is_abandoned);
                    if gone {
                        window.remove_window();
                    }
                    gone
                });
                if closed.unwrap_or(true) {
                    return;
                }
            }
        })
        .detach();
        Self {
            preview: Some(preview),
            summary,
            exact: false,
            exact_body,
            readable_body,
            focus,
        }
    }

    fn answer(&mut self, answer: Answer, window: &mut Window) {
        if let Some(preview) = self.preview.take() {
            preview.answer(answer);
        }
        window.remove_window();
    }
}

impl Render for SendPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let body = if self.exact {
            &self.exact_body
        } else {
            &self.readable_body
        };
        let button = |id: &'static str, key: &str, answer: Answer, cx: &mut Context<Self>| {
            Button::new(id)
                .label(localization::text(key))
                .on_click(cx.listener(move |this, _, window, _| this.answer(answer, window)))
        };
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, _| {
                if event.keystroke.key == "escape" {
                    this.answer(Answer::DontSend, window);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .p(px(s(14.0)))
            .bg(Theme::bg())
            .text_color(Theme::text())
            .child(self.summary.clone())
            .child(
                div().flex_1().min_h_0().child(
                    Textarea::new(body)
                        .h_full()
                        .readonly(true)
                        .font_family(Theme::editor_font_family()),
                ),
            )
            .child(
                Checkbox::new("ai-preview-exact")
                    .label(localization::text("workbench.privacy.review_exact"))
                    .checked(self.exact)
                    .on_click(cx.listener(|this, exact: &bool, _, cx| {
                        this.exact = *exact;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap(px(s(8.0)))
                    .child(button(
                        "ai-preview-stop",
                        "workbench.privacy.review_dont_send",
                        Answer::DontSend,
                        cx,
                    ))
                    .child(button(
                        "ai-preview-session",
                        "workbench.privacy.review_send_session",
                        Answer::SendForSession,
                        cx,
                    ))
                    .child(
                        button(
                            "ai-preview-send",
                            "workbench.privacy.review_send",
                            Answer::Send,
                            cx,
                        )
                        .primary(),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_inside_an_error_is_shown_in_the_app_language() {
        localization::activate(localization::Language::German, None).unwrap();
        let shown = in_app_language(format!("Query execution error: {}", NotSent::Offline));
        let other = in_app_language("HTTP 500".to_string());
        let expected = localization::text("workbench.privacy.stopped_offline");
        localization::activate(localization::Language::English, None).unwrap();
        assert_eq!(shown, format!("Query execution error: {expected}"));
        assert!(!shown.contains(&NotSent::Offline.to_string()));
        assert_eq!(other, "HTTP 500");
    }
}
