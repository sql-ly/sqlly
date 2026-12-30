//! The search playground controls hosted by the table view's Search section
//! (spec 6.7): query mode (vector, filtered vector, full-text, hybrid),
//! index-aware full-text field, compatible metrics, filter stage, RRF rank
//! constant, and named saved searches. Vector inputs stay in the table view's
//! form; this panel owns everything else and runs full-text and hybrid
//! searches itself, since they return differently shaped results.

use gpui::{AppContext as _, Context, Entity, EventEmitter, Subscription, Window};
use gpui_component::IndexPath;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::select::{SelectEvent, SelectState};
use gpui_component::slider::{SliderEvent, SliderState};
use sqlly_core::ConnectionProfile;
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::{CancellationToken, DistanceMetric, IndexList, LanceAdapter, SearchRequest};

use super::backend::{BackendError, BackendResult};
use super::op_host;
use super::view_model::{LanceErrorKind, OperationState};

pub mod backend;
pub mod model;
mod render;
mod saved;

use backend::PlaygroundRows;
pub use model::*;
pub use render::PlaygroundParts;
pub(crate) use render::filter_semantics_key;

#[derive(Debug, Clone)]
pub enum PlaygroundEvent {
    /// The mode, filter or stage changed; the vector form must pick up
    /// [`SearchPlaygroundPanel::vector_filter`] and drop stale results.
    DraftChanged,
    /// The user (or a compatibility change) picked this metric.
    MetricChanged(DistanceMetric),
    /// Enter in the query text box.
    RunRequested,
    /// A saved search was opened; the vector form must take its half.
    Load(Box<LoadedSearch>),
    /// The "About this search" disclosure opened or closed; the vector
    /// result summary the table view draws follows it.
    AboutToggled,
}

/// What the table view knows that the panel needs, pushed on every render.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaygroundContext {
    pub connection_id: String,
    pub table: String,
    /// The version the tab is pinned to, if any.
    pub tab_version: Option<u64>,
    /// The latest resolved dataset version the tab has seen.
    pub resolved_version: Option<u64>,
    pub vector: VectorSnapshot,
    pub indexes: Option<IndexList>,
    /// Full-text and hybrid run through the main-branch retrieval adapter,
    /// which a branch checkout cannot use.
    pub branch_checkout: bool,
    /// The column the verdict names the best match by (the ID role).
    pub id_column: String,
    /// The chosen vector column holds bits, which only Hamming compares.
    pub binary_vector: bool,
}

pub struct SearchPlaygroundPanel {
    profile: ConnectionProfile,
    /// Opened on the first full-text or hybrid run and reused.
    adapter: Option<LanceAdapter>,
    draft: PlaygroundDraft,
    context: Option<PlaygroundContext>,
    full_text_columns: Vec<String>,
    metric_choice: MetricChoice,
    /// The mode `metric_choice` was worked out for.
    metric_mode: PlaygroundMode,
    metric: DistanceMetric,
    /// Version a loaded saved search pins the next run to.
    pinned_version: Option<u64>,
    inputs_missing: bool,
    /// Whether the "About this search" explanations are expanded.
    about_open: bool,
    mode_select: Entity<SelectState<Vec<String>>>,
    metric_select: Entity<SelectState<Vec<String>>>,
    /// The labels `metric_select` shows now.
    metric_labels: Vec<String>,
    text_column_select: Entity<SelectState<Vec<String>>>,
    stage_select: Entity<SelectState<Vec<String>>>,
    fusion_select: Entity<SelectState<Vec<String>>>,
    reranker_select: Entity<SelectState<Vec<String>>>,
    text_input: Entity<InputState>,
    filter_input: Entity<InputState>,
    rank_input: Entity<InputState>,
    vector_weight_input: Entity<InputState>,
    vector_weight_slider: Entity<SliderState>,
    reranker_model_input: Entity<InputState>,
    reranker_endpoint_input: Entity<InputState>,
    reranker_top_n_input: Entity<InputState>,
    reranker_api_key_input: Entity<InputState>,
    operation: OperationState,
    rows: Option<PlaygroundRows>,
    grid: Option<Entity<SqllyDataTable>>,
    error: Option<BackendError>,
    validation: Option<PlaygroundError>,
    saved: saved::SavedSearches,
    syncing: bool,
    /// The mode changed without the select (a "search like this row" or a
    /// typed question); the next render moves the select.
    mode_select_dirty: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PlaygroundEvent> for SearchPlaygroundPanel {}

fn select(
    items: Vec<String>,
    selected: Option<usize>,
    window: &mut Window,
    cx: &mut Context<SearchPlaygroundPanel>,
) -> Entity<SelectState<Vec<String>>> {
    cx.new(|cx| SelectState::new(items, selected.map(IndexPath::new), window, cx))
}

fn selected_row(
    select: &Entity<SelectState<Vec<String>>>,
    event: &SelectEvent<Vec<String>>,
    cx: &gpui::App,
) -> Option<usize> {
    let SelectEvent::Confirm(Some(_)) = event else {
        return None;
    };
    select.read(cx).selected_index(cx).map(|index| index.row)
}

impl SearchPlaygroundPanel {
    pub fn new(profile: ConnectionProfile, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mode_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    PLAYGROUND_MODES
                        .iter()
                        .map(|mode| crate::localization::text(mode_label_key(*mode)))
                        .collect()
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let stage_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    FILTER_STAGES
                        .iter()
                        .map(|stage| crate::localization::text(stage_label_key(*stage)))
                        .collect()
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let metric_select = select(
            ALL_METRICS.iter().map(|m| metric_label(*m)).collect(),
            Some(0),
            window,
            cx,
        );
        let text_column_select = select(Vec::new(), None, window, cx);
        let text_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.playground.text_query_placeholder",
            ))
        });
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.playground.filter_placeholder",
            ))
        });
        let rank_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(DEFAULT_RRF_RANK_CONSTANT.to_string())
        });
        let fusion_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    PLAYGROUND_FUSION_STRATEGIES
                        .iter()
                        .map(|strategy| crate::localization::text(strategy.label_key()))
                        .collect()
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let vector_weight_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(format!("{DEFAULT_LINEAR_VECTOR_WEIGHT:.1}"))
        });
        let vector_weight_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(1.0)
                .step(0.05)
                .default_value(DEFAULT_LINEAR_VECTOR_WEIGHT)
        });
        let reranker_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    PLAYGROUND_RERANKER_PROVIDERS
                        .iter()
                        .map(|provider| crate::localization::text(provider.label_key()))
                        .collect()
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let reranker_model_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.hybrid.reranker_model_placeholder",
            ))
        });
        let reranker_endpoint_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.hybrid.reranker_endpoint_placeholder",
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
        let saved = saved::SavedSearches::new(window, cx);
        let mut subscriptions = saved.subscriptions(window, cx);
        subscriptions.push(cx.subscribe_in(
            &mode_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                if this.syncing {
                    return;
                }
                if let Some(mode) =
                    selected_row(select, event, cx).and_then(|row| PLAYGROUND_MODES.get(row))
                {
                    this.set_mode(*mode, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &stage_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                if this.syncing {
                    return;
                }
                if let Some(stage) =
                    selected_row(select, event, cx).and_then(|row| FILTER_STAGES.get(row))
                    && this.draft.stage != *stage
                {
                    this.draft.stage = *stage;
                    this.draft_changed(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &metric_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                if this.syncing {
                    return;
                }
                if let Some(metric) = selected_row(select, event, cx)
                    .and_then(|row| this.metric_choice.allowed.get(row).copied())
                    && this.metric != metric
                {
                    this.metric = metric;
                    this.clear_results();
                    cx.emit(PlaygroundEvent::MetricChanged(metric));
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &text_column_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                if this.syncing {
                    return;
                }
                if let Some(column) = selected_row(select, event, cx)
                    .and_then(|row| this.full_text_columns.get(row).cloned())
                    && this.draft.text_column.as_ref() != Some(&column)
                {
                    this.draft.text_column = Some(column);
                    this.draft_changed(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &fusion_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _, cx| {
                if this.syncing {
                    return;
                }
                if let Some(strategy) = selected_row(select, event, cx)
                    .and_then(|row| PLAYGROUND_FUSION_STRATEGIES.get(row))
                    && this.draft.fusion_strategy != *strategy
                {
                    this.draft.fusion_strategy = *strategy;
                    this.draft_changed(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, window, cx| {
                if this.syncing {
                    return;
                }
                if let Some(provider) = selected_row(select, event, cx)
                    .and_then(|row| PLAYGROUND_RERANKER_PROVIDERS.get(row))
                    && this.draft.reranker_provider != *provider
                {
                    this.draft.switch_reranker(*provider);
                    let shown = [
                        (&this.reranker_api_key_input, String::new()),
                        (
                            &this.reranker_model_input,
                            this.draft.reranker_model.clone(),
                        ),
                        (
                            &this.reranker_endpoint_input,
                            this.draft.reranker_endpoint.clone(),
                        ),
                    ]
                    .map(|(input, value)| (input.clone(), value));
                    this.syncing = true;
                    for (input, value) in shown {
                        input.update(cx, |input, cx| input.set_value(value, window, cx));
                    }
                    this.syncing = false;
                    this.draft_changed(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &vector_weight_slider,
            window,
            |this, _state, event: &SliderEvent, window, cx| {
                if this.syncing {
                    return;
                }
                let SliderEvent::Change(value) = event else {
                    return;
                };
                let formatted = format!("{:.2}", value.start().clamp(0.0, 1.0));
                if this.draft.vector_weight != formatted {
                    this.draft.vector_weight = formatted.clone();
                    this.syncing = true;
                    this.vector_weight_input
                        .update(cx, |input, cx| input.set_value(formatted, window, cx));
                    this.syncing = false;
                    this.draft_changed(cx);
                }
            },
        ));
        for (input, slot) in [
            (&text_input, DraftText::Query),
            (&filter_input, DraftText::Filter),
            (&rank_input, DraftText::RankConstant),
            (&vector_weight_input, DraftText::VectorWeight),
            (&reranker_model_input, DraftText::RerankerModel),
            (&reranker_endpoint_input, DraftText::RerankerEndpoint),
            (&reranker_top_n_input, DraftText::RerankerTopN),
            (&reranker_api_key_input, DraftText::RerankerApiKey),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        if this.syncing {
                            return;
                        }
                        let value = input.read(cx).value().to_string();
                        let target = match slot {
                            DraftText::Query => &mut this.draft.text_query,
                            DraftText::Filter => &mut this.draft.filter,
                            DraftText::RankConstant => &mut this.draft.rank_constant,
                            DraftText::VectorWeight => &mut this.draft.vector_weight,
                            DraftText::RerankerModel => &mut this.draft.reranker_model,
                            DraftText::RerankerEndpoint => &mut this.draft.reranker_endpoint,
                            DraftText::RerankerTopN => &mut this.draft.reranker_top_n,
                            DraftText::RerankerApiKey => &mut this.draft.reranker_api_key,
                        };
                        if *target != value {
                            *target = value;
                            if matches!(slot, DraftText::VectorWeight)
                                && let Ok(weight) = this.draft.linear_vector_weight()
                            {
                                this.vector_weight_slider.update(cx, |slider, cx| {
                                    slider.set_value(weight, window, cx);
                                });
                            }
                            this.draft_changed(cx);
                        }
                    }
                    InputEvent::PressEnter { .. } => cx.emit(PlaygroundEvent::RunRequested),
                    _ => {}
                },
            ));
        }
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, window, cx| {
                this.saved.mark_select_dirty();
                this.sync_metrics(window, cx);
                cx.notify();
            },
        ));
        Self {
            profile,
            adapter: None,
            draft: PlaygroundDraft::default(),
            context: None,
            full_text_columns: Vec::new(),
            metric_choice: compatible_metrics(
                None,
                None,
                sqlly_lance::SearchMode::Exact,
                PlaygroundMode::Vector,
            ),
            metric_mode: PlaygroundMode::Vector,
            metric: DistanceMetric::L2,
            pinned_version: None,
            inputs_missing: false,
            mode_select,
            metric_select,
            metric_labels: Vec::new(),
            text_column_select,
            stage_select,
            fusion_select,
            reranker_select,
            text_input,
            filter_input,
            rank_input,
            vector_weight_input,
            vector_weight_slider,
            reranker_model_input,
            reranker_endpoint_input,
            reranker_top_n_input,
            reranker_api_key_input,
            operation: OperationState::default(),
            rows: None,
            grid: None,
            error: None,
            validation: None,
            saved,
            syncing: false,
            mode_select_dirty: false,
            closed: false,
            about_open: false,
            _subscriptions: subscriptions,
        }
    }

    /// Whether the "About this search" explanations are expanded.
    pub fn about_open(&self) -> bool {
        self.about_open
    }

    pub fn toggle_about(&mut self, cx: &mut Context<Self>) {
        self.about_open = !self.about_open;
        cx.emit(PlaygroundEvent::AboutToggled);
        cx.notify();
    }

    pub fn mode(&self) -> PlaygroundMode {
        self.draft.mode
    }

    /// The Options settings that differ from a fresh search's, with the
    /// table view's vector column (when not the first) and execution.
    pub fn option_overrides(
        &self,
        vector_column: Option<String>,
        approximate: bool,
    ) -> OptionOverrides {
        let allowed = &self.metric_choice.allowed;
        let metric =
            (allowed.len() > 1 && allowed.first() != Some(&self.metric)).then_some(self.metric);
        OptionOverrides::for_mode(
            self.draft.mode,
            vector_column,
            approximate,
            metric,
            &self.draft,
            &self.full_text_columns,
        )
    }

    #[cfg(test)]
    pub(in crate::lance) fn shown_metrics(&self) -> &[String] {
        &self.metric_labels
    }

    pub fn draft(&self) -> &PlaygroundDraft {
        &self.draft
    }

    /// The version the next run reads: a loaded saved search's pinned
    /// version, else the tab's.
    pub fn pinned_version(&self) -> Option<u64> {
        self.pinned_version
    }

    /// The filter the vector form should send, `None` when the draft has
    /// none or it does not validate (the run reports why).
    pub fn vector_filter(&self) -> Option<(String, bool)> {
        self.draft.filter().ok().flatten()
    }

    pub fn is_running(&self) -> bool {
        self.operation.is_active()
    }

    /// `true` when this mode returns its own result set.
    pub fn owns_results(&self) -> bool {
        matches!(
            self.draft.mode,
            PlaygroundMode::FullText | PlaygroundMode::Hybrid
        )
    }

    /// Takes the table view's current state; cheap when nothing changed.
    pub fn set_context(
        &mut self,
        context: PlaygroundContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Full-text mode has no metrics, so leaving it must bring them back
        // even when nothing else changed.
        if self.context.as_ref() == Some(&context) && self.metric_mode == self.draft.mode {
            return;
        }
        let indexes_changed = self
            .context
            .as_ref()
            .is_none_or(|old| old.indexes != context.indexes);
        let identity_changed = self.context.as_ref().is_none_or(|old| {
            old.connection_id != context.connection_id || old.table != context.table
        });
        if self.context.is_none() {
            self.metric = context.vector.metric;
        }
        self.context = Some(context);
        if indexes_changed {
            self.full_text_columns = full_text_columns(self.indexes());
            self.draft.set_full_text_columns(&self.full_text_columns);
            self.sync_text_columns(window, cx);
        }
        self.sync_metrics(window, cx);
        if identity_changed {
            self.reload_saved(cx);
        }
        cx.notify();
    }

    fn indexes(&self) -> Option<&IndexList> {
        self.context
            .as_ref()
            .and_then(|context| context.indexes.as_ref())
    }

    fn sync_text_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.syncing = true;
        let selected = self.draft.text_column.as_ref().and_then(|column| {
            self.full_text_columns
                .iter()
                .position(|candidate| candidate == column)
        });
        let items = self.full_text_columns.clone();
        self.text_column_select.update(cx, |select, cx| {
            select.set_items(items, window, cx);
            select.set_selected_index(selected.map(IndexPath::new), window, cx);
        });
        self.syncing = false;
    }

    /// Recomputes the compatible metrics; an incompatible current metric
    /// moves to the first compatible one and the table view is told.
    fn sync_metrics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(context) = &self.context else {
            return;
        };
        let choice = column_metrics(
            context.binary_vector,
            context.indexes.as_ref(),
            context.vector.vector_column.as_deref(),
            context.vector.execution,
            self.draft.mode,
        );
        if context.vector.metric != self.metric && choice.allowed.contains(&context.vector.metric) {
            self.metric = context.vector.metric;
        }
        let resolved = choice.resolve(self.metric);
        let changed_items = choice.allowed != self.metric_choice.allowed;
        self.metric_choice = choice;
        self.metric_mode = self.draft.mode;
        if let Some(metric) = resolved
            && metric != self.metric
        {
            self.metric = metric;
            cx.emit(PlaygroundEvent::MetricChanged(metric));
        }
        let selected = self
            .metric_choice
            .allowed
            .iter()
            .position(|metric| *metric == self.metric);
        let items: Vec<String> = self
            .metric_choice
            .allowed
            .iter()
            .map(|metric| metric_label(*metric))
            .collect();
        // Labels also change with the interface language.
        let changed_items = changed_items || items != self.metric_labels;
        self.metric_labels.clone_from(&items);
        self.syncing = true;
        self.metric_select.update(cx, |select, cx| {
            if changed_items {
                select.set_items(items, window, cx);
            }
            select.set_selected_index(selected.map(IndexPath::new), window, cx);
        });
        self.syncing = false;
    }

    /// Moves a full-text or hybrid draft to plain vector search for a vector
    /// the table view already holds and runs. The table view is not told
    /// (it would drop the search it is starting); the select follows on the
    /// next render.
    pub fn use_vector_mode(&mut self, cx: &mut Context<Self>) {
        if !self.owns_results() {
            return;
        }
        self.draft.mode = PlaygroundMode::Vector;
        self.mode_select_dirty = true;
        self.validation = None;
        self.clear_results();
        cx.notify();
    }

    fn sync_mode_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.mode_select_dirty) {
            return;
        }
        let row = PLAYGROUND_MODES
            .iter()
            .position(|mode| *mode == self.draft.mode);
        self.syncing = true;
        self.mode_select.update(cx, |select, cx| {
            select.set_selected_index(row.map(IndexPath::new), window, cx)
        });
        self.syncing = false;
    }

    pub(in crate::lance) fn set_mode(&mut self, mode: PlaygroundMode, cx: &mut Context<Self>) {
        if self.draft.mode == mode {
            return;
        }
        self.draft.mode = mode;
        self.draft_changed(cx);
    }

    fn draft_changed(&mut self, cx: &mut Context<Self>) {
        self.validation = None;
        self.clear_results();
        cx.emit(PlaygroundEvent::DraftChanged);
        cx.notify();
    }

    fn clear_results(&mut self) {
        self.operation.invalidate();
        self.rows = None;
        self.grid = None;
        self.error = None;
    }

    /// Shows a validation problem found by the table view's run path.
    pub fn show_validation(&mut self, error: PlaygroundError, cx: &mut Context<Self>) {
        self.validation = Some(error);
        cx.notify();
    }

    /// Clears the saved-search version pin (the user edited the search).
    pub fn clear_pin(&mut self, cx: &mut Context<Self>) {
        if self.pinned_version.take().is_some() {
            self.draft_changed(cx);
        }
    }

    /// Validates the draft for the vector paths. `Err` means the run must not
    /// start; the reason is shown here.
    pub fn check_vector_run(&mut self, cx: &mut Context<Self>) -> Result<(), PlaygroundError> {
        let result = self.draft.filter().map(|_| ());
        self.validation = result.err();
        cx.notify();
        result
    }

    /// Runs a full-text search at the pinned or the tab's version.
    pub fn run_full_text(&mut self, k: usize, cx: &mut Context<Self>) {
        let Some(context) = &self.context else {
            return;
        };
        let version = self.pinned_version.or(context.tab_version);
        match self
            .draft
            .full_text_request(&context.table, version, k, &self.full_text_columns)
        {
            Ok(request) => self.start(
                move |adapter, cancellation| async move {
                    backend::full_text_rows(&adapter, request, cancellation).await
                },
                cx,
            ),
            Err(error) => self.show_validation(error, cx),
        }
    }

    /// Runs a hybrid search around the table view's validated vector request
    /// (which already carries the version and the filter).
    pub fn run_hybrid(&mut self, vector: SearchRequest, cx: &mut Context<Self>) {
        let request = match self.draft.hybrid_request(vector, &self.full_text_columns) {
            Ok(request) => request,
            Err(error) => {
                self.show_validation(error, cx);
                return;
            }
        };
        // Top N belongs to the reranker, so it is only read with one.
        let rerank = self.draft.rerank_config().and_then(|config| {
            config
                .map(|config| Ok((config, self.draft.reranker_top_n()?)))
                .transpose()
        });
        let rerank = match rerank {
            Ok(rerank) => rerank,
            Err(error) => {
                self.show_validation(error, cx);
                return;
            }
        };
        let id_column = self
            .context
            .as_ref()
            .map(|context| context.id_column.clone());
        self.start(
            move |adapter, cancellation| async move {
                backend::hybrid_rows(&adapter, request, rerank, id_column, cancellation).await
            },
            cx,
        );
    }

    /// Opens the read adapter on first use (off the UI thread) and runs
    /// `run` with it under the playground operation.
    fn start<F, Fut>(&mut self, run: F, cx: &mut Context<Self>)
    where
        F: FnOnce(LanceAdapter, CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = BackendResult<PlaygroundRows>> + Send + 'static,
    {
        if self.closed {
            return;
        }
        self.validation = None;
        self.rows = None;
        self.grid = None;
        self.error = None;
        if self.branch_checkout() {
            self.error = Some(BackendError::deferred(
                LanceErrorKind::Unsupported,
                crate::localization::deferred_text("lance.search.playground.branch_unavailable"),
            ));
            cx.notify();
            return;
        }
        let profile = self.profile.clone();
        let cached = self.adapter.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.operation,
            move |cancellation| async move {
                let adapter = match cached {
                    Some(adapter) => adapter,
                    None => backend::open_adapter(&profile, &cancellation).await?,
                };
                let rows = run(adapter.clone(), cancellation).await?;
                Ok::<_, BackendError>((adapter, rows))
            },
            |this, generation, result, cx| {
                match result {
                    Ok((adapter, rows)) => {
                        this.adapter = Some(adapter);
                        if !this.operation.succeed(generation) {
                            return;
                        }
                        this.grid = crate::lance::view_support::search_result_grid(
                            &rows.table.columns,
                            &rows.table.rows,
                            cx,
                        );
                        this.rows = Some(rows);
                    }
                    Err(error) => {
                        let kind = error.kind;
                        op_host::record_failure(
                            &mut this.error,
                            &mut this.operation,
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

    fn branch_checkout(&self) -> bool {
        self.context
            .as_ref()
            .is_some_and(|context| context.branch_checkout)
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self.operation.cancel();
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.operation.close();
        self.saved.shutdown();
    }

    /// Puts a loaded saved search's playground half into the controls.
    fn apply_loaded(&mut self, loaded: &LoadedSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.syncing = true;
        self.draft = loaded.draft.clone();
        self.draft.set_full_text_columns(&self.full_text_columns);
        if let Some(column) = &loaded.draft.text_column
            && self.full_text_columns.contains(column)
        {
            self.draft.text_column = Some(column.clone());
        }
        self.pinned_version = loaded.version;
        self.inputs_missing = loaded.inputs_missing;
        if let Some(metric) = loaded.metric {
            self.metric = metric;
        }
        let mode_row = PLAYGROUND_MODES
            .iter()
            .position(|mode| *mode == self.draft.mode);
        let stage_row = FILTER_STAGES
            .iter()
            .position(|stage| *stage == self.draft.stage);
        let fusion_row = PLAYGROUND_FUSION_STRATEGIES
            .iter()
            .position(|strategy| *strategy == self.draft.fusion_strategy);
        let reranker_row = PLAYGROUND_RERANKER_PROVIDERS
            .iter()
            .position(|provider| *provider == self.draft.reranker_provider);
        self.mode_select.update(cx, |select, cx| {
            select.set_selected_index(mode_row.map(IndexPath::new), window, cx)
        });
        self.stage_select.update(cx, |select, cx| {
            select.set_selected_index(stage_row.map(IndexPath::new), window, cx)
        });
        self.fusion_select.update(cx, |select, cx| {
            select.set_selected_index(fusion_row.map(IndexPath::new), window, cx)
        });
        self.reranker_select.update(cx, |select, cx| {
            select.set_selected_index(reranker_row.map(IndexPath::new), window, cx)
        });
        let (text, filter, rank, weight, reranker_model, reranker_endpoint, reranker_api_key) = (
            self.draft.text_query.clone(),
            self.draft.filter.clone(),
            self.draft.rank_constant.clone(),
            self.draft.vector_weight.clone(),
            self.draft.reranker_model.clone(),
            self.draft.reranker_endpoint.clone(),
            self.draft.reranker_api_key.clone(),
        );
        self.text_input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        self.filter_input
            .update(cx, |input, cx| input.set_value(filter, window, cx));
        self.rank_input
            .update(cx, |input, cx| input.set_value(rank, window, cx));
        self.vector_weight_input
            .update(cx, |input, cx| input.set_value(weight, window, cx));
        let slider_weight = self
            .draft
            .linear_vector_weight()
            .unwrap_or(DEFAULT_LINEAR_VECTOR_WEIGHT);
        self.vector_weight_slider
            .update(cx, |slider, cx| slider.set_value(slider_weight, window, cx));
        self.reranker_model_input
            .update(cx, |input, cx| input.set_value(reranker_model, window, cx));
        self.reranker_endpoint_input.update(cx, |input, cx| {
            input.set_value(reranker_endpoint, window, cx)
        });
        let reranker_top_n = self.draft.reranker_top_n.clone();
        self.reranker_top_n_input
            .update(cx, |input, cx| input.set_value(reranker_top_n, window, cx));
        self.reranker_api_key_input.update(cx, |input, cx| {
            input.set_value(reranker_api_key, window, cx)
        });
        self.syncing = false;
        self.sync_text_columns(window, cx);
        self.sync_metrics(window, cx);
        self.validation = None;
        self.clear_results();
        cx.emit(PlaygroundEvent::DraftChanged);
        cx.emit(PlaygroundEvent::Load(Box::new(loaded.clone())));
        cx.notify();
    }
}

#[derive(Clone, Copy)]
enum DraftText {
    Query,
    Filter,
    RankConstant,
    VectorWeight,
    RerankerModel,
    RerankerEndpoint,
    RerankerTopN,
    RerankerApiKey,
}

impl Drop for SearchPlaygroundPanel {
    fn drop(&mut self) {
        self.shutdown();
    }
}
