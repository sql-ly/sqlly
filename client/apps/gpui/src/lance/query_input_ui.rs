//! Controls shared by Search Lab and Retrieval Detective for text-to-vector
//! and similar-to-row queries and the query embedding provider. Each view
//! owns its control entities; these helpers keep labels, validation text and
//! the provider panel identical in both.

use gpui::{
    AnyElement, App, ClickEvent, Entity, IntoElement, ParentElement, Styled, Window, div, px,
};
use gpui_component::Disableable as _;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::select::{Select, SelectState};
use sqlly_retrieval::ModelRef;

use super::query_input_model::{EmbedderDraft, EmbedderIssue, EmbedderKind, ProfileDraftError};
use super::view_support::{delete_profile_button, field, save_profile_button, status_line};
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
        crate::localization::text("lance.search_lab.embedder_openai"),
        crate::localization::text("lance.search_lab.embedder_azure_openai"),
        crate::localization::text("lance.search_lab.embedder_voyage"),
        crate::localization::text("lance.search_lab.embedder_vllm"),
    ]
}

/// Options for a saved embedding profile dropdown: first entry is custom/none,
/// followed by each saved profile's name and provider.
pub(super) fn saved_profile_labels(
    profiles: &[sqlly_services::embedding_profiles::EmbeddingProfile],
) -> Vec<String> {
    let mut labels = Vec::with_capacity(profiles.len() + 1);
    labels.push(crate::localization::text(
        "lance.search.embedding_profile_none",
    ));
    for profile in profiles {
        labels.push(format!(
            "{} ({})",
            profile.name,
            profile.provider.display_name()
        ));
    }
    labels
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

#[allow(dead_code)]
pub(super) fn profile_draft_error_text(error: &ProfileDraftError) -> String {
    match error {
        ProfileDraftError::ProviderRequired => {
            crate::localization::text("lance.search.embedding_profile_provider_required")
        }
        ProfileDraftError::NameRequired => {
            crate::localization::text("lance.search.embedding_profile_name_required")
        }
        ProfileDraftError::InvalidDimensions => {
            crate::localization::text("lance.search.embedding_profile_dimensions_invalid")
        }
        ProfileDraftError::Store(detail) => detail.clone(),
    }
}

/// Shared props for rendering the saved embedding profile selector, inline
/// "Save profile" controls (storing secrets only in `sqlly-keyring`), and
/// "Delete" button.
#[allow(dead_code)]
pub(super) struct SavedProfileBarProps<'a> {
    pub id_prefix: &'static str,
    pub profile_select: &'a Entity<SelectState<Vec<String>>>,
    pub profile_name_input: &'a Entity<InputState>,
    pub api_key_input: Option<&'a Entity<InputState>>,
    pub has_selected_profile: bool,
    pub selected_has_keyring_secret: bool,
    pub disabled: bool,
    pub status: Option<&'a str>,
    pub error: Option<&'a str>,
}

/// Renders the Saved Profile dropdown + inline Save profile (name + optional
/// masked API key + Save button) + Delete button using `gpui-component`.
#[allow(dead_code)]
pub(super) fn saved_profile_bar(
    props: SavedProfileBarProps<'_>,
    on_save: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_delete: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Vec<AnyElement> {
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(8.0)))
        .child(field(
            "lance.search.embedding_profile_select_label",
            Select::new(props.profile_select)
                .w(px(Theme::scaled(210.0)))
                .disabled(props.disabled)
                .into_any_element(),
        ))
        .child(field(
            "lance.search.embedding_profile_name_label",
            Input::new(props.profile_name_input)
                .w(px(Theme::scaled(170.0)))
                .disabled(props.disabled)
                .into_any_element(),
        ));
    if let Some(api_key_input) = props.api_key_input {
        row = row.child(field(
            "lance.search.embedding_profile_api_key_label",
            Input::new(api_key_input)
                .mask_toggle()
                .w(px(Theme::scaled(170.0)))
                .disabled(props.disabled)
                .into_any_element(),
        ));
    }
    row = row
        .child(
            save_profile_button((props.id_prefix, 1usize))
                .outline()
                .disabled(props.disabled)
                .on_click(on_save),
        )
        .child(
            delete_profile_button((props.id_prefix, 2usize))
                .outline()
                .disabled(props.disabled || !props.has_selected_profile)
                .on_click(on_delete),
        );

    let mut output = vec![row.into_any_element()];
    if props.selected_has_keyring_secret {
        output.push(dim_note(crate::localization::text(
            "lance.search.embedding_profile_keyring_badge",
        )));
    }
    if let Some(status) = props.status {
        output.push(
            div()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::success())
                .child(status.to_owned())
                .into_any_element(),
        );
    }
    if let Some(error) = props.error {
        output.push(
            div()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::error())
                .child(error.to_owned())
                .into_any_element(),
        );
    }
    output
}
