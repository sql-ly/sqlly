//! Typed questions and "Search like this row" for the Search section. A
//! question is embedded with the model the vector column records (the same
//! provider path Search Lab and Retrieval Detective use); a row's stored
//! vector is read again by its ID at the page's version, like on-demand
//! vector loading. Either way the vector lands in the raw vector box and the
//! search runs.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui_component::Disableable as _;
use gpui_component::checkbox::Checkbox;
use gpui_component::select::{Select, SelectEvent, SelectState};

use super::super::backend::PageRequest;
use super::super::model::parse_query_vector;
use super::super::query_input_model::{
    EmbedderDraft, EmbedderKind, EmbedderSettings, QuestionBlocker, question_embedder,
};
use super::super::query_input_ui::{embedder_labels, saved_profile_labels};
use super::paging::VectorReadRefusal;
use super::*;
use sqlly_services::embedding_profiles::{EmbeddingProfile, EmbeddingProfileStore};

pub(super) struct QuestionState {
    pub(super) input: Entity<InputState>,
    pub(super) network_opt_in: bool,
    pub(super) operation: OperationState,
    pub(super) error: Option<BackendError>,
    /// A vector set while no window was at hand; the next Search render
    /// puts it in the raw vector box.
    pub(super) pending_vector_text: Option<String>,
    /// "Search like this record": the typed ID whose stored vector is the
    /// query, the entry Search leads with while typed questions are off.
    pub(super) record_input: Entity<InputState>,
    pub(super) record_operation: OperationState,
    pub(super) record_error: Option<BackendError>,
    /// Ad-hoc query embedder & saved embedding provider profiles (API keys
    /// live strictly in the OS keyring via `EmbeddingProfileStore`).
    pub(super) saved_profiles: Vec<EmbeddingProfile>,
    pub(super) saved_profile_select: Entity<SelectState<Vec<String>>>,
    pub(super) selected_profile_id: Option<String>,
    pub(super) profile_name_input: Entity<InputState>,
    pub(super) profile_name: String,
    pub(super) adhoc_provider: Entity<SelectState<Vec<String>>>,
    pub(super) adhoc_endpoint_input: Entity<InputState>,
    pub(super) adhoc_model_input: Entity<InputState>,
    pub(super) adhoc_dimensions_input: Entity<InputState>,
    pub(super) adhoc_api_key_input: Entity<InputState>,
    pub(super) adhoc_kind: EmbedderKind,
    pub(super) adhoc_endpoint: String,
    pub(super) adhoc_model: String,
    pub(super) adhoc_dimensions: String,
    pub(super) adhoc_api_key: String,
    pub(super) profile_status: Option<String>,
    pub(super) profile_error: Option<String>,
    pub(super) syncing_profile_controls: bool,
}

impl QuestionState {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<LanceTableView>,
    ) -> (Self, Vec<Subscription>) {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.question_placeholder",
            ))
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.search_question(cx);
                }
            },
        );
        let record_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.record_id_placeholder",
            ))
        });
        let record_subscription = cx.subscribe_in(
            &record_input,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.search_like_record(cx);
                }
            },
        );
        let saved_profiles = EmbeddingProfileStore::open_default()
            .map(|store| store.list())
            .unwrap_or_default();
        let saved_profile_select = cx.new(|cx| {
            SelectState::new(
                saved_profile_labels(&saved_profiles),
                Some(gpui_component::IndexPath::default()),
                window,
                cx,
            )
        });
        let saved_profile_sub = cx.subscribe_in(
            &saved_profile_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, window, cx| {
                if this.question.syncing_profile_controls {
                    return;
                }
                if let SelectEvent::Confirm(_) = event
                    && let Some(index) = select.read(cx).selected_index(cx).map(|i| i.row)
                {
                    this.select_saved_embedding_profile(index, window, cx);
                }
            },
        );
        let profile_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.embedding_profile_name_placeholder",
            ))
        });
        let profile_name_sub = cx.subscribe_in(
            &profile_name_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.question.syncing_profile_controls {
                    return;
                }
                if let InputEvent::Change = event {
                    this.question.profile_name = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let adhoc_provider = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, embedder_labels),
                Some(gpui_component::IndexPath::default()),
                window,
                cx,
            )
        });
        let adhoc_provider_sub = cx.subscribe_in(
            &adhoc_provider,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, window, cx| {
                if this.question.syncing_profile_controls {
                    return;
                }
                if let SelectEvent::Confirm(_) = event
                    && let Some(index) = select.read(cx).selected_index(cx).map(|i| i.row)
                    && let Some(kind) = EmbedderKind::from_index(index)
                {
                    this.question.adhoc_kind = kind;
                    this.question.error = None;
                    if let Some(provider_kind) = kind.to_provider_kind() {
                        let default_url = provider_kind.default_base_url().to_owned();
                        let default_model = provider_kind.default_model_hint().to_owned();
                        let default_dims = provider_kind
                            .default_dimensions_hint()
                            .map(|d| d.to_string())
                            .unwrap_or_default();
                        this.question.syncing_profile_controls = true;
                        this.question.adhoc_endpoint = default_url.clone();
                        this.question
                            .adhoc_endpoint_input
                            .update(cx, |input, cx| input.set_value(default_url, window, cx));
                        if this.question.adhoc_model.trim().is_empty() {
                            this.question.adhoc_model = default_model.clone();
                            this.question
                                .adhoc_model_input
                                .update(cx, |input, cx| input.set_value(default_model, window, cx));
                        }
                        if this.question.adhoc_dimensions.trim().is_empty()
                            && !default_dims.is_empty()
                        {
                            this.question.adhoc_dimensions = default_dims.clone();
                            this.question
                                .adhoc_dimensions_input
                                .update(cx, |input, cx| input.set_value(default_dims, window, cx));
                        }
                        this.question.syncing_profile_controls = false;
                    }
                    cx.notify();
                }
            },
        );
        let adhoc_endpoint_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.adhoc_endpoint_placeholder",
            ))
        });
        let adhoc_endpoint_sub = cx.subscribe_in(
            &adhoc_endpoint_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.question.syncing_profile_controls {
                    return;
                }
                if let InputEvent::Change = event {
                    this.question.adhoc_endpoint = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let adhoc_model_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.adhoc_model_placeholder",
            ))
        });
        let adhoc_model_sub = cx.subscribe_in(
            &adhoc_model_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.question.syncing_profile_controls {
                    return;
                }
                if let InputEvent::Change = event {
                    this.question.adhoc_model = input.read(cx).value().to_string();
                    cx.notify();
                } else if let InputEvent::PressEnter { .. } = event {
                    this.search_question(cx);
                }
            },
        );
        let adhoc_dimensions_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.adhoc_dimensions_placeholder",
            ))
        });
        let adhoc_dimensions_sub = cx.subscribe_in(
            &adhoc_dimensions_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.question.syncing_profile_controls {
                    return;
                }
                if let InputEvent::Change = event {
                    this.question.adhoc_dimensions = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        let adhoc_api_key_input = cx.new(|cx| {
            InputState::new(window, cx).masked(true).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.search.adhoc_api_key_placeholder",
                ),
            )
        });
        let adhoc_api_key_sub = cx.subscribe_in(
            &adhoc_api_key_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.question.syncing_profile_controls {
                    return;
                }
                if let InputEvent::Change = event {
                    this.question.adhoc_api_key = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        );
        (
            Self {
                input,
                network_opt_in: false,
                operation: OperationState::default(),
                error: None,
                pending_vector_text: None,
                record_input,
                record_operation: OperationState::default(),
                record_error: None,
                saved_profiles,
                saved_profile_select,
                selected_profile_id: None,
                profile_name_input,
                profile_name: String::new(),
                adhoc_provider,
                adhoc_endpoint_input,
                adhoc_model_input,
                adhoc_dimensions_input,
                adhoc_api_key_input,
                adhoc_kind: EmbedderKind::None,
                adhoc_endpoint: String::new(),
                adhoc_model: String::new(),
                adhoc_dimensions: String::new(),
                adhoc_api_key: String::new(),
                profile_status: None,
                profile_error: None,
                syncing_profile_controls: false,
            },
            vec![
                subscription,
                record_subscription,
                saved_profile_sub,
                profile_name_sub,
                adhoc_provider_sub,
                adhoc_endpoint_sub,
                adhoc_model_sub,
                adhoc_dimensions_sub,
                adhoc_api_key_sub,
            ],
        )
    }
}

impl LanceTableView {
    /// The model recorded on the chosen vector column, if the schema is in.
    fn question_model(&self) -> Option<ModelRef> {
        let schema = self.schema_metadata.as_ref()?;
        let column = self.form.vector_column.as_deref()?;
        retrieval_model(schema, column).ok()
    }

    /// How a typed question would be embedded for the chosen column, or why
    /// it cannot be. `None` before the schema and a vector column are known.
    /// When the column has no recorded model metadata, an ad-hoc embedder
    /// configured in the Search bar can supply the query vector instead.
    pub(super) fn question_support(&self) -> Option<Result<EmbedderSettings, QuestionBlocker>> {
        let model = self.question_model()?;
        match question_embedder(&model, self.question.network_opt_in) {
            Ok(settings) => Some(Ok(settings)),
            Err(QuestionBlocker::NoRecordedModel) => {
                if self.question.adhoc_kind != EmbedderKind::None {
                    let draft = EmbedderDraft {
                        kind: self.question.adhoc_kind,
                        model_name: self.question.adhoc_model.clone(),
                        network_opt_in: self.question.network_opt_in,
                    };
                    let endpoint_override = (!self.question.adhoc_endpoint.trim().is_empty())
                        .then(|| self.question.adhoc_endpoint.trim().to_owned());
                    if let Ok(settings) = draft.resolve_adhoc_with_profile(
                        model.dimensions,
                        self.question.selected_profile_id.clone(),
                        endpoint_override,
                    ) {
                        return Some(Ok(settings));
                    }
                }
                Some(Err(QuestionBlocker::NoRecordedModel))
            }
            Err(other) => Some(Err(other)),
        }
    }

    fn select_saved_embedding_profile(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.question.profile_status = None;
        self.question.profile_error = None;
        if index == 0 {
            self.question.selected_profile_id = None;
            cx.notify();
            return;
        }
        let Some(profile) = self.question.saved_profiles.get(index - 1).cloned() else {
            return;
        };
        let kind = EmbedderKind::from_provider_kind(profile.provider);
        self.question.syncing_profile_controls = true;
        self.question.selected_profile_id = Some(profile.id.clone());
        self.question.adhoc_kind = kind;
        self.question.profile_name = profile.name.clone();
        self.question.adhoc_endpoint = profile.endpoint.clone();
        self.question.adhoc_model = profile.model.clone();
        self.question.adhoc_dimensions = profile
            .dimensions
            .map(|d| d.to_string())
            .unwrap_or_default();
        self.question.adhoc_api_key.clear();
        self.question.adhoc_provider.update(cx, |select, cx| {
            select.set_selected_index(
                Some(gpui_component::IndexPath::new(kind.index())),
                window,
                cx,
            );
        });
        self.question.profile_name_input.update(cx, |input, cx| {
            input.set_value(profile.name, window, cx);
        });
        self.question.adhoc_endpoint_input.update(cx, |input, cx| {
            input.set_value(profile.endpoint, window, cx);
        });
        self.question.adhoc_model_input.update(cx, |input, cx| {
            input.set_value(profile.model, window, cx);
        });
        let dims_text = self.question.adhoc_dimensions.clone();
        self.question
            .adhoc_dimensions_input
            .update(cx, |input, cx| {
                input.set_value(dims_text, window, cx);
            });
        self.question.adhoc_api_key_input.update(cx, |input, cx| {
            input.set_value(String::new(), window, cx);
        });
        self.question.syncing_profile_controls = false;
        self.question.error = None;
        cx.notify();
    }

    fn save_embedding_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.question.profile_status = None;
        self.question.profile_error = None;
        let Some(provider) = self.question.adhoc_kind.to_provider_kind() else {
            self.question.profile_error = Some(crate::localization::text(
                "lance.search.embedding_profile_provider_required",
            ));
            cx.notify();
            return;
        };
        let name = self.question.profile_name.trim().to_owned();
        if name.is_empty() {
            self.question.profile_error = Some(crate::localization::text(
                "lance.search.embedding_profile_name_required",
            ));
            cx.notify();
            return;
        }
        let dimensions = if self.question.adhoc_dimensions.trim().is_empty() {
            None
        } else {
            match self.question.adhoc_dimensions.trim().parse::<usize>() {
                Ok(v) if v > 0 => Some(v),
                _ => {
                    self.question.profile_error = Some(crate::localization::text(
                        "lance.search.embedding_profile_dimensions_invalid",
                    ));
                    cx.notify();
                    return;
                }
            }
        };
        let mut profile = EmbeddingProfile::from_preset(provider, name);
        if let Some(existing_id) = &self.question.selected_profile_id {
            profile.id = existing_id.clone();
        }
        if !self.question.adhoc_endpoint.trim().is_empty() {
            profile.endpoint = self.question.adhoc_endpoint.trim().to_owned();
        }
        if !self.question.adhoc_model.trim().is_empty() {
            profile.model = self.question.adhoc_model.trim().to_owned();
        }
        profile.dimensions = dimensions;
        let api_key_arg = (!self.question.adhoc_api_key.trim().is_empty())
            .then(|| self.question.adhoc_api_key.trim().to_owned());
        let store = match EmbeddingProfileStore::open_default() {
            Ok(store) => store,
            Err(error) => {
                self.question.profile_error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        match store.save(profile, api_key_arg.as_deref()) {
            Ok(saved) => {
                let saved_id = saved.id.clone();
                let saved_name = saved.name.clone();
                self.question.saved_profiles = store.list();
                self.question.selected_profile_id = Some(saved_id.clone());
                self.question.adhoc_api_key.clear();
                self.question.syncing_profile_controls = true;
                self.question.adhoc_api_key_input.update(cx, |input, cx| {
                    input.set_value(String::new(), window, cx);
                });
                let labels = saved_profile_labels(&self.question.saved_profiles);
                let selected_row = self
                    .question
                    .saved_profiles
                    .iter()
                    .position(|p| p.id == saved_id)
                    .map(|idx| idx + 1)
                    .unwrap_or(0);
                self.question.saved_profile_select.update(cx, |select, cx| {
                    select.set_items(labels, window, cx);
                    select.set_selected_index(
                        Some(gpui_component::IndexPath::new(selected_row)),
                        window,
                        cx,
                    );
                });
                self.question.syncing_profile_controls = false;
                self.question.profile_status = Some(crate::localization::format(
                    "lance.search.embedding_profile_saved",
                    &[("name", &saved_name)],
                ));
            }
            Err(error) => {
                self.question.profile_error = Some(error.to_string());
            }
        }
        cx.notify();
    }

    /// Rebuilds the saved profile names after a language switch ("No saved
    /// profile" is translated), keeping the chosen one.
    pub(super) fn relocalize_saved_profiles(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let labels = saved_profile_labels(&self.question.saved_profiles);
        let row = self
            .question
            .saved_profile_select
            .read(cx)
            .selected_index(cx);
        self.question.syncing_profile_controls = true;
        self.question.saved_profile_select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(row, window, cx);
        });
        self.question.syncing_profile_controls = false;
    }

    fn delete_embedding_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.question.profile_status = None;
        self.question.profile_error = None;
        let Some(profile_id) = self.question.selected_profile_id.clone() else {
            return;
        };
        let store = match EmbeddingProfileStore::open_default() {
            Ok(store) => store,
            Err(error) => {
                self.question.profile_error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        match store.delete(&profile_id) {
            Ok(_) => {
                self.question.saved_profiles = store.list();
                self.question.selected_profile_id = None;
                self.question.syncing_profile_controls = true;
                let labels = saved_profile_labels(&self.question.saved_profiles);
                self.question.saved_profile_select.update(cx, |select, cx| {
                    select.set_items(labels, window, cx);
                    select.set_selected_index(Some(gpui_component::IndexPath::new(0)), window, cx);
                });
                self.question.syncing_profile_controls = false;
                self.question.profile_status = Some(crate::localization::text(
                    "lance.search.embedding_profile_deleted",
                ));
            }
            Err(error) => {
                self.question.profile_error = Some(error.to_string());
            }
        }
        cx.notify();
    }

    /// Embeds the typed question and runs the vector search with it.
    pub(super) fn search_question(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let text = self.question.input.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(Ok(settings)) = self.question_support() else {
            return;
        };
        let Some(column) = self.form.vector_column.clone() else {
            return;
        };
        let Some((generation, cancellation)) = self.question.operation.begin() else {
            return;
        };
        self.question.error = None;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.embed_question(settings, text, cancellation).await
            },
            move |this, cx, generation, result| match result {
                Ok(vector) => {
                    if this.question.operation.succeed(generation) {
                        this.use_query_vector(column, &vector, cx);
                    }
                }
                Err(error) => {
                    let kind = error.kind;
                    op_host::record_failure(
                        &mut this.question.error,
                        &mut this.question.operation,
                        generation,
                        kind,
                        error,
                    );
                    cx.notify();
                }
            },
            cx,
        );
        cx.notify();
    }

    /// Reads one page row's stored vector from `column` (by its ID at the
    /// page's version) and searches with it.
    pub(super) fn search_like_row(&mut self, row: usize, column: String, cx: &mut Context<Self>) {
        let Some(rows) = self.data.as_ref() else {
            return;
        };
        let Some(dimensions) = self
            .form
            .vectors
            .iter()
            .find(|vector| vector.path == column)
            .map(|vector| vector.dimensions)
        else {
            return;
        };
        let lazy_index = self.page.lazy.iter().position(|lazy| lazy.name == column);
        let request = match (lazy_index, self.page.vector_request(&self.table, rows, row)) {
            (Some(_), Ok(request)) => request,
            (Some(_), Err(VectorReadRefusal::UnstableOrder)) => {
                self.vector_error = Some(BackendError::new(
                    LanceErrorKind::Unsupported,
                    crate::localization::text("lance.data.vector_reread_unstable"),
                ));
                cx.notify();
                return;
            }
            (Some(_), Err(VectorReadRefusal::NotAvailable)) => return,
            // The column is not deferred: the page already holds the value.
            (None, _) => {
                let value = rows
                    .columns
                    .iter()
                    .position(|got| got.name == column)
                    .and_then(|index| rows.rows.get(row)?.get(index).cloned());
                self.search_with_stored_vector(column, dimensions, value, cx);
                return;
            }
        };
        let lazy_index = lazy_index.unwrap_or_default();
        let Some((generation, cancellation)) = self.vector_operation.begin() else {
            return;
        };
        self.vector_error = None;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.full_row(request, cancellation).await
            },
            move |this, cx, generation, result| match result {
                Ok(values) => {
                    if this.vector_operation.succeed(generation) {
                        let value = values.into_iter().nth(lazy_index);
                        this.search_with_stored_vector(column, dimensions, value, cx);
                    }
                }
                Err(error) => {
                    let kind = error.kind;
                    op_host::record_failure(
                        &mut this.vector_error,
                        &mut this.vector_operation,
                        generation,
                        kind,
                        error,
                    );
                    cx.notify();
                }
            },
            cx,
        );
        cx.notify();
    }

    fn search_with_stored_vector(
        &mut self,
        column: String,
        dimensions: usize,
        value: Option<CellValue>,
        cx: &mut Context<Self>,
    ) {
        let parsed = match &value {
            Some(CellValue::String(text)) => parse_query_vector(text, Some(dimensions)).ok(),
            _ => None,
        };
        match parsed {
            Some(vector) => self.use_query_vector(column, &vector, cx),
            None => {
                self.vector_error = Some(BackendError::new(
                    LanceErrorKind::Unsupported,
                    crate::localization::format(
                        "lance.data.search_like_row_no_vector",
                        &[("column_name", &column)],
                    ),
                ));
                cx.notify();
            }
        }
    }

    /// Reads the stored vector of the record whose ID is typed in the
    /// "Search like this record" box (at the schema's version) and searches
    /// with it.
    pub(super) fn search_like_record(&mut self, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        let text = self.question.record_input.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let Some(column) = self.form.vector_column.clone() else {
            return;
        };
        let Some(dimensions) = self
            .form
            .vectors
            .iter()
            .find(|vector| vector.path == column)
            .map(|vector| vector.dimensions)
        else {
            return;
        };
        let key = match self.page.typed_key(&text) {
            Some(Ok(key)) => key,
            Some(Err(id_column)) => {
                self.question.record_error = Some(BackendError::new(
                    LanceErrorKind::Failed,
                    crate::localization::format(
                        "lance.search.record_id_not_number",
                        &[("column_name", &id_column)],
                    ),
                ));
                cx.notify();
                return;
            }
            None => return,
        };
        let request = PageRequest {
            table: self.table.clone(),
            version: self
                .schema_metadata
                .as_ref()
                .map(|schema| schema.resolved_version),
            projection: vec![column.clone()],
            filter: None,
            order_by: None,
            key: Some(key),
            offset: 0,
            limit: 2,
        };
        let Some((generation, cancellation)) = self.question.record_operation.begin() else {
            return;
        };
        self.question.record_error = None;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.full_row(request, cancellation).await
            },
            move |this, cx, generation, result| {
                match result {
                    Ok(values) => {
                        if !this.question.record_operation.succeed(generation) {
                            return;
                        }
                        let vector = match values.first() {
                            Some(CellValue::String(text)) => {
                                parse_query_vector(text, Some(dimensions)).ok()
                            }
                            _ => None,
                        };
                        match vector {
                            Some(vector) => this.use_query_vector(column, &vector, cx),
                            None => {
                                this.question.record_error = Some(BackendError::deferred(
                                    LanceErrorKind::Unsupported,
                                    crate::localization::deferred(
                                        "lance.data.search_like_row_no_vector",
                                        &[("column_name", &column)],
                                    ),
                                ));
                            }
                        }
                    }
                    Err(error) => {
                        if !this
                            .question
                            .record_operation
                            .fail(generation, error.kind)
                        {
                            return;
                        }
                        if error.kind != LanceErrorKind::Cancelled {
                            this.question.record_error = Some(error);
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
        cx.notify();
    }

    /// While typed questions are off, Search leads with "Search like this
    /// record" (an ID in, that record's stored vector as the query) and says
    /// why there is no question box. `None` when the table has no ID column
    /// that can be looked up exactly.
    fn render_record_entry(&self, blocker: String, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id_column = self.page.typed_key("0").map(|key| match key {
            Ok(key) => key.column,
            Err(column) => column,
        })?;
        let running = self.question.record_operation.is_active();
        let empty = self
            .question
            .record_input
            .read(cx)
            .value()
            .trim()
            .is_empty();
        let row = div()
            .flex()
            .flex_row()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(2.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text_dim())
                            .child(crate::localization::format(
                                "lance.search.record_id_label",
                                &[("column_name", &id_column)],
                            )),
                    )
                    .child(Input::new(&self.question.record_input).w(px(Theme::scaled(240.0)))),
            )
            .child(
                Button::new("lance-search-like-record")
                    .label(crate::localization::text(
                        "lance.search.record_search_button",
                    ))
                    .disabled_why(
                        reason(running, "lance.disabled_reason.busy")
                            .or_else(|| reason(empty, "lance.search.record_id_needed")),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.search_like_record(cx))),
            );
        let error = self.question.record_error.as_ref().map(|error| {
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::error())
                .child(error.message.clone())
        });
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(2.0)))
                .child(row)
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(Theme::text_dim())
                        .child(blocker),
                )
                .children(error)
                .into_any_element(),
        )
    }

    /// Puts `vector` in the search form for `column`, opens Search and runs
    /// a vector search with it.
    pub(super) fn use_query_vector(
        &mut self,
        column: String,
        vector: &[f32],
        cx: &mut Context<Self>,
    ) {
        let json = serde_json::to_string(vector).unwrap_or_default();
        self.form.vector_column = Some(column);
        self.form.vector_json = json.clone();
        self.question.pending_vector_text = Some(json);
        self.selects_dirty = true;
        self.invalidate_search(cx);
        self.set_section(LanceSection::Search, cx);
        let panel = self
            .search_playground
            .as_ref()
            .map(|slot| slot.panel.clone());
        match panel {
            Some(panel) if panel.read(cx).owns_results() => {
                panel.update(cx, |panel, cx| panel.use_vector_mode(cx));
                self.form.filter = None;
                self.run_search(cx);
            }
            Some(_) => self.run_search_section(cx),
            None => self.run_search(cx),
        }
    }

    /// Compact ad-hoc embedder + saved embedding profile picker shown when a
    /// vector column has no recorded model metadata. Supports all 6 presets
    /// (OpenAI, Azure OpenAI, Voyage AI, Ollama, MLX, vLLM) and saves API keys
    /// strictly to the OS keyring via `EmbeddingProfileStore`.
    fn render_adhoc_embedder_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let disabled = self.question.adhoc_kind == EmbedderKind::None;
        let selected_has_key = self
            .question
            .selected_profile_id
            .as_deref()
            .and_then(|id| self.question.saved_profiles.iter().find(|p| p.id == id))
            .is_some_and(|p| p.has_api_key);
        let profile_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.search.embedding_profile_select_label",
                Select::new(&self.question.saved_profile_select)
                    .w(px(Theme::scaled(210.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.search.embedding_profile_name_label",
                Input::new(&self.question.profile_name_input)
                    .w(px(Theme::scaled(160.0)))
                    .into_any_element(),
            ))
            .child(
                crate::lance::view_support::save_profile_button("lance-save-embedding-profile")
                    .disabled(disabled)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.save_embedding_profile(window, cx);
                    })),
            )
            .child(
                crate::lance::view_support::delete_profile_button("lance-delete-embedding-profile")
                    .disabled(self.question.selected_profile_id.is_none())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.delete_embedding_profile(window, cx);
                    })),
            )
            .children(selected_has_key.then(|| {
                div()
                    .pb(px(Theme::scaled(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "lance.search.embedding_profile_keyring_badge",
                    ))
            }));
        let provider_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.search.adhoc_provider_label",
                Select::new(&self.question.adhoc_provider)
                    .w(px(Theme::scaled(160.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.search.adhoc_endpoint_label",
                Input::new(&self.question.adhoc_endpoint_input)
                    .w(px(Theme::scaled(220.0)))
                    .disabled(disabled)
                    .into_any_element(),
            ))
            .child(field(
                "lance.search.adhoc_model_label",
                Input::new(&self.question.adhoc_model_input)
                    .w(px(Theme::scaled(200.0)))
                    .disabled(disabled)
                    .into_any_element(),
            ))
            .child(field(
                "lance.search.adhoc_dimensions_label",
                Input::new(&self.question.adhoc_dimensions_input)
                    .w(px(Theme::scaled(90.0)))
                    .disabled(disabled)
                    .into_any_element(),
            ))
            .child(field(
                "lance.search.adhoc_api_key_label",
                Input::new(&self.question.adhoc_api_key_input)
                    .mask_toggle()
                    .w(px(Theme::scaled(180.0)))
                    .disabled(disabled)
                    .into_any_element(),
            ));
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(profile_row)
            .child(provider_row)
            .children(self.question.profile_status.as_ref().map(|status| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(status.clone())
            }))
            .children(self.question.profile_error.as_ref().map(|error| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::error())
                    .child(error.clone())
            }))
            .into_any_element()
    }

    /// The question row of the Search controls: the box, its button, and
    /// one line saying which model embeds it or why typed questions are off.
    pub(super) fn render_question(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(text) = self.question.pending_vector_text.take() {
            self.vector_input
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }
        let recorded_missing = self.question_model().is_some_and(|model| {
            matches!(
                question_embedder(&model, false),
                Err(QuestionBlocker::NoRecordedModel)
            )
        });
        let support = self.question_support()?;
        // No way to embed a question yet: show the Record ID entry plus the
        // ad-hoc embedder picker so users can unlock plain-English search on
        // tables without recorded Arrow metadata.
        if let Err(blocker) = &support {
            // The line sits under the Record ID box, so it points there.
            let blocker = question_blocker_text(blocker, self.question_model().as_ref(), true);
            if let Some(entry) = self.render_record_entry(blocker, cx) {
                if recorded_missing {
                    return Some(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(Theme::scaled(6.0)))
                            .child(entry)
                            .child(self.render_adhoc_embedder_bar(cx))
                            .into_any_element(),
                    );
                }
                return Some(entry);
            }
        }
        let running = self.question.operation.is_active();
        let mut row = div()
            .flex()
            .flex_row()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.search.question_label",
                Input::new(&self.question.input)
                    .w(px(Theme::scaled(360.0)))
                    .disabled(support.is_err())
                    .into_any_element(),
            ))
            .child(
                Button::new("lance-search-question")
                    .label(crate::localization::text("lance.search.question_button"))
                    .disabled_why(
                        support
                            .as_ref()
                            .err()
                            .map(|blocker| {
                                question_blocker_text(
                                    blocker,
                                    self.question_model().as_ref(),
                                    false,
                                )
                            })
                            .or_else(|| reason(running, "lance.disabled_reason.busy")),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.search_question(cx))),
            );
        let endpoint = support.as_ref().ok().and_then(|settings| {
            super::super::retrieval_backend::embedding_endpoint_for_settings(settings)
        });
        if endpoint.as_ref().is_some_and(|endpoint| !endpoint.local) {
            row = row.child(
                Checkbox::new("lance-search-question-opt-in")
                    .label(crate::localization::text(
                        "lance.search.question_network_opt_in",
                    ))
                    .checked(self.question.network_opt_in)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.question.network_opt_in = *checked;
                        cx.notify();
                    })),
            );
        }
        let note = match &support {
            Ok(settings) => crate::localization::format(
                match &endpoint {
                    Some(endpoint) if !endpoint.local => "lance.search.question_model_remote",
                    _ => "lance.search.question_model_local",
                },
                &[
                    ("provider", &settings.model.provider),
                    (
                        "url",
                        &endpoint
                            .as_ref()
                            .map(|endpoint| endpoint.base_url.clone())
                            .unwrap_or_default(),
                    ),
                ],
            ),
            Err(blocker) => question_blocker_text(blocker, self.question_model().as_ref(), false),
        };
        let note = div()
            .text_size(px(Theme::font_size_ratio(0.8)))
            .text_color(Theme::text_dim())
            .child(note);
        let error = self.question.error.as_ref().map(|error| {
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::error())
                .child(error.message.clone())
        });
        let mut container = div().flex().flex_col().gap(px(Theme::scaled(4.0)));
        if recorded_missing {
            container = container.child(self.render_adhoc_embedder_bar(cx));
        }
        Some(
            container
                .child(row)
                .child(note)
                .children(error)
                .into_any_element(),
        )
    }
}

/// Why typed questions are off and what to do instead. `record_entry`: the
/// line sits under the Record ID box, which is the way in it points to.
fn question_blocker_text(
    blocker: &QuestionBlocker,
    model: Option<&ModelRef>,
    record_entry: bool,
) -> String {
    match blocker {
        QuestionBlocker::NoRecordedModel if record_entry => {
            crate::localization::text("lance.search.question_no_model_record")
        }
        QuestionBlocker::NoRecordedModel => {
            crate::localization::text("lance.search.question_no_model")
        }
        QuestionBlocker::UnsupportedProvider(provider) if record_entry => {
            crate::localization::format(
                "lance.search.question_unsupported_provider_record",
                &[("provider", provider)],
            )
        }
        QuestionBlocker::UnsupportedProvider(provider) => crate::localization::format(
            "lance.search.question_unsupported_provider",
            &[("provider", provider)],
        ),
        QuestionBlocker::Inconsistent(_) => crate::localization::format(
            "lance.search.question_inconsistent",
            &[
                (
                    "provider",
                    &model.map(|m| m.provider.clone()).unwrap_or_default(),
                ),
                (
                    "model",
                    &model
                        .map(|m| m.provider_model_id.clone())
                        .unwrap_or_default(),
                ),
            ],
        ),
    }
}
