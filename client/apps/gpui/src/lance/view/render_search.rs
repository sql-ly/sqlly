//! The search section and the hosted child panels.

use super::*;
use crate::lance::view_model::{HybridFusionKind, RerankerKind, vector_kind_badge};
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{filling_grid, primary_row_button};
use futures::StreamExt as _;
use gpui_component::button::ButtonVariants as _;
use sqlly_lance::VectorColumnKind;
use sqlly_lance::search_modes::{DEFAULT_RRF_RANK_CONSTANT, HybridSearchRequest};

use crate::lance::search_playground::{
    LoadedSearch, PlaygroundContext, PlaygroundEvent, PlaygroundMode, SearchPlaygroundPanel,
    VectorSnapshot, filter_semantics_key,
};

fn fusion_strategy_labels() -> Vec<String> {
    vec![
        crate::localization::text("lance.search.hybrid.fusion_rrf"),
        crate::localization::text("lance.search.hybrid.fusion_linear"),
    ]
}

fn reranker_provider_labels() -> Vec<String> {
    vec![
        crate::localization::text("lance.search.hybrid.reranker_none"),
        crate::localization::text("lance.search.hybrid.reranker_cohere"),
        crate::localization::text("lance.search.hybrid.reranker_jina"),
        crate::localization::text("lance.search.hybrid.reranker_bge"),
        crate::localization::text("lance.search.hybrid.reranker_cross_encoder"),
    ]
}

struct HybridControls {
    fusion_select: Entity<SelectState<Vec<String>>>,
    rrf_k_input: Entity<InputState>,
    vector_weight_input: Entity<InputState>,
    reranker_select: Entity<SelectState<Vec<String>>>,
    reranker_endpoint_input: Entity<InputState>,
    reranker_model_input: Entity<InputState>,
    reranker_top_n_input: Entity<InputState>,
    reranker_api_key_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
    operation: OperationState,
    grid: Option<Entity<SqllyDataTable>>,
    summary: Option<String>,
    error: Option<BackendError>,
    active: bool,
}

impl HybridControls {
    fn new(window: &mut Window, cx: &mut Context<LanceTableView>) -> Self {
        let fusion_select = cx.new(|cx| {
            SelectState::new(
                fusion_strategy_labels(),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let rrf_k_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(DEFAULT_RRF_RANK_CONSTANT.to_string())
        });
        let vector_weight_input =
            cx.new(|cx| InputState::new(window, cx).default_value("0.5".to_string()));
        let reranker_select = cx.new(|cx| {
            SelectState::new(
                reranker_provider_labels(),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let reranker_endpoint_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.hybrid.reranker_endpoint_placeholder",
            ))
        });
        let reranker_model_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.hybrid.reranker_model_placeholder",
            ))
        });
        let reranker_top_n_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.hybrid.reranker_top_n_placeholder",
            ))
        });
        let reranker_api_key_input = cx.new(|cx| {
            InputState::new(window, cx).masked(true).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.search.hybrid.reranker_api_key_placeholder",
                ),
            )
        });
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &fusion_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                if let SelectEvent::Confirm(_) = event
                    && let Some(index) = select.read(cx).selected_index(cx).map(|i| i.row)
                    && let Some(kind) = HybridFusionKind::from_index(index)
                {
                    this.form.hybrid.fusion_kind = kind;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &rrf_k_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.form.hybrid.rrf_k = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &vector_weight_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.form.hybrid.vector_weight = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, window, cx| {
                if let SelectEvent::Confirm(_) = event
                    && let Some(index) = select.read(cx).selected_index(cx).map(|i| i.row)
                    && let Some(kind) = RerankerKind::from_index(index)
                {
                    this.form.hybrid.reranker_kind = kind;
                    if kind != RerankerKind::None {
                        let endpoint = kind.default_endpoint().to_owned();
                        let model = kind.default_model().to_owned();
                        this.form.hybrid.reranker_endpoint = endpoint.clone();
                        this.form.hybrid.reranker_model = model.clone();
                        if let Some(slot) = &this.search_playground {
                            slot.hybrid
                                .reranker_endpoint_input
                                .update(cx, |input, cx| input.set_value(endpoint, window, cx));
                            slot.hybrid
                                .reranker_model_input
                                .update(cx, |input, cx| input.set_value(model, window, cx));
                        }
                    }
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_endpoint_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.form.hybrid.reranker_endpoint = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_model_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.form.hybrid.reranker_model = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_top_n_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.form.hybrid.reranker_top_n = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_api_key_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    this.form.hybrid.reranker_api_key = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        Self {
            fusion_select,
            rrf_k_input,
            vector_weight_input,
            reranker_select,
            reranker_endpoint_input,
            reranker_model_input,
            reranker_top_n_input,
            reranker_api_key_input,
            _subscriptions: subscriptions,
            operation: OperationState::default(),
            grid: None,
            summary: None,
            error: None,
            active: false,
        }
    }
}

/// The search playground panel hosted by the Search section, with the
/// subscription that routes its events back here.
pub(super) struct PlaygroundSlot {
    pub(super) panel: Entity<SearchPlaygroundPanel>,
    _subscription: Subscription,
    /// The table view draws the panel's parts itself (so Run can sit after
    /// the filter fields), so it re-renders whenever the panel changes.
    _observation: Subscription,
    hybrid: HybridControls,
}

impl LanceTableView {
    fn ensure_search_playground(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SearchPlaygroundPanel> {
        if let Some(slot) = &self.search_playground {
            return slot.panel.clone();
        }
        let profile = self.profile.clone();
        let panel = cx.new(|cx| SearchPlaygroundPanel::new(profile, window, cx));
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, _panel, event: &PlaygroundEvent, window, cx| {
                this.handle_playground_event(event, window, cx);
            },
        );
        let observation = cx.observe(&panel, |_, _, cx| cx.notify());
        let hybrid = HybridControls::new(window, cx);
        self.search_playground = Some(PlaygroundSlot {
            panel: panel.clone(),
            _subscription: subscription,
            _observation: observation,
            hybrid,
        });
        panel
    }

    fn playground_context(&self) -> PlaygroundContext {
        PlaygroundContext {
            connection_id: self.profile.id.0.to_string(),
            table: self.table.clone(),
            tab_version: self.version,
            resolved_version: self
                .schema_metadata
                .as_ref()
                .map(|schema| schema.resolved_version),
            vector: VectorSnapshot {
                vector_column: self.form.vector_column.clone(),
                vector_json: self.form.vector_json.clone(),
                top_k: self
                    .form
                    .top_k_value()
                    .unwrap_or(sqlly_lance::DEFAULT_SEARCH_K),
                metric: self.form.metric,
                execution: self.form.mode,
            },
            indexes: self.indexes.clone(),
            branch_checkout: self.is_branch_checkout(),
            id_column: self.retrieval_id_column(),
        }
    }

    fn handle_playground_event(
        &mut self,
        event: &PlaygroundEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self
            .search_playground
            .as_ref()
            .map(|slot| slot.panel.clone())
        else {
            return;
        };
        match event {
            PlaygroundEvent::DraftChanged => {
                let panel = panel.read(cx);
                self.form.filter = panel.vector_filter();
                self.form.pinned_version = panel.pinned_version();
                self.invalidate_search(cx);
            }
            PlaygroundEvent::MetricChanged(metric) => {
                if self.form.metric != *metric {
                    self.form.metric = *metric;
                    self.selects_dirty = true;
                    self.invalidate_search(cx);
                }
            }
            PlaygroundEvent::RunRequested => self.run_search_section(cx),
            PlaygroundEvent::Load(loaded) => self.apply_loaded_search(loaded, window, cx),
            PlaygroundEvent::AboutToggled => cx.notify(),
        }
    }

    /// Puts a saved search's vector half into the form and reruns it when
    /// its inputs were stored.
    fn apply_loaded_search(
        &mut self,
        loaded: &LoadedSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(column) = &loaded.vector_column
            && self
                .form
                .vectors
                .iter()
                .any(|vector| &vector.path == column)
        {
            self.form.vector_column = Some(column.clone());
        }
        if let Some(json) = &loaded.vector_json {
            // Set the form first so the input's change event is a no-op.
            self.form.vector_json = json.clone();
            self.vector_input
                .update(cx, |input, cx| input.set_value(json.clone(), window, cx));
        }
        let top_k = loaded.top_k.to_string();
        self.form.top_k = top_k.clone();
        self.top_k_input
            .update(cx, |input, cx| input.set_value(top_k, window, cx));
        if let Some(metric) = loaded.metric {
            self.form.metric = metric;
        }
        if let Some(mode) = loaded.execution {
            self.form.mode = mode;
        }
        self.form.pinned_version = loaded.version;
        self.selects_dirty = true;
        self.invalidate_search(cx);
        if !loaded.inputs_missing {
            self.run_search_section(cx);
        }
    }

    /// Runs the search the playground mode asks for: vector and filtered
    /// vector through the table backend, full-text and hybrid in the panel.
    pub(super) fn run_search_section(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = self
            .search_playground
            .as_ref()
            .map(|slot| slot.panel.clone())
        else {
            self.run_search(cx);
            return;
        };
        let mode = panel.read(cx).mode();
        if mode != PlaygroundMode::FullText
            && panel
                .update(cx, |panel, cx| panel.check_vector_run(cx))
                .is_err()
        {
            return;
        }
        self.form.filter = panel.read(cx).vector_filter();
        match mode {
            PlaygroundMode::Vector | PlaygroundMode::FilteredVector => self.run_search(cx),
            PlaygroundMode::FullText => match self.form.top_k_value() {
                Ok(k) => {
                    self.search_validation = None;
                    panel.update(cx, |panel, cx| panel.run_full_text(k, cx));
                }
                Err(error) => self.search_validation = Some(error),
            },
            PlaygroundMode::Hybrid => match self.form.validate(&self.table, self.version) {
                Ok(request) => {
                    if self.form.hybrid.uses_custom_hybrid() {
                        self.run_custom_hybrid(request, cx);
                    } else {
                        if let Some(slot) = &mut self.search_playground {
                            slot.hybrid.active = false;
                        }
                        self.search_validation = None;
                        panel.update(cx, |panel, cx| panel.run_hybrid(request, cx));
                    }
                }
                Err(error) => self.search_validation = Some(error),
            },
        }
        cx.notify();
    }

    fn run_custom_hybrid(&mut self, vector: SearchRequest, cx: &mut Context<Self>) {
        let fusion = match self.form.hybrid.fusion_strategy() {
            Ok(strategy) => strategy,
            Err(error) => {
                self.search_validation = Some(error);
                cx.notify();
                return;
            }
        };
        let reranker = match self.form.hybrid.reranker_config() {
            Ok(config) => config,
            Err(error) => {
                self.search_validation = Some(error);
                cx.notify();
                return;
            }
        };
        let Some((text_column, text_query)) = self.search_playground.as_ref().and_then(|slot| {
            let draft = slot.panel.read(cx).draft();
            let col = draft.text_column.clone()?;
            let text = draft.text_query.trim().to_owned();
            (!text.is_empty()).then_some((col, text))
        }) else {
            self.search_validation = Some(SearchValidationError::TuningParam(
                crate::localization::text("lance.search.hybrid.text_query_required"),
            ));
            cx.notify();
            return;
        };
        let mut request = HybridSearchRequest::new(vector, text_column, text_query)
            .with_fusion(fusion)
            .with_reranker(reranker);
        if let sqlly_lance::FusionStrategy::Rrf { k } = fusion {
            request.rrf.rank_constant = (k.round() as u32).max(1);
        }
        self.search_validation = None;
        let Some(slot) = &mut self.search_playground else {
            return;
        };
        let Some((generation, cancellation)) = slot.hybrid.operation.begin() else {
            return;
        };
        slot.hybrid.active = true;
        slot.hybrid.error = None;
        slot.hybrid.grid = None;
        slot.hybrid.summary = None;
        let profile = self.profile.clone();
        let started = std::time::Instant::now();
        op_host::spawn_blocking(
            cx,
            async move {
                let adapter =
                    crate::lance::management_backend::open_read_adapter(&profile, &cancellation)
                        .await
                        .map_err(BackendError::from_management)?;
                let result =
                    adapter
                        .search_hybrid(request, cancellation)
                        .await
                        .map_err(|error| {
                            BackendError::new(LanceErrorKind::Failed, error.to_string())
                        })?;
                let reranked = result.provenance.fusion.reranked;
                let columns = result
                    .schema
                    .fields()
                    .iter()
                    .map(|field| sqlly_engines::lance::arrow::result_column(field))
                    .collect::<Vec<_>>();
                let mut stream = result.stream;
                let mut rows = Vec::new();
                while let Some(batch) = stream.next().await {
                    let batch = batch.map_err(|error| {
                        BackendError::new(LanceErrorKind::Failed, error.to_string())
                    })?;
                    for row in 0..batch.num_rows() {
                        rows.push(sqlly_engines::lance::arrow::row_values(&batch, row));
                    }
                }
                let elapsed_ms = started.elapsed().as_millis();
                Ok::<_, BackendError>((columns, rows, elapsed_ms, reranked))
            },
            move |this, result, cx| {
                let Some(slot) = &mut this.search_playground else {
                    return;
                };
                match result {
                    Ok((columns, rows, elapsed_ms, reranked)) => {
                        if !slot.hybrid.operation.succeed(generation) {
                            return;
                        }
                        let row_count = rows.len();
                        slot.hybrid.grid =
                            crate::lance::view_support::search_result_grid(&columns, &rows, cx);
                        slot.hybrid.summary = Some(crate::localization::format(
                            if reranked {
                                "lance.search.hybrid.reranked_summary"
                            } else {
                                "lance.search.hybrid.custom_summary"
                            },
                            &[
                                ("rows", &row_count.to_string()),
                                ("ms", &elapsed_ms.to_string()),
                            ],
                        ));
                    }
                    Err(error) => {
                        let kind = error.kind;
                        op_host::record_failure(
                            &mut slot.hybrid.error,
                            &mut slot.hybrid.operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    fn playground_running(&self, cx: &App) -> bool {
        self.search_playground.as_ref().is_some_and(|slot| {
            slot.panel.read(cx).is_running() || slot.hybrid.operation.is_active()
        })
    }

    /// Cancels a running full-text or hybrid search; `true` when one was.
    pub(super) fn cancel_search_playground(&mut self, cx: &mut Context<Self>) -> bool {
        match &mut self.search_playground {
            Some(slot) => {
                let custom = slot.hybrid.operation.cancel();
                let panel = slot.panel.update(cx, |panel, cx| panel.cancel(cx));
                custom || panel
            }
            None => false,
        }
    }

    pub(super) fn render_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.schema.is_none() {
            if let Some(error) = &self.schema_error {
                return self.render_error_for(LanceSection::Schema, error, cx);
            }
            return self.render_operation(LanceSection::Schema, cx);
        }
        if let Some(meta) = &self.schema_metadata
            && self.form.vector_descriptors.is_empty()
        {
            self.form.set_descriptors(meta.vector_column_descriptors());
        }
        if self.form.sync_binary_metric_default() {
            self.selects_dirty = true;
        }
        let has_full_text =
            !crate::lance::search_playground::full_text_columns(self.indexes.as_ref()).is_empty();
        if self.form.vectors.is_empty() && !has_full_text {
            return self.render_empty("lance.search.no_vector_columns");
        }
        let panel = self.ensure_search_playground(window, cx);
        let context = self.playground_context();
        panel.update(cx, |panel, cx| panel.set_context(context, window, cx));
        let (mode, owns_results, about_open) = {
            let panel = panel.read(cx);
            (panel.mode(), panel.owns_results(), panel.about_open())
        };
        let running = self.search_operation.is_active() || self.playground_running(cx);
        let cancel_requested = self.search_operation.phase() == OperationPhase::CancelRequested
            || panel.read(cx).cancel_requested()
            || self.search_playground.as_ref().is_some_and(|slot| {
                slot.hybrid.operation.phase() == OperationPhase::CancelRequested
            });
        let run_button = if running {
            crate::lance::view_support::query_cancel_button("lance-cancel-search")
                .disabled_why(reason(cancel_requested, "lance.disabled_reason.cancelling"))
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.cancel_search_playground(cx) {
                        this.cancel_active_operation(cx);
                    }
                }))
                .into_any_element()
        } else {
            primary_row_button(
                "lance-run-search",
                "lance.search.run_search_button",
                false,
                cx.listener(|this, _, _, cx| this.run_search_section(cx)),
            )
        };
        let uses_vector = mode != PlaygroundMode::FullText;
        let parts = panel.update(cx, |panel, cx| panel.render_parts(window, cx));
        // Up front: the query (question, vector or text), the mode and Top
        // K. Column, execution, metric, filter and RRF k sit behind
        // Options, which summarises what differs from a fresh search.
        let essentials = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .children(parts.essentials)
            .child(field(
                "lance.search.top_k_label",
                Input::new(&self.top_k_input)
                    .w(px(Theme::scaled(90.0)))
                    .into_any_element(),
            ));
        let options =
            self.render_search_options(mode, uses_vector, parts.options, parts.filter_options, cx);
        // Run comes after every field it depends on (mode, filter, stage),
        // with Explain beside it; a hybrid search has no single plan, and
        // the disabled Explain says so.
        let explain_unavailable = (mode == PlaygroundMode::Hybrid)
            .then(|| crate::localization::text("lance.explain.hybrid_unavailable"));
        let run_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(run_button)
            .children(uses_vector.then(|| {
                self.render_explain_buttons(LanceSection::Search, explain_unavailable, cx)
            }))
            .child(
                Button::new("lance-copy-code-python")
                    .label(crate::localization::text("lance.search.copy_python_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.copy_search_code(
                            sqlly_retrieval::codegen::RetrievalCodeLanguage::Python,
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("lance-copy-code-rust")
                    .label(crate::localization::text("lance.search.copy_rust_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.copy_search_code(
                            sqlly_retrieval::codegen::RetrievalCodeLanguage::Rust,
                            cx,
                        );
                    })),
            )
            .child(
                Button::new("lance-copy-code-ts")
                    .label(crate::localization::text(
                        "lance.search.copy_typescript_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.copy_search_code(
                            sqlly_retrieval::codegen::RetrievalCodeLanguage::TypeScript,
                            cx,
                        );
                    })),
            )
            .children(
                self.copied_code_status
                    .clone()
                    .map(crate::lance::view_support::note),
            );
        let question = if uses_vector {
            self.render_question(window, cx)
        } else {
            None
        };
        let explain_panel = self.render_explain_panel(LanceSection::Search, cx);
        let controls = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .children(question)
            .children(uses_vector.then(|| {
                let kind_hint =
                    self.form
                        .selected_descriptor()
                        .and_then(|descriptor| match descriptor.kind {
                            VectorColumnKind::Float32 => None,
                            VectorColumnKind::Float16 => Some(crate::localization::text(
                                "lance.search.vector_hint_float16",
                            )),
                            VectorColumnKind::Float64 => Some(crate::localization::text(
                                "lance.search.vector_hint_float64",
                            )),
                            VectorColumnKind::Binary => Some(crate::localization::format(
                                "lance.search.vector_hint_binary",
                                &[("bytes", &descriptor.dimensions.to_string())],
                            )),
                            VectorColumnKind::MultiVector => Some(crate::localization::format(
                                "lance.search.vector_hint_multi_vector",
                                &[("dimensions", &descriptor.dimensions.to_string())],
                            )),
                        });
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(2.0)))
                    .child(field(
                        "lance.search.raw_vector_label",
                        // Height comes from the state's auto-grow (3 to 6 rows,
                        // then it scrolls): a fixed height here let a long
                        // vector's rows paint over the controls below.
                        Textarea::new(&self.vector_input).into_any_element(),
                    ))
                    .children(kind_hint.map(crate::lance::view_support::note))
                    .into_any_element()
            }))
            .child(essentials)
            .child(options)
            .children(parts.notes)
            .child(run_row)
            .children(explain_panel)
            .child(parts.lower)
            .into_any_element();
        let validation = self.search_validation.as_ref().map(|error| {
            div()
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(4.0)))
                .text_color(Theme::error())
                .text_size(px(Theme::font_size_ratio(0.85)))
                .child(search_validation_text(error))
                .into_any_element()
        });
        if owns_results {
            let custom_hybrid_active = mode == PlaygroundMode::Hybrid
                && self
                    .search_playground
                    .as_ref()
                    .is_some_and(|slot| slot.hybrid.active);
            let results = if custom_hybrid_active {
                let slot = self.search_playground.as_ref().expect("slot exists");
                if let Some(error) = &slot.hybrid.error {
                    self.render_error(error, cx)
                } else if let Some(grid) = &slot.hybrid.grid {
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .children(slot.hybrid.summary.clone().map(|text| {
                            div()
                                .px(px(Theme::scaled(12.0)))
                                .py(px(Theme::scaled(4.0)))
                                .child(crate::lance::view_support::note(text))
                        }))
                        .child(filling_grid(grid))
                        .into_any_element()
                } else if slot.hybrid.operation.is_active() {
                    div()
                        .px(px(Theme::scaled(12.0)))
                        .py(px(Theme::scaled(8.0)))
                        .child(crate::lance::view_support::note(crate::localization::text(
                            "lance.search.hybrid.running",
                        )))
                        .into_any_element()
                } else {
                    panel.read(cx).results_element()
                }
            } else {
                panel.read(cx).results_element()
            };
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(controls)
                .children(validation)
                .child(results)
                .into_any_element();
        }
        let summary = self.search_result.as_ref().map(|result| {
            let execution = match result.provenance.execution {
                SearchExecution::Exact => "lance.search.execution_exact",
                SearchExecution::Ann => "lance.search.execution_ann",
                SearchExecution::FullText => "lance.search.execution_full_text",
                SearchExecution::HybridRrf => "lance.search.execution_hybrid_rrf",
                SearchExecution::Unknown => "lance.search.execution_unknown",
            };
            let best = crate::lance::search_playground::best_match(
                &result.table.columns,
                &result.table.rows,
                &self.retrieval_id_column(),
            );
            let verdict = crate::lance::view_support::verdict_line(
                crate::lance::search_playground::search_verdict_text(
                    result.table.rows.len(),
                    result.elapsed_ms,
                    result.table.resolved_version,
                    self.schema_metadata
                        .as_ref()
                        .map(|schema| schema.resolved_version),
                    best.as_ref(),
                ),
                crate::lance::view_support::VerdictTone::Neutral,
            );
            div()
                .flex()
                .flex_col()
                .child(crate::lance::view_support::verdict_inset(verdict))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(2.0)))
                        .px(px(Theme::scaled(12.0)))
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        // How it ran and how to read the score sit behind the
                        // panel's "About this search" disclosure; the score header
                        // already says which way is better.
                        .when(about_open, |summary| {
                            summary
                                .child(crate::localization::text(execution))
                                .child(score_semantics_text(
                                    &result.provenance.score.column,
                                    result.provenance.score.smaller_is_better,
                                ))
                                .children(
                                    filter_semantics_key(result.provenance.filter)
                                        .map(crate::localization::text),
                                )
                        }),
                )
                .into_any_element()
        });
        let body = if let Some(error) = &self.search_error {
            self.render_error(error, cx)
        } else if self.search_result.is_some() {
            self.render_grid_with_inspector(cx)
        } else {
            self.render_operation(LanceSection::Search, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(controls)
            .children(validation)
            .children(summary)
            .child(body)
            .into_any_element()
    }

    /// The Options disclosure: closed, one line naming the settings that
    /// differ from a fresh search ("approximate · filter set"); open, the
    /// vector column, execution, metric, text field and RRF k, then the
    /// filter and its stage. Each tab remembers whether it is open.
    fn render_search_options(
        &self,
        mode: PlaygroundMode,
        uses_vector: bool,
        panel_options: Vec<AnyElement>,
        filter_options: Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.search_options_open;
        let toggle = crate::lance::view_support::disclosure_toggle(
            "lance-search-options",
            "lance.search.options.toggle",
            open,
            cx.listener(|this, _, _, cx| {
                this.search_options_open = !this.search_options_open;
                cx.notify();
            }),
        );
        if !open {
            let summary = self.search_option_overrides(cx).summary();
            return div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(6.0)))
                .child(toggle)
                .children(
                    (!summary.is_empty())
                        .then(|| crate::lance::view_support::note(summary.join(" · "))),
                )
                .into_any_element();
        }
        let mut first = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .flex_shrink_0()
            .items_end()
            .gap(px(Theme::scaled(8.0)));
        if uses_vector {
            let badge = self.form.selected_descriptor().map(|descriptor| {
                div()
                    .px(px(Theme::scaled(6.0)))
                    .py(px(Theme::scaled(2.0)))
                    .mb(px(Theme::scaled(4.0)))
                    .rounded(px(Theme::scaled(4.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .text_size(px(Theme::font_size_ratio(0.75)))
                    .text_color(Theme::text_dim())
                    .child(vector_kind_badge(descriptor))
            });
            let metric_buttons = [
                (DistanceMetric::L2, "L2"),
                (DistanceMetric::Cosine, "Cosine"),
                (DistanceMetric::Dot, "Dot"),
                (DistanceMetric::Hamming, "Hamming"),
            ]
            .into_iter()
            .map(|(metric, label)| {
                let selected = self.form.metric == metric;
                let id = match metric {
                    DistanceMetric::L2 => "lance-metric-l2",
                    DistanceMetric::Cosine => "lance-metric-cosine",
                    DistanceMetric::Dot => "lance-metric-dot",
                    DistanceMetric::Hamming => "lance-metric-hamming",
                };
                let mut button =
                    Button::new(id)
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.form.metric != metric {
                                this.form.metric = metric;
                                this.selects_dirty = true;
                                this.invalidate_search(cx);
                            }
                        }));
                if selected {
                    button = button.primary();
                }
                button.into_any_element()
            });
            first = first
                .child(field(
                    "lance.search.vector_column_label",
                    Select::new(&self.vector_select)
                        .w(px(Theme::scaled(220.0)))
                        .into_any_element(),
                ))
                .children(badge)
                .child(field(
                    "lance.search.metric_selector_label",
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(Theme::scaled(4.0)))
                        .children(metric_buttons)
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.execution_label",
                    Select::new(&self.mode_select)
                        .w(px(Theme::scaled(160.0)))
                        .into_any_element(),
                ));
        }
        let first = first.children(panel_options);
        let hybrid_rows = (mode == PlaygroundMode::Hybrid)
            .then_some(self.search_playground.as_ref())
            .flatten()
            .map(|slot| {
                let fusion_row = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.search.hybrid.fusion_strategy_label",
                        Select::new(&slot.hybrid.fusion_select)
                            .w(px(Theme::scaled(170.0)))
                            .into_any_element(),
                    ))
                    .child(match self.form.hybrid.fusion_kind {
                        HybridFusionKind::Rrf => field(
                            "lance.search.hybrid.rrf_k_label",
                            Input::new(&slot.hybrid.rrf_k_input)
                                .w(px(Theme::scaled(90.0)))
                                .into_any_element(),
                        ),
                        HybridFusionKind::Linear => field(
                            "lance.search.hybrid.vector_weight_label",
                            Input::new(&slot.hybrid.vector_weight_input)
                                .w(px(Theme::scaled(110.0)))
                                .into_any_element(),
                        ),
                    })
                    .child(field(
                        "lance.search.hybrid.reranker_label",
                        Select::new(&slot.hybrid.reranker_select)
                            .w(px(Theme::scaled(160.0)))
                            .into_any_element(),
                    ));
                let reranker_fields =
                    (self.form.hybrid.reranker_kind != RerankerKind::None).then(|| {
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_end()
                            .gap(px(Theme::scaled(8.0)))
                            .child(field(
                                "lance.search.hybrid.reranker_endpoint_label",
                                Input::new(&slot.hybrid.reranker_endpoint_input)
                                    .w(px(Theme::scaled(220.0)))
                                    .into_any_element(),
                            ))
                            .child(field(
                                "lance.search.hybrid.reranker_model_label",
                                Input::new(&slot.hybrid.reranker_model_input)
                                    .w(px(Theme::scaled(190.0)))
                                    .into_any_element(),
                            ))
                            .child(field(
                                "lance.search.hybrid.reranker_top_n_label",
                                Input::new(&slot.hybrid.reranker_top_n_input)
                                    .w(px(Theme::scaled(84.0)))
                                    .into_any_element(),
                            ))
                            .child(field(
                                "lance.search.hybrid.reranker_api_key_label",
                                Input::new(&slot.hybrid.reranker_api_key_input)
                                    .mask_toggle()
                                    .w(px(Theme::scaled(180.0)))
                                    .into_any_element(),
                            ))
                    });
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(6.0)))
                    .child(fusion_row)
                    .children(reranker_fields)
                    .into_any_element()
            });
        let tuning_row = uses_vector.then(|| {
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .flex_shrink_0()
                .items_end()
                .gap(px(Theme::scaled(8.0)))
                .child(field(
                    "lance.search.nprobes_label",
                    Input::new(&self.nprobes_input)
                        .w(px(Theme::scaled(84.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.refine_factor_label",
                    Input::new(&self.refine_factor_input)
                        .w(px(Theme::scaled(92.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.ef_label",
                    Input::new(&self.ef_input)
                        .w(px(Theme::scaled(84.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.distance_min_label",
                    Input::new(&self.distance_min_input)
                        .w(px(Theme::scaled(92.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.distance_max_label",
                    Input::new(&self.distance_max_input)
                        .w(px(Theme::scaled(92.0)))
                        .into_any_element(),
                ))
                .child(
                    gpui_component::checkbox::Checkbox::new("lance-search-fast-search")
                        .label(crate::localization::text("lance.search.fast_search_label"))
                        .checked(self.form.fast_search)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.form.fast_search = *checked;
                            this.copied_code_status = None;
                            this.invalidate_search(cx);
                        })),
                )
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(toggle)
            .child(first)
            .children(hybrid_rows)
            .children(tuning_row)
            .when(!filter_options.is_empty(), |column| {
                column.child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .items_end()
                        .gap(px(Theme::scaled(8.0)))
                        .children(filter_options),
                )
            })
            .into_any_element()
    }

    fn copy_search_code(
        &mut self,
        language: sqlly_retrieval::codegen::RetrievalCodeLanguage,
        cx: &mut Context<Self>,
    ) {
        let (mode, query_text, fts_column, rrf_k) = match &self.search_playground {
            Some(slot) => {
                let draft = slot.panel.read(cx).draft();
                let rrf_k = draft.rank_constant.trim().parse::<u32>().ok();
                (
                    draft.mode,
                    Some(draft.text_query.clone()),
                    draft.text_column.clone(),
                    rrf_k,
                )
            }
            None => (PlaygroundMode::Vector, None, None, None),
        };
        let resolved_version = self
            .schema_metadata
            .as_ref()
            .map(|schema| schema.resolved_version)
            .or(self.form.pinned_version)
            .or(self.version)
            .unwrap_or(1);
        let connection_id = self.profile.id.0.to_string();
        let (config, resolved) = match self.form.build_codegen_inputs(
            &connection_id,
            &self.table,
            resolved_version,
            mode,
            query_text.as_deref(),
            fts_column.as_deref(),
            rrf_k,
        ) {
            Ok(inputs) => inputs,
            Err(error) => {
                self.search_validation = Some(error);
                self.copied_code_status = None;
                cx.notify();
                return;
            }
        };
        match sqlly_retrieval::codegen::generate_retrieval_code(language, &config, &resolved) {
            Ok(sqlly_retrieval::codegen::CodegenOutcome::Generated(generated)) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(generated.code));
                self.search_validation = None;
                let lang_name = match language {
                    sqlly_retrieval::codegen::RetrievalCodeLanguage::Python => "Python",
                    sqlly_retrieval::codegen::RetrievalCodeLanguage::Rust => "Rust",
                    sqlly_retrieval::codegen::RetrievalCodeLanguage::TypeScript => "TypeScript",
                };
                self.copied_code_status = Some(crate::localization::format(
                    "lance.search.copied_code_status",
                    &[("language", lang_name)],
                ));
                cx.notify();
            }
            Ok(sqlly_retrieval::codegen::CodegenOutcome::Unsupported(unsupported)) => {
                self.search_validation =
                    Some(SearchValidationError::TuningParam(unsupported.reason));
                self.copied_code_status = None;
                cx.notify();
            }
            Err(error) => {
                self.search_validation =
                    Some(SearchValidationError::TuningParam(error.to_string()));
                self.copied_code_status = None;
                cx.notify();
            }
        }
    }

    /// The Options settings that differ from a fresh search's.
    fn search_option_overrides(
        &self,
        cx: &App,
    ) -> crate::lance::search_playground::OptionOverrides {
        let first_column = self.form.vectors.first().map(|vector| vector.path.as_str());
        let vector_column = self
            .form
            .vector_column
            .clone()
            .filter(|column| first_column.is_some_and(|first| first != column));
        let approximate = self.form.mode == SearchMode::Approximate;
        match &self.search_playground {
            Some(slot) => slot
                .panel
                .read(cx)
                .option_overrides(vector_column, approximate),
            None => crate::lance::search_playground::OptionOverrides::default(),
        }
    }

    pub(super) fn render_detective(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(view) = &self.detective_view {
            return view.clone().into_any_element();
        }
        if let Some(error) = &self.retrieval_error {
            return self.render_error(error, cx);
        }
        self.render_empty("lance.detective.query_empty")
    }

    pub(super) fn render_search_lab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(view) = &self.search_lab_view {
            return view.clone().into_any_element();
        }
        if let Some(error) = &self.retrieval_error {
            return self.render_error(error, cx);
        }
        if self.lab_baseline.template().is_some() {
            return self.render_empty("lance.search_lab.results_empty");
        }
        // The lab's baseline and query suite come from a Search-tab run.
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .text_color(Theme::text_dim())
            .child(crate::localization::text("lance.search_lab.needs_search"))
            .child(
                Button::new("lance-search-lab-go-to-search")
                    .label(crate::localization::text(
                        "lance.search_lab.go_to_search_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_section(LanceSection::Search, cx);
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_management(&mut self) -> AnyElement {
        self.management_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_time_machine(&mut self) -> AnyElement {
        self.time_machine_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_index_lab(&mut self) -> AnyElement {
        self.index_lab_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_observatory(&mut self) -> AnyElement {
        self.observatory_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_media(&mut self) -> AnyElement {
        self.media_view.as_ref().map_or_else(
            || div().flex_1().into_any_element(),
            |view| view.clone().into_any_element(),
        )
    }

    pub(super) fn render_grid_with_inspector(&self, _cx: &mut Context<Self>) -> AnyElement {
        let Some((_, grid)) = self.active_table() else {
            return div().flex_1().into_any_element();
        };
        if !self.inspector_visible {
            return div()
                .flex_1()
                .min_h_0()
                .child(filling_grid(grid))
                .into_any_element();
        }
        if self.inspector_expanded {
            return div()
                .flex_1()
                .min_h_0()
                .child(self.inspector.clone())
                .into_any_element();
        }
        match self.inspector_side {
            DockSide::Right => div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_w_0().min_h_0().child(filling_grid(grid)))
                .child(
                    div()
                        .w(px(Theme::scaled(360.0)))
                        .h_full()
                        .border_l_1()
                        .border_color(Theme::border())
                        .child(self.inspector.clone()),
                )
                .into_any_element(),
            DockSide::Bottom => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_h_0().child(filling_grid(grid)))
                .child(
                    div()
                        .h(px(Theme::scaled(260.0)))
                        .border_t_1()
                        .border_color(Theme::border())
                        .child(self.inspector.clone()),
                )
                .into_any_element(),
        }
    }
}

/// One sentence naming the score column ("_distance: lower values are
/// better."), not the column followed by a second "Distance:" label.
pub(super) fn score_semantics_text(column: &str, smaller_is_better: bool) -> String {
    let key = if smaller_is_better {
        "lance.search.distance_semantics"
    } else {
        "lance.search.similarity_semantics"
    };
    crate::localization::format(key, &[("column", column)])
}
