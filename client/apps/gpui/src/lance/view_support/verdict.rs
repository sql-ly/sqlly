//! Shared pieces for "answer first" panels: the verdict sentence that opens
//! a panel, one number format for distances and scores, and destructive
//! actions that stay legible while disabled.

use gpui::{AnyElement, IntoElement, ParentElement, Styled, div, px};
use gpui_component::button::{Button, ButtonVariants as _};

use crate::lance::theme::Theme;

/// How a verdict reads: neutral facts, a healthy result, something to look
/// at, or a failure. Only the key word takes the colour; the sentence stays
/// in ink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::lance) enum VerdictTone {
    Neutral,
    Good,
    Warning,
    Error,
}

impl VerdictTone {
    fn color(self) -> gpui::Hsla {
        match self {
            Self::Neutral => Theme::text(),
            Self::Good => Theme::success(),
            Self::Warning => Theme::warning(),
            Self::Error => Theme::error(),
        }
    }
}

fn verdict_row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_baseline()
        .gap(px(Theme::scaled(6.0)))
        .py(px(Theme::scaled(6.0)))
        .text_size(px(Theme::font_size()))
        .text_color(Theme::text())
}

/// The one plain sentence a panel opens with: normal UI size, ink colour,
/// above any form or grid. It has no horizontal inset: inside a padded
/// panel body it lines up with the content; elsewhere wrap it in
/// [`verdict_inset`]. `tone` is for the caller's bookkeeping and
/// tests; with no key word the whole sentence stays ink (use
/// [`verdict_line_keyed`] to colour the word that carries a warning).
pub(in crate::lance) fn verdict_line(text: impl Into<String>, tone: VerdictTone) -> AnyElement {
    let _ = tone;
    // `min_w_0` lets a long sentence wrap in a narrow window instead of
    // running past the panel's edge.
    verdict_row()
        .child(div().flex_1().min_w_0().child(text.into()))
        .into_any_element()
}

/// [`verdict_line`] whose leading `key` word ("Regressed", "2 anomalies")
/// carries the tone's semantic colour; the `rest` of the sentence is ink.
pub(in crate::lance) fn verdict_line_keyed(
    key: impl Into<String>,
    rest: impl Into<String>,
    tone: VerdictTone,
) -> AnyElement {
    verdict_row()
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(tone.color())
                .child(key.into()),
        )
        .child(div().flex_1().min_w_0().child(rest.into()))
        .into_any_element()
}

/// A verdict placed in a container without the panel's 12-point inset.
pub(in crate::lance) fn verdict_inset(verdict: AnyElement) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .child(verdict)
        .into_any_element()
}

/// A destructive button that stays legible when disabled: enabled it is
/// filled red; disabled it is an outline with the [`super::disabled_edge`]
/// border and label (3:1 against the page), since a disabled red fill
/// fades to about 1.2:1 and the stock disabled outline to about 1.7:1.
pub(in crate::lance) fn danger_style(button: Button, enabled: bool) -> Button {
    if enabled {
        button.danger()
    } else {
        super::disabled_edge(button, true)
    }
}

/// [`danger_style`] plus the reason it cannot run beside it (see
/// [`super::action_with_reason`]); enabled when `reason` is `None`.
pub(in crate::lance) fn danger_action(button: Button, reason: Option<String>) -> AnyElement {
    let enabled = reason.is_none();
    super::action_with_reason(danger_style(button, enabled), reason)
}
