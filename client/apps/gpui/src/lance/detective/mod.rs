#[path = "detective_model.rs"]
mod detective_model;

use std::future::Future;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, IntoElement, Render, Subscription,
    Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Icon, IconName, IndexPath, Selectable as _, Sizable as _};
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::CancellationToken;
use sqlly_retrieval::codegen::{CodegenOutcome, RetrievalCodeLanguage, generate_retrieval_code};
use sqlly_retrieval::detective::{
    CounterfactualQuery, CounterfactualQueryKind, DetectiveCase, DetectiveStage, EvidenceTree,
};
use sqlly_retrieval::{
    EvidenceSource, EvidenceStatus, EvidenceUnavailable, ExecutionMode, FilterStage, LatencySource,
    SearchOutcome, SearchRun, VectorMetric,
};

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid};

use super::backend::{BackendError, BackendResult, TableRows};
use super::model::VectorInputError;
use super::op_host::{self, ExportHost, ExportSlots, ExportSuccess};
use super::search_lab::LabBaseline;
use super::view_model::{LanceErrorKind, OperationPhase, OperationState};
use super::view_support::filling_grid;
use super::view_support::{
    VerdictTone, beside_inputs, cancel_button, column, disabled_because, disclosure_toggle, field,
    ghost_disabled_because, natural_width, primary_row_button, verdict_line,
};
use detective_model::{
    CounterfactualParameter, DetectiveForm, DetectiveValidation, FilterValueEdit, OutcomeChange,
    PlacementCase, ScoreMeaning, TreeExpansion, TreeRow, cited_check, editable_filter,
    expected_placement, initial_filter_values, isolate_counterfactual, likely_cause,
    lost_after_retrieval, outcome_change, score_meaning, stage_of, verdict_tone, visible_rows,
};
use replay_load::ReplayLoadError;
use sqlly_services::retrieval_lab::detective::TargetFilterAcceptance;

mod filter_edit;
mod grids;
mod handoff;
mod operations;
mod render;
mod render_diagnosis;
mod replay_load;
mod source;
mod text;
use super::view_support::{readable_inline, readable_lines, readable_map_split, readable_split};
use crate::lance::query_input_model::QueryInputMode;
use grids::*;
use source::SourceControls;
use text::*;

pub use detective_model::{
    CounterfactualRequest, DetectiveDiagnosis, DetectiveQuerySource, DetectiveSearchRequest,
    ResolvedDetectiveQuery, VectorQueryTemplate,
};
pub use handoff::{DetectiveEvent, SearchHandoff};

#[async_trait::async_trait]
pub trait DetectiveBackend: Send + Sync + 'static {
    /// The ID column search hits are keyed by (the table's confirmed or
    /// inferred ID role), used as the form's default ID column.
    fn default_id_column(&self) -> Option<String> {
        None
    }

    async fn search(
        &self,
        request: DetectiveSearchRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRun>;

    async fn diagnose(
        &self,
        case: DetectiveCase,
        cancellation: CancellationToken,
    ) -> BackendResult<DetectiveDiagnosis>;

    /// Turn a text or row query into the raw query vector, with measured
    /// evidence of how it was obtained.
    async fn resolve_query(
        &self,
        source: DetectiveQuerySource,
        template: VectorQueryTemplate,
        cancellation: CancellationToken,
    ) -> BackendResult<ResolvedDetectiveQuery>;

    async fn counterfactual(
        &self,
        request: CounterfactualRequest,
        cancellation: CancellationToken,
    ) -> BackendResult<SearchRun>;

    /// Whether the case's expected record passes each filter at the case's
    /// pinned version (bounded read-only lookups, labeled counterfactual).
    async fn filter_acceptance(
        &self,
        case: DetectiveCase,
        filters: Vec<String>,
        cancellation: CancellationToken,
    ) -> BackendResult<TargetFilterAcceptance> {
        let _ = (case, filters, cancellation);
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            "this backend cannot check filters against the expected record",
        ))
    }
}

/// The outcome of a filter-value counterfactual's record check: `None`
/// when no expected record was entered, so the check did not run.
type FilterAcceptanceOutcome = Option<BackendResult<TargetFilterAcceptance>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetectiveSection {
    Query,
    Diagnosis,
    Counterfactual,
}

impl DetectiveSection {
    const ALL: [Self; 3] = [Self::Query, Self::Diagnosis, Self::Counterfactual];

    fn index(self) -> usize {
        match self {
            Self::Query => 0,
            Self::Diagnosis => 1,
            Self::Counterfactual => 2,
        }
    }

    fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }
}

#[derive(Debug, Clone, Copy)]
enum DetectiveOperation {
    Search,
    Diagnosis,
    Counterfactual,
}

#[derive(Debug, Clone)]
enum ExportRequest {
    Replay(Box<DetectiveCase>),
    Code {
        run: Box<SearchRun>,
        language: RetrievalCodeLanguage,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EvidenceNotice {
    RawCopied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EvidenceCacheKey {
    pub(super) diagnosis_revision: u64,
    pub(super) selected_check: String,
    pub(super) chrome_revision: u64,
}

#[derive(Debug)]
pub(super) struct EvidenceRenderCache {
    pub(super) key: EvidenceCacheKey,
    pub(super) expected_plain: String,
    pub(super) actual_plain: String,
    pub(super) scope_plain: String,
    pub(super) internal: String,
    /// Formatted raw JSON, computed lazily when `raw_open` is enabled.
    pub(super) raw_json: Option<String>,
    /// Formatted search lines for the selected counterfactual query index.
    pub(super) counterfactual: Option<(usize, Option<String>)>,
}

pub struct RetrievalDetectiveView {
    backend: Arc<dyn DetectiveBackend>,
    form: DetectiveForm,
    /// The version the tab opened at (the page breadcrumb shows it); the
    /// header names the form's version only when a replay moved it.
    tab_version: u64,
    section: DetectiveSection,
    original_run: Option<SearchRun>,
    /// The latest Search-tab run, adopted as the original run unless the
    /// user keeps the current one (Keep this search).
    search_follow: LabBaseline<SearchRun>,
    /// `search_follow` revision last adopted.
    followed_revision: u64,
    /// Opened from RAG Traces: where the traced run lost the expected
    /// record, shown under the verdict.
    trace_finding: Option<crate::lance::traces::TraceSeedFinding>,
    /// Opened from RAG Traces: the dataset version the trace recorded, so
    /// the header can say the replay version came from the trace.
    trace_version: Option<u64>,
    original_grid: Option<Entity<SqllyDataTable>>,
    diagnosis: Option<DetectiveDiagnosis>,
    diagnosis_revision: u64,
    expected_grid: Option<Entity<SqllyDataTable>>,
    counterfactual_run: Option<SearchRun>,
    counterfactual_grid: Option<Entity<SqllyDataTable>>,
    search_operation: OperationState,
    diagnosis_operation: OperationState,
    counterfactual_operation: OperationState,
    export_operation: OperationState,
    search_error: Option<BackendError>,
    diagnosis_error: Option<BackendError>,
    counterfactual_error: Option<BackendError>,
    /// The filter edit of the last successful filter-value counterfactual
    /// and the expected record checked against both filters.
    counterfactual_filter: Option<(FilterValueEdit, FilterAcceptanceOutcome)>,
    replay_operation: OperationState,
    replay_error: Option<ReplayLoadError>,
    replay_loaded: Option<(String, u64)>,
    replay_prompt: Option<gpui::Task<()>>,
    export_error: Option<BackendError>,
    export_success: Option<ExportSuccess>,
    validation: Option<DetectiveValidation>,
    selected_check: Option<String>,
    /// The selected evidence's check id and raw JSON are shown (collapsed by
    /// default, reset when another check is selected).
    raw_open: bool,
    selected_counterfactual: Option<usize>,
    evidence_cache: Option<EvidenceRenderCache>,
    evidence_notice: Option<EvidenceNotice>,
    tree: Option<EvidenceTree>,
    expansion: TreeExpansion,
    counterfactual_parameter: CounterfactualParameter,
    counterfactual_execution: ExecutionMode,
    counterfactual_filter_stage: FilterStage,
    export_language: RetrievalCodeLanguage,
    vector_input: Entity<TextareaState>,
    expected_id_input: Entity<InputState>,
    id_column_input: Entity<InputState>,
    text_column_input: Entity<InputState>,
    filter_input: Entity<InputState>,
    top_k_input: Entity<InputState>,
    metric_select: Entity<SelectState<Vec<String>>>,
    execution_select: Entity<SelectState<Vec<String>>>,
    counterfactual_parameter_select: Entity<SelectState<Vec<String>>>,
    counterfactual_top_k_input: Entity<InputState>,
    counterfactual_execution_select: Entity<SelectState<Vec<String>>>,
    counterfactual_filter_select: Entity<SelectState<Vec<String>>>,
    counterfactual_filter_value_input: Entity<InputState>,
    export_language_select: Entity<SelectState<Vec<String>>>,
    source_controls: SourceControls,
    /// How the last text or row query became its vector (measured).
    query_evidence: Option<serde_json::Value>,
    controls_dirty: bool,
    syncing_controls: bool,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for RetrievalDetectiveView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RetrievalDetectiveView {
    pub fn new(
        backend: Arc<dyn DetectiveBackend>,
        template: VectorQueryTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = DetectiveForm::new(template).with_default_id_column(backend.default_id_column());
        let vector_input = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(2, 5).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.detective.vector_placeholder",
                ),
            )
        });
        let expected_id_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.detective.expected_id_placeholder",
            ))
        });
        let id_column_value = form.id_column.clone();
        let id_column_input =
            cx.new(|cx| InputState::new(window, cx).default_value(id_column_value));
        let text_column_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.detective.text_column_placeholder",
            ))
        });
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.detective.query_filter_placeholder",
            ))
        });
        let top_k_input = cx.new(|cx| InputState::new(window, cx).default_value("10"));
        let metric_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(
                    window,
                    cx,
                    crate::lance::view_support::search_metric_items,
                ),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let execution_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.detective.execution_exact"),
                        crate::localization::text("lance.detective.execution_approximate"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let counterfactual_parameter_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.detective.parameter_top_k"),
                        crate::localization::text("lance.detective.parameter_execution"),
                        crate::localization::text("lance.detective.parameter_filter_stage"),
                        crate::localization::text("lance.detective.parameter_filter_value"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let counterfactual_top_k_input =
            cx.new(|cx| InputState::new(window, cx).default_value("10"));
        let counterfactual_execution_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.detective.counterfactual_exact"),
                        crate::localization::text("lance.detective.counterfactual_approximate"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let counterfactual_filter_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.detective.counterfactual_pre_filter"),
                        crate::localization::text("lance.detective.counterfactual_post_filter"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let counterfactual_filter_value_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.detective.filter_value_placeholder",
            ))
        });
        let export_language_select = cx.new(|cx| {
            SelectState::new(
                vec!["Python".into(), "Rust".into(), "TypeScript".into()],
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let mut subscriptions = Vec::new();
        let source_controls = SourceControls::new(window, cx, &mut subscriptions);
        subscriptions.push(cx.subscribe_in(
            &vector_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) && !this.syncing_controls {
                    this.form.vector_json = input.read(cx).value().to_string();
                    this.invalidate_query(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &filter_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change if !this.syncing_controls => {
                    this.form.filter_expression = input.read(cx).value().to_string();
                    this.invalidate_query(cx);
                }
                InputEvent::PressEnter { .. } => this.run_search(cx),
                _ => {}
            },
        ));
        for (input, field) in [
            (&expected_id_input, 0),
            (&id_column_input, 1),
            (&text_column_input, 2),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change if !this.syncing_controls => {
                        let value = input.read(cx).value().to_string();
                        match field {
                            0 => this.form.expected_id = value,
                            1 => this.form.id_column = value,
                            _ => this.form.text_column = value,
                        }
                        this.invalidate_diagnosis(cx);
                    }
                    InputEvent::PressEnter { .. } => this.run_diagnosis(cx),
                    _ => {}
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &top_k_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change if !this.syncing_controls => {
                    this.form.top_k = input.read(cx).value().to_string();
                    this.invalidate_query(cx);
                }
                InputEvent::PressEnter { .. } => this.run_search(cx),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &counterfactual_top_k_input,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.run_counterfactual(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &counterfactual_filter_value_input,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.run_counterfactual(cx);
                }
            },
        ));
        subscriptions.push(select_subscription(
            &metric_select,
            window,
            cx,
            |this, index| {
                let metric = match index {
                    0 => VectorMetric::Euclidean,
                    1 => VectorMetric::Cosine,
                    2 => VectorMetric::DotProduct,
                    _ => return,
                };
                this.form.metric = metric;
                this.invalidate_query_without_notify();
            },
        ));
        subscriptions.push(select_subscription(
            &execution_select,
            window,
            cx,
            |this, index| {
                let Some(execution) = execution_at(index) else {
                    return;
                };
                this.form.execution = execution;
                this.invalidate_query_without_notify();
            },
        ));
        subscriptions.push(select_subscription(
            &counterfactual_parameter_select,
            window,
            cx,
            |this, index| {
                let Some(parameter) = CounterfactualParameter::from_index(index) else {
                    return;
                };
                this.counterfactual_parameter = parameter;
                this.validation = None;
            },
        ));
        subscriptions.push(select_subscription(
            &counterfactual_execution_select,
            window,
            cx,
            |this, index| {
                if let Some(execution) = execution_at(index) {
                    this.counterfactual_execution = execution;
                }
            },
        ));
        subscriptions.push(select_subscription(
            &counterfactual_filter_select,
            window,
            cx,
            |this, index| {
                this.counterfactual_filter_stage = match index {
                    0 => FilterStage::PreFilter,
                    1 => FilterStage::PostFilter,
                    _ => return,
                };
            },
        ));
        subscriptions.push(select_subscription(
            &export_language_select,
            window,
            cx,
            |this, index| {
                this.export_language = match index {
                    0 => RetrievalCodeLanguage::Python,
                    1 => RetrievalCodeLanguage::Rust,
                    2 => RetrievalCodeLanguage::TypeScript,
                    _ => return,
                };
            },
        ));
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.refresh_localized_state(cx);
            },
        ));
        Self {
            backend,
            tab_version: form.template.resolved_dataset.version,
            form,
            section: DetectiveSection::Query,
            original_run: None,
            search_follow: LabBaseline::default(),
            followed_revision: 0,
            trace_finding: None,
            trace_version: None,
            original_grid: None,
            diagnosis: None,
            diagnosis_revision: 0,
            expected_grid: None,
            counterfactual_run: None,
            counterfactual_grid: None,
            search_operation: OperationState::default(),
            diagnosis_operation: OperationState::default(),
            counterfactual_operation: OperationState::default(),
            export_operation: OperationState::default(),
            search_error: None,
            diagnosis_error: None,
            counterfactual_error: None,
            counterfactual_filter: None,
            replay_operation: OperationState::default(),
            replay_error: None,
            replay_loaded: None,
            replay_prompt: None,
            export_error: None,
            export_success: None,
            validation: None,
            selected_check: None,
            raw_open: false,
            selected_counterfactual: None,
            evidence_cache: None,
            evidence_notice: None,
            tree: None,
            expansion: TreeExpansion::default(),
            counterfactual_parameter: CounterfactualParameter::TopK,
            counterfactual_execution: ExecutionMode::Exact,
            counterfactual_filter_stage: FilterStage::PreFilter,
            export_language: RetrievalCodeLanguage::Python,
            vector_input,
            expected_id_input,
            id_column_input,
            text_column_input,
            filter_input,
            top_k_input,
            metric_select,
            execution_select,
            counterfactual_parameter_select,
            counterfactual_top_k_input,
            counterfactual_execution_select,
            counterfactual_filter_select,
            counterfactual_filter_value_input,
            export_language_select,
            source_controls,
            query_evidence: None,
            controls_dirty: false,
            syncing_controls: false,
            focus_handle: cx.focus_handle(),
            focus_pending: true,
            closed: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn original_run(&self) -> Option<&SearchRun> {
        self.original_run.as_ref()
    }

    pub(super) fn refresh_localized_state(&mut self, cx: &mut Context<Self>) {
        self.evidence_cache = None;
        if let Some(run) = &self.original_run {
            self.original_grid = search_hits_grid(run, cx);
        }
        if let Some(run) = &self.counterfactual_run {
            self.counterfactual_grid = search_hits_grid(run, cx);
        }
        cx.notify();
    }

    pub fn use_original_run(&mut self, run: SearchRun, cx: &mut Context<Self>) {
        let expected_id = self.form.expected_id.clone();
        let id_column = self.form.id_column.clone();
        let text_column = self.form.text_column.clone();
        if let Some(mut form) = DetectiveForm::from_run(&run) {
            form.expected_id = expected_id;
            form.id_column = id_column;
            form.text_column = text_column;
            // A run handed over from elsewhere is a raw vector; keep the
            // provider settings for the next text query.
            form.embedder = self.form.embedder.clone();
            self.query_evidence = None;
            self.form = form;
        } else if let Some(metric) = detective_model::run_metric(&run) {
            // A text or similar-row run keeps the form's query, but the
            // metric picker still shows what the original search used, as
            // the results grid's score heading does.
            self.form.metric = metric;
        }
        // Also resets the filter-value input to the new run's filter.
        self.controls_dirty = true;
        self.original_grid = search_hits_grid(&run, cx);
        self.original_run = Some(run);
        self.search_error = None;
        self.validation = None;
        self.invalidate_diagnosis(cx);
        self.invalidate_counterfactual(cx);
        cx.notify();
    }

    /// A search finished on the Search tab: it becomes the original run
    /// (keeping the expected record), unless Keep this search is ticked.
    pub fn follow_search(&mut self, run: SearchRun, cx: &mut Context<Self>) {
        self.search_follow.offer(run);
        self.adopt_followed_search(cx);
    }

    pub(super) fn set_keep_search(&mut self, keep: bool, cx: &mut Context<Self>) {
        self.search_follow.set_pinned(keep);
        self.adopt_followed_search(cx);
        cx.notify();
    }

    fn adopt_followed_search(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self
            .search_follow
            .changed_since(&mut self.followed_revision)
            .cloned()
        {
            self.use_original_run(run, cx);
        }
    }

    /// Hand-off from Search Lab's regression deltas: adopt the regressed
    /// query's candidate run and, when known, the relevant record it lost.
    pub fn investigate_regression(
        &mut self,
        run: SearchRun,
        expected_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.followed_revision = self.search_follow.adopt(run.clone());
        self.use_original_run(run, cx);
        if let Some(expected_id) = expected_id {
            self.form.expected_id = expected_id;
        }
        self.section = DetectiveSection::Query;
        self.controls_dirty = true;
        cx.notify();
    }

    /// Hand-off from another panel (the RAG trace inspector): fill the
    /// expected record and its ID column, and either adopt the case's raw
    /// vector run or, with query text, switch to a text query so the
    /// configured embedder resolves the vector and no paste is needed.
    pub fn seed_from_case(
        &mut self,
        case: Option<&DetectiveCase>,
        expected_id: String,
        id_column: String,
        query_text: Option<String>,
        trace_finding: Option<crate::lance::traces::TraceSeedFinding>,
        cx: &mut Context<Self>,
    ) {
        self.trace_finding = trace_finding;
        self.trace_version = None;
        if let Some(case) = case
            && VectorQueryTemplate::from_run(case.original_run()).is_some()
        {
            self.trace_version = Some(case.original_run().resolved_dataset().version);
            self.followed_revision = self.search_follow.adopt(case.original_run().clone());
            self.use_original_run(case.original_run().clone(), cx);
            if let Some(column) = &case.target().text_column {
                self.form.text_column = column.clone();
            }
        } else {
            self.invalidate_query_without_notify();
            self.query_evidence = None;
        }
        self.form.expected_id = expected_id;
        self.form.id_column = id_column;
        match query_text.filter(|text| !text.trim().is_empty()) {
            Some(text) => {
                self.form.query_mode = Some(QueryInputMode::TextToVector);
                self.form.query_text = text;
            }
            None if case.is_none() => self.form.query_mode = Some(QueryInputMode::TextToVector),
            None => {}
        }
        self.section = DetectiveSection::Query;
        self.validation = None;
        self.controls_dirty = true;
        cx.notify();
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let operation = match self.section {
            DetectiveSection::Query => &mut self.search_operation,
            DetectiveSection::Diagnosis => &mut self.diagnosis_operation,
            DetectiveSection::Counterfactual => &mut self.counterfactual_operation,
        };
        // An export in flight belongs to whichever section started it, so
        // Escape stops it too.
        let mut cancelled = operation.cancel();
        cancelled |= self.export_operation.cancel();
        cancelled |= self.replay_operation.cancel();
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn cancel_all_operations(&mut self, cx: &mut Context<Self>) -> bool {
        let mut cancelled = self.search_operation.cancel();
        cancelled |= self.diagnosis_operation.cancel();
        cancelled |= self.counterfactual_operation.cancel();
        cancelled |= self.export_operation.cancel();
        cancelled |= self.replay_operation.cancel();
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        op_host::close_all(&mut [
            &mut self.search_operation,
            &mut self.diagnosis_operation,
            &mut self.counterfactual_operation,
            &mut self.export_operation,
            &mut self.replay_operation,
        ]);
        self.replay_prompt = None;
    }
}

impl RetrievalDetectiveView {
    /// Shows inner tab `index` of the tab row (palette jump or ⌘⌥digit);
    /// `false` when the row has no such tab.
    pub fn show_tab(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(section) = DetectiveSection::at(index) else {
            return false;
        };
        self.section = section;
        self.validation = None;
        cx.notify();
        true
    }

    /// The selected inner tab (past the end when none is).
    pub fn selected_tab(&self) -> usize {
        self.section.index()
    }

    /// How many tabs the inner tab row shows.
    pub fn tab_count() -> usize {
        DetectiveSection::ALL.len()
    }
}

impl Render for RetrievalDetectiveView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        let body = match self.section {
            DetectiveSection::Query => self.render_query(cx),
            DetectiveSection::Diagnosis => self.render_diagnosis(cx),
            DetectiveSection::Counterfactual => self.render_counterfactual(cx),
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(Theme::bg())
            .track_focus(&self.focus_handle)
            // Escape is bound app-wide (to the tab switcher's cancel), so
            // it reaches this view as that action, never as a key event.
            .on_action(
                cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                    if !this.cancel_active_operation(cx) {
                        cx.propagate();
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                if keystroke.key.as_str() == "enter"
                    && crate::keybindings::primary_modifier(&keystroke.modifiers)
                {
                    match this.section {
                        DetectiveSection::Query => this.run_search(cx),
                        DetectiveSection::Diagnosis => this.run_diagnosis(cx),
                        DetectiveSection::Counterfactual => this.run_counterfactual(cx),
                    }
                    cx.stop_propagation();
                    return;
                }
                if !keystroke.modifiers.alt
                    || keystroke.modifiers.control
                    || keystroke.modifiers.platform
                    || keystroke.modifiers.shift
                {
                    return;
                }
                let forward = match keystroke.key.as_str() {
                    "right" => true,
                    "left" => false,
                    _ => return,
                };
                let next = if forward {
                    (this.section.index() + 1) % DetectiveSection::ALL.len()
                } else {
                    (this.section.index() + DetectiveSection::ALL.len() - 1)
                        % DetectiveSection::ALL.len()
                };
                this.section = DetectiveSection::at(next).expect("section index is in range");
                cx.notify();
                cx.stop_propagation();
            }))
            .child({
                let tabs = self.render_tabs(cx);
                self.render_header(tabs, cx)
            })
            .child(body)
    }
}

impl ExportHost for RetrievalDetectiveView {
    fn export_slots(&mut self) -> ExportSlots<'_> {
        ExportSlots {
            operation: &mut self.export_operation,
            error: &mut self.export_error,
            success: &mut self.export_success,
        }
    }
}

impl Drop for RetrievalDetectiveView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn select_subscription(
    select: &Entity<SelectState<Vec<String>>>,
    window: &mut Window,
    cx: &mut Context<RetrievalDetectiveView>,
    apply: impl Fn(&mut RetrievalDetectiveView, usize) + 'static,
) -> Subscription {
    cx.subscribe_in(
        select,
        window,
        move |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
            if this.syncing_controls || !matches!(event, SelectEvent::Confirm(Some(_))) {
                return;
            }
            let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                return;
            };
            apply(this, index);
            cx.notify();
        },
    )
}

fn execution_at(index: usize) -> Option<ExecutionMode> {
    match index {
        0 => Some(ExecutionMode::Exact),
        1 => Some(ExecutionMode::Approximate),
        _ => None,
    }
}

fn execution_index(execution: ExecutionMode) -> usize {
    match execution {
        ExecutionMode::Exact => 0,
        ExecutionMode::Approximate => 1,
    }
}
