//! Typed questions and "Search like this row" for the Search section. A
//! question is embedded with the model the vector column records (the same
//! provider path Search Lab and Retrieval Detective use); a row's stored
//! vector is read again by its ID at the page's version, like on-demand
//! vector loading. Either way the vector lands in the raw vector box and the
//! search runs.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui_component::checkbox::Checkbox;

use super::super::backend::PageRequest;
use super::super::model::parse_query_vector;
use super::super::query_input_model::{EmbedderSettings, QuestionBlocker, question_embedder};
use super::paging::VectorReadRefusal;
use super::*;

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
            },
            vec![subscription, record_subscription],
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
    pub(super) fn question_support(&self) -> Option<Result<EmbedderSettings, QuestionBlocker>> {
        let model = self.question_model()?;
        Some(question_embedder(&model, self.question.network_opt_in))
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
        let support = self.question_support()?;
        // No way to embed a question: rather than a dead box, lead with the
        // entry that works here.
        if let Err(blocker) = &support {
            // The line sits under the Record ID box, so it points there.
            let blocker = question_blocker_text(blocker, self.question_model().as_ref(), true);
            if let Some(entry) = self.render_record_entry(blocker, cx) {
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
            super::super::retrieval_backend::embedding_endpoint(settings.kind)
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
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(2.0)))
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
