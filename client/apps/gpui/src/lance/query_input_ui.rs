//! Controls shared by Search Lab and Retrieval Detective for text-to-vector
//! and similar-to-row queries and the query embedding provider. Each view
//! owns its control entities; these helpers keep labels, validation text and
//! the provider panel identical in both.

use gpui::{AnyElement, App, Entity, IntoElement, ParentElement, Styled, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::select::{Select, SelectState};
use sqlly_retrieval::ModelRef;

use super::query_input_model::{EmbedderDraft, EmbedderIssue, EmbedderKind};
use super::view_support::{field, status_line};
use crate::lance::theme::Theme;

/// Options for a text-vs-row query selector, in `QueryInputMode::ALL` order.
pub(super) fn query_mode_labels() -> Vec<String> {
    vec![
        crate::localization::text("lance.search_lab.query_mode_text"),
        crate::localization::text("lance.search_lab.query_mode_row"),
    ]
}

/// Options for a provider selector, in `EmbedderKind::ALL` order.
pub(super) fn embedder_labels() -> Vec<String> {
    vec![
        crate::localization::text("lance.search_lab.embedder_none"),
        crate::localization::text("lance.search_lab.embedder_ollama"),
        crate::localization::text("lance.search_lab.embedder_mlx"),
    ]
}

pub(super) fn embedder_issue_text(issue: &EmbedderIssue) -> String {
    match issue {
        EmbedderIssue::NotConfigured => {
            crate::localization::text("lance.search_lab.embedder_not_configured")
        }
        EmbedderIssue::NoFrozenModel => {
            crate::localization::text("lance.search_lab.embedder_no_frozen_model")
        }
        EmbedderIssue::ModelNameRequired => {
            crate::localization::text("lance.search_lab.embedder_model_required")
        }
        EmbedderIssue::ProviderMismatch {
            expected,
            configured,
        } => crate::localization::format(
            "lance.search_lab.embedder_provider_mismatch",
            &[("expected", expected), ("configured", configured)],
        ),
        EmbedderIssue::ModelMismatch {
            expected,
            configured,
        } => crate::localization::format(
            "lance.search_lab.embedder_model_mismatch",
            &[("expected", expected), ("configured", configured)],
        ),
    }
}

fn dim_note(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.8)))
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

/// The provider panel body: frozen model, provider/model/opt-in controls,
/// where the endpoint runs, and whether the provider matches the model.
pub(super) fn embedder_panel(
    select: &Entity<SelectState<Vec<String>>>,
    model_input: &Entity<InputState>,
    draft: &EmbedderDraft,
    frozen: Option<&ModelRef>,
    required: bool,
    opt_in_id: &'static str,
    on_opt_in: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> Vec<AnyElement> {
    let frozen_line = frozen.map_or_else(
        || crate::localization::text("lance.search_lab.frozen_model_none"),
        |model| {
            crate::localization::format(
                "lance.search_lab.frozen_model",
                &[
                    ("provider", &model.provider),
                    ("model", &model.provider_model_id),
                    ("revision", &model.revision),
                    ("dimensions", &model.dimensions.to_string()),
                ],
            )
        },
    );
    let kind = draft.kind;
    let mut output = vec![
        dim_note(frozen_line),
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.search_lab.embedder_provider_label",
                Select::new(select)
                    .w(px(Theme::scaled(150.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.search_lab.embedder_model_label",
                Input::new(model_input)
                    .w(px(Theme::scaled(220.0)))
                    .disabled(kind == EmbedderKind::None)
                    .into_any_element(),
            ))
            .child(
                Checkbox::new(opt_in_id)
                    .label(crate::localization::text(
                        "lance.search_lab.network_opt_in_checkbox",
                    ))
                    .checked(draft.network_opt_in)
                    .disabled(kind == EmbedderKind::None)
                    .on_click(on_opt_in),
            )
            .into_any_element(),
    ];
    if let Some(endpoint) = super::retrieval_backend::embedding_endpoint(kind) {
        output.push(dim_note(crate::localization::format(
            if endpoint.local {
                "lance.search_lab.endpoint_local"
            } else {
                "lance.search_lab.endpoint_remote"
            },
            &[("url", &endpoint.base_url)],
        )));
    }
    if kind != EmbedderKind::None || required {
        output.push(match draft.resolve(frozen) {
            Ok(_) => status_line("lance.search_lab.embedder_matches", Theme::success()),
            Err(issue) => div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::error())
                .child(embedder_issue_text(&issue))
                .into_any_element(),
        });
    }
    output.push(dim_note(crate::localization::text(
        "lance.search_lab.embedder_note",
    )));
    output
}
