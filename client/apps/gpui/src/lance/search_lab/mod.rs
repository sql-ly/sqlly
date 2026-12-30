#[path = "lab_cost_model.rs"]
mod lab_cost_model;
#[path = "lab_inputs_model.rs"]
mod lab_inputs_model;
#[path = "search_lab_model.rs"]
mod search_lab_model;

use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, IntoElement, Render, ScrollAnchor,
    ScrollHandle, Subscription, Window, div, prelude::*, px,
};
use gpui_component::IndexPath;
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::CancellationToken;
use sqlly_retrieval::codegen::{CodegenOutcome, RetrievalCodeLanguage, generate_retrieval_code};
use sqlly_retrieval::lab::{BudgetCheck, BudgetKind, BudgetStatus};
use sqlly_retrieval::lab::{ExperimentPreset, ExperimentResult, ExperimentSpec};
use sqlly_retrieval::{
    CostRates, ExecutionMode, ExecutionStatus, JudgmentSource, MetricStatus, MetricValue,
    RankChange, TieSensitivity, VectorMetric, WarmState,
};

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid, selected_source_row};

use super::backend::{BackendError, BackendResult};
use super::op_host::{self, ExportHost, ExportSlots, ExportSuccess};
use super::view_model::{LanceErrorKind, OperationPhase, OperationState};
use super::view_support::{column, field, status_detail, status_line, tab_bar_status};
use controls::{LabInputs, LaneHybridControls};
use lab_cost_model::{
    CostRateDraft, LaneExecution, LaneSummaryRow, TradeoffExclusion, TradeoffPoint,
};
use lab_inputs_model::{BudgetDraft, EmbedderDraft, LabQueryMode, QueryDraft};
use search_lab_model::{
    ExperimentHistory, HitMembership, LabMetricRow, LabQueryRow, LaneFailures, RankMovementRow,
    RunSummary,
};

mod baseline_model;
mod chart;
mod controls;
mod cost_rate_store;
mod grids;
mod lab_verdict;
mod operations;
mod operations_inputs;
mod query_import_model;
mod query_import_view;
mod regression_model;
mod regression_view;
mod render;
mod render_inputs;
mod render_results;
mod render_tradeoffs;
mod slope_chart;
mod text;
use grids::*;
use text::*;

pub use baseline_model::LabBaseline;
pub use lab_inputs_model::{EmbedderIssue, EmbedderKind, EmbedderSettings, full_text_index_fields};
pub use regression_view::SearchLabEvent;
pub use search_lab_model::{LabValidation, SearchLabDraft, SearchLabTemplate};
pub(crate) use text::lab_validation_message;

#[derive(Debug, Clone)]
pub struct PromotionReceipt {
    pub name: String,
    pub fingerprint: String,
}

/// What a Promote preset question was asked about: the frozen run, the
/// winner lane (none: every lane) and the preset name at the time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PromotionTarget {
    pub result: Option<usize>,
    pub winner: Option<String>,
    pub name: String,
}

#[async_trait::async_trait]
pub trait SearchLabBackend: Send + Sync + 'static {
    /// `embedder` is attached only when the suite has text-to-vector
    /// queries; it already matches the frozen query model.
    async fn execute(
        &self,
        spec: ExperimentSpec,
        embedder: Option<EmbedderSettings>,
        cancellation: CancellationToken,
    ) -> BackendResult<ExperimentResult>;

    async fn promote(
        &self,
        preset: ExperimentPreset,
        cancellation: CancellationToken,
    ) -> BackendResult<PromotionReceipt>;

    /// Columns with a single-column full-text index at `version`, which
    /// full-text and hybrid lab queries may search.
    async fn full_text_fields(
        &self,
        _table: String,
        _version: u64,
        _cancellation: CancellationToken,
    ) -> BackendResult<Vec<String>> {
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            "this backend does not list full-text indexes",
        ))
    }

    /// `(vector column, metric)` for every vector index at `version` that
    /// reports its metric, so a lane asking ANN for another metric is
    /// flagged before it runs.
    async fn vector_index_metrics(
        &self,
        _table: String,
        _version: u64,
        _cancellation: CancellationToken,
    ) -> BackendResult<Vec<(String, VectorMetric)>> {
        Err(BackendError::new(
            LanceErrorKind::Unsupported,
            "this backend does not list vector indexes",
        ))
    }
}

/// Whether the table's FTS-indexed columns are known yet.
#[derive(Debug, Clone, PartialEq)]
enum FullTextFieldStatus {
    Loading,
    Loaded,
    Failed(BackendError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabSection {
    Setup,
    /// Metrics, per-query rows and the selected query's ranking movement
    /// on one page (formerly three tabs).
    Results,
    Tradeoffs,
    Judgments,
}

impl LabSection {
    const ALL: [Self; 4] = [Self::Setup, Self::Results, Self::Tradeoffs, Self::Judgments];

    fn index(self) -> usize {
        match self {
            Self::Setup => 0,
            Self::Results => 1,
            Self::Tradeoffs => 2,
            Self::Judgments => 3,
        }
    }

    fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }
}

#[derive(Debug, Clone)]
enum LabExportRequest {
    Replay {
        result: Arc<ExperimentResult>,
        candidate_lane_id: String,
    },
    Code {
        result: Arc<ExperimentResult>,
        lane_id: String,
        query_id: String,
        language: RetrievalCodeLanguage,
    },
}

pub struct SearchLabView {
    backend: Arc<dyn SearchLabBackend>,
    draft: SearchLabDraft,
    history: ExperimentHistory,
    section: LabSection,
    selected_lane: usize,
    selected_candidate: Option<String>,
    selected_query: Option<String>,
    judgment_query: String,
    judgment_status: Option<&'static str>,
    run_operation: OperationState,
    export_operation: OperationState,
    promote_operation: OperationState,
    run_error: Option<BackendError>,
    export_error: Option<BackendError>,
    promote_error: Option<BackendError>,
    export_success: Option<ExportSuccess>,
    promotion_success: Option<PromotionReceipt>,
    /// Promote preset asks first: what it would save, until Save preset
    /// or Cancel settles it. A change to the run, winner or name since it
    /// was asked withdraws the question.
    promote_pending: Option<PromotionTarget>,
    /// The Results and Trade-offs scroll areas, and the anchors on their
    /// Export and promote section that bring the promotion's question and
    /// receipt into view, as Time Machine does for a restore.
    results_scroll: ScrollHandle,
    tradeoffs_scroll: ScrollHandle,
    results_promote_anchor: ScrollAnchor,
    tradeoffs_promote_anchor: ScrollAnchor,
    promote_scroll_pending: bool,
    /// Speaks each run, export and promotion outcome once for screen readers.
    announcer: crate::announce::StatusAnnouncer,
    validation: Option<LabValidation>,
    /// Outcome of the last finished Run experiment, until the next run.
    run_summary: Option<RunSummary>,
    /// Mirrors the host's `LabBaseline`: pinned, and whether a newer
    /// search is waiting for the pin to be released.
    baseline_pinned: bool,
    newer_search_waiting: bool,
    /// The version the hosting tab's breadcrumb shows; the lab names its
    /// own dataset version only when it differs.
    tab_version: Option<u64>,
    query_rows: Vec<LabQueryRow>,
    rank_rows: Vec<RankMovementRow>,
    metric_rows: Vec<LabMetricRow>,
    query_grid: Option<Entity<SqllyDataTable>>,
    rank_grid: Option<Entity<SqllyDataTable>>,
    metric_grid: Option<Entity<SqllyDataTable>>,
    judgment_grid: Option<Entity<SqllyDataTable>>,
    lane_top_k_input: Entity<InputState>,
    lane_execution_select: Entity<SelectState<Vec<String>>>,
    lane_metric_select: Entity<SelectState<Vec<String>>>,
    lane_warm_select: Entity<SelectState<Vec<String>>>,
    /// The selected lane's dataset version; options in `lane_version_options`
    /// order (`None`: the lab's own version).
    lane_version_select: Entity<SelectState<Vec<String>>>,
    /// Main-branch tag names per version, from the host's tag list, so the
    /// version picker can say "v22 · good-release".
    version_tags: std::collections::BTreeMap<u64, Vec<String>>,
    history_select: Entity<SelectState<Vec<String>>>,
    candidate_select: Entity<SelectState<Vec<String>>>,
    query_select: Entity<SelectState<Vec<String>>>,
    judgment_query_select: Entity<SelectState<Vec<String>>>,
    judgment_record_input: Entity<InputState>,
    judgment_grade_select: Entity<SelectState<Vec<String>>>,
    preset_name_input: Entity<InputState>,
    export_language_select: Entity<SelectState<Vec<String>>>,
    export_language: RetrievalCodeLanguage,
    lane_hybrid: LaneHybridControls,
    inputs: LabInputs,
    query_draft: QueryDraft,
    embedder_draft: EmbedderDraft,
    budget_draft: BudgetDraft,
    cost_rates: CostRates,
    /// Connection profile the rates are saved under.
    rate_profile: String,
    rate_store_operation: OperationState,
    rate_store_error: Option<sqlly_core::DisplayMessage>,
    lane_rows: Vec<LaneSummaryRow>,
    lane_grid: Option<Entity<SqllyDataTable>>,
    tradeoff_points: Arc<[TradeoffPoint]>,
    tradeoff_excluded: Vec<TradeoffExclusion>,
    winner_lane: Option<String>,
    setup_query: Option<String>,
    /// Loading the table's FTS-indexed columns for full-text/hybrid queries.
    full_text_status: FullTextFieldStatus,
    full_text_cancellation: CancellationToken,
    /// `(vector column, metric)` of the table's vector indexes; empty until
    /// loaded or when unknown, which never warns.
    vector_index_metrics: Vec<(String, VectorMetric)>,
    /// Lanes whose runs failed in the last run, with the first reason.
    lane_failures: Vec<LaneFailures>,
    /// Judged-query import and per-query regression deltas.
    regression: regression_view::RegressionState,
    /// "Import queries…" in the Setup tab.
    query_import: query_import_view::QueryImportState,
    controls_dirty: bool,
    syncing_controls: bool,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SearchLabView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SearchLabView {
    /// Switches tabs; a judgment notice belongs to the tab it was raised on.
    fn show_section(&mut self, section: LabSection) {
        if section != self.section {
            self.judgment_status = None;
        }
        self.section = section;
    }

    /// `draft` comes from `SearchLabDraft::new(template)`, so a view only
    /// exists for a template that passed validation.
    pub fn new(
        backend: Arc<dyn SearchLabBackend>,
        draft: SearchLabDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let judgment_query = draft
            .suite
            .queries
            .first()
            .map(|query| query.id.as_str().to_owned())
            .unwrap_or_default();
        let lane_top_k_input = cx.new(|cx| InputState::new(window, cx).default_value("10"));
        let lane_execution_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.search_lab.execution_exact"),
                        crate::localization::text("lance.search_lab.execution_approximate"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let lane_metric_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    [
                        VectorMetric::Euclidean,
                        VectorMetric::Cosine,
                        VectorMetric::DotProduct,
                        VectorMetric::Hamming,
                    ]
                    .into_iter()
                    .map(crate::lance::view_support::vector_metric_label)
                    .collect()
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let lane_warm_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.search_lab.warm_cold"),
                        crate::localization::text("lance.search_lab.warm_warm"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let lane_version_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let history_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let candidate_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let query_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let judgment_query_select = cx.new(|cx| {
            SelectState::new(
                draft
                    .suite
                    .queries
                    .iter()
                    .map(|query| query.id.as_str().to_owned())
                    .collect(),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let judgment_record_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search_lab.judgment_record_placeholder",
            ))
        });
        let judgment_grade_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.search_lab.grade_0"),
                        crate::localization::text("lance.search_lab.grade_1"),
                        crate::localization::text("lance.search_lab.grade_2"),
                        crate::localization::text("lance.search_lab.grade_3"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let preset_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search_lab.preset_name_placeholder",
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
        let lane_hybrid = LaneHybridControls::new(window, cx, &mut subscriptions);
        let inputs = LabInputs::new(window, cx, &mut subscriptions);
        let rate_profile = draft
            .lanes
            .first()
            .and_then(|lane| lane.configs().values().next())
            .map(|config| config.dataset.connection_id.as_str().to_owned())
            .unwrap_or_default();
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.refresh_localized_state(cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &lane_top_k_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change if !this.syncing_controls => {
                    let value = input.read(cx).value().to_string();
                    match this.draft.set_top_k(this.selected_lane, &value) {
                        Ok(()) => this.validation = None,
                        Err(error) => this.validation = Some(error),
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.run_experiment(cx),
                _ => {}
            },
        ));
        subscriptions.push(lab_select_subscription(
            &lane_execution_select,
            window,
            cx,
            |this, index, _cx| {
                let execution = match index {
                    0 => ExecutionMode::Exact,
                    1 => ExecutionMode::Approximate,
                    _ => return,
                };
                if let Err(error) = this.draft.set_execution(this.selected_lane, execution) {
                    this.validation = Some(error);
                }
            },
        ));
        subscriptions.push(lab_select_subscription(
            &lane_metric_select,
            window,
            cx,
            |this, index, _cx| {
                let metric = match index {
                    0 => VectorMetric::Euclidean,
                    1 => VectorMetric::Cosine,
                    2 => VectorMetric::DotProduct,
                    3 => VectorMetric::Hamming,
                    _ => return,
                };
                if let Err(error) = this.draft.set_metric(this.selected_lane, metric) {
                    this.validation = Some(error);
                }
            },
        ));
        subscriptions.push(lab_select_subscription(
            &lane_warm_select,
            window,
            cx,
            |this, index, _cx| {
                let warm_state = match index {
                    0 => WarmState::Cold,
                    1 => WarmState::Warm,
                    _ => return,
                };
                if let Err(error) = this.draft.set_warm_state(this.selected_lane, warm_state) {
                    this.validation = Some(error);
                }
            },
        ));
        subscriptions.push(lab_select_subscription(
            &lane_version_select,
            window,
            cx,
            |this, index, _cx| {
                let Some(version) = this.lane_version_options().get(index).copied() else {
                    return;
                };
                match this.draft.set_lane_version(this.selected_lane, version) {
                    Ok(()) => this.controls_dirty = true,
                    Err(error) => this.validation = Some(error),
                }
            },
        ));
        subscriptions.push(lab_select_subscription(
            &history_select,
            window,
            cx,
            |this, index, cx| {
                if this.history.select(index) {
                    this.reset_comparison_selection();
                    this.rebuild_comparison_grids_without_notify(cx);
                    this.controls_dirty = true;
                }
            },
        ));
        subscriptions.push(lab_select_subscription(
            &candidate_select,
            window,
            cx,
            |this, index, cx| {
                let candidates = this.candidate_ids();
                let Some(candidate) = candidates.get(index).cloned() else {
                    return;
                };
                this.selected_candidate = Some(candidate);
                this.rebuild_comparison_grids_without_notify(cx);
            },
        ));
        subscriptions.push(lab_select_subscription(
            &query_select,
            window,
            cx,
            |this, index, cx| {
                let queries = this.result_query_ids();
                let Some(query) = queries.get(index).cloned() else {
                    return;
                };
                this.selected_query = Some(query);
                this.rebuild_rank_grid_without_notify(cx);
            },
        ));
        subscriptions.push(lab_select_subscription(
            &judgment_query_select,
            window,
            cx,
            |this, index, _cx| {
                let Some(query) = this.draft.suite.queries.get(index) else {
                    return;
                };
                this.judgment_query = query.id.as_str().to_owned();
                this.validation = None;
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &judgment_record_input,
            window,
            |this, _input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_judgment(cx);
                }
            },
        ));
        subscriptions.push(lab_select_subscription(
            &export_language_select,
            window,
            cx,
            |this, index, _cx| {
                this.export_language = match index {
                    0 => RetrievalCodeLanguage::Python,
                    1 => RetrievalCodeLanguage::Rust,
                    2 => RetrievalCodeLanguage::TypeScript,
                    _ => return,
                };
            },
        ));
        let results_scroll = ScrollHandle::new();
        let tradeoffs_scroll = ScrollHandle::new();
        let mut this = Self {
            backend,
            draft,
            history: ExperimentHistory::default(),
            section: LabSection::Setup,
            selected_lane: 0,
            selected_candidate: None,
            selected_query: None,
            judgment_query,
            judgment_status: None,
            run_operation: OperationState::default(),
            export_operation: OperationState::default(),
            promote_operation: OperationState::default(),
            run_error: None,
            export_error: None,
            promote_error: None,
            export_success: None,
            promotion_success: None,
            promote_pending: None,
            results_promote_anchor: ScrollAnchor::for_handle(results_scroll.clone()),
            tradeoffs_promote_anchor: ScrollAnchor::for_handle(tradeoffs_scroll.clone()),
            results_scroll,
            tradeoffs_scroll,
            promote_scroll_pending: false,
            announcer: Default::default(),
            validation: None,
            run_summary: None,
            baseline_pinned: false,
            newer_search_waiting: false,
            tab_version: None,
            query_rows: Vec::new(),
            rank_rows: Vec::new(),
            metric_rows: Vec::new(),
            query_grid: None,
            rank_grid: None,
            metric_grid: None,
            judgment_grid: None,
            lane_top_k_input,
            lane_execution_select,
            lane_metric_select,
            lane_warm_select,
            lane_version_select,
            version_tags: std::collections::BTreeMap::new(),
            history_select,
            candidate_select,
            query_select,
            judgment_query_select,
            judgment_record_input,
            judgment_grade_select,
            preset_name_input,
            export_language_select,
            export_language: RetrievalCodeLanguage::Python,
            lane_hybrid,
            inputs,
            query_draft: QueryDraft::default(),
            embedder_draft: EmbedderDraft::default(),
            budget_draft: BudgetDraft::default(),
            cost_rates: CostRates::default(),
            rate_profile,
            rate_store_operation: OperationState::default(),
            rate_store_error: None,
            lane_rows: Vec::new(),
            lane_grid: None,
            tradeoff_points: Arc::from(Vec::new()),
            tradeoff_excluded: Vec::new(),
            winner_lane: None,
            setup_query: None,
            full_text_status: FullTextFieldStatus::Loading,
            full_text_cancellation: CancellationToken::new(),
            vector_index_metrics: Vec::new(),
            lane_failures: Vec::new(),
            regression: regression_view::RegressionState::default(),
            query_import: query_import_view::QueryImportState::default(),
            controls_dirty: true,
            syncing_controls: false,
            focus_handle: cx.focus_handle(),
            focus_pending: true,
            closed: false,
            _subscriptions: subscriptions,
        };
        this.rebuild_judgment_grid(cx);
        this.load_cost_rates(cx);
        this.load_full_text_fields(cx);
        this
    }

    pub(super) fn refresh_localized_state(&mut self, cx: &mut Context<Self>) {
        self.controls_dirty = true;
        self.regression.invalidate_delta_grid();
        self.judgment_grid = judgment_grid(&self.draft, cx);
        self.rebuild_comparison_grids_without_notify(cx);
        cx.notify();
    }

    /// The host's baseline state, shown beside the Keep baseline checkbox.
    pub fn set_baseline_state(&mut self, pinned: bool, waiting: bool, cx: &mut Context<Self>) {
        if (self.baseline_pinned, self.newer_search_waiting) != (pinned, waiting) {
            self.baseline_pinned = pinned;
            self.newer_search_waiting = waiting;
            cx.notify();
        }
    }

    pub fn set_tab_version(&mut self, version: Option<u64>, cx: &mut Context<Self>) {
        if self.tab_version != version {
            self.tab_version = version;
            cx.notify();
        }
    }

    /// The table's retained versions, from the host's version list; lanes
    /// can search any of them.
    pub fn set_dataset_versions(&mut self, mut versions: Vec<u64>, cx: &mut Context<Self>) {
        versions.sort_unstable_by(|a, b| b.cmp(a));
        versions.dedup();
        if self.draft.dataset_versions != versions {
            self.draft.dataset_versions = versions;
            self.controls_dirty = true;
            cx.notify();
        }
    }

    /// Tag names per version for the lane version picker's labels.
    pub fn set_version_tags(
        &mut self,
        tags: std::collections::BTreeMap<u64, Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        if self.version_tags != tags {
            self.version_tags = tags;
            self.controls_dirty = true;
            cx.notify();
        }
    }

    /// The lane version picker's options: the lab's own version first, then
    /// every other retained version, newest first.
    pub(super) fn lane_version_options(&self) -> Vec<Option<u64>> {
        lane_version_options(&self.draft)
    }

    /// The lab's own dataset version, when the tab's breadcrumb does not
    /// already show it.
    pub(super) fn distinct_dataset_version(&self) -> Option<u64> {
        let version = self.draft.resolved_dataset.version;
        (self.tab_version != Some(version)).then_some(version)
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let mut cancelled = self.run_operation.cancel();
        if !cancelled {
            cancelled = self.export_operation.cancel();
        }
        if !cancelled {
            cancelled = self.promote_operation.cancel();
        }
        if !cancelled {
            cancelled = self.regression.cancel();
        }
        if !cancelled {
            cancelled = self.query_import.cancel();
        }
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.full_text_cancellation.cancel();
        self.regression.shutdown();
        self.query_import.shutdown();
        op_host::close_all(&mut [
            &mut self.run_operation,
            &mut self.export_operation,
            &mut self.promote_operation,
            &mut self.rate_store_operation,
        ]);
    }
}

impl SearchLabView {
    /// Shows inner tab `index` of the tab row (palette jump or ⌘⌥digit);
    /// `false` when the row has no such tab.
    pub fn show_tab(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(section) = LabSection::at(index) else {
            return false;
        };
        self.show_section(section);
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
        LabSection::ALL.len()
    }
}

impl Render for SearchLabView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        if std::mem::take(&mut self.promote_scroll_pending) {
            // Moves the scroll area on the next frame (after this one lays
            // the question or receipt out), then redraws there.
            let anchor = match self.section {
                LabSection::Results => Some(&self.results_promote_anchor),
                LabSection::Tradeoffs => Some(&self.tradeoffs_promote_anchor),
                LabSection::Setup | LabSection::Judgments => None,
            };
            if let Some(anchor) = anchor {
                anchor.scroll_to(window, cx);
                window.request_animation_frame();
            }
        }
        let body = match self.section {
            LabSection::Setup => self.render_setup(cx),
            LabSection::Results => self.render_results(cx),
            LabSection::Tradeoffs => self.render_tradeoffs(cx),
            LabSection::Judgments => self.render_judgments(cx),
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(Theme::bg())
            .track_focus(&self.focus_handle)
            // Escape is bound app-wide (to the tab switcher's cancel), so
            // it reaches this view as that action, never as a key event. It
            // closes the Promote preset question first.
            .on_action(
                cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                    if this.promote_pending.take().is_some() {
                        cx.notify();
                    } else if !this.cancel_active_operation(cx) {
                        cx.propagate();
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                if keystroke.key.as_str() == "enter"
                    && crate::keybindings::primary_modifier(&keystroke.modifiers)
                {
                    if this.section == LabSection::Judgments {
                        this.save_judgment(cx);
                    } else {
                        this.run_experiment(cx);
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
                    (this.section.index() + 1) % LabSection::ALL.len()
                } else {
                    (this.section.index() + LabSection::ALL.len() - 1) % LabSection::ALL.len()
                };
                this.show_section(LabSection::at(next).expect("section index is in range"));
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

impl ExportHost for SearchLabView {
    fn export_slots(&mut self) -> ExportSlots<'_> {
        ExportSlots {
            operation: &mut self.export_operation,
            error: &mut self.export_error,
            success: &mut self.export_success,
        }
    }
}

impl Drop for SearchLabView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lane_version_options(draft: &SearchLabDraft) -> Vec<Option<u64>> {
    let own = draft.resolved_dataset.version;
    let mut options = vec![None];
    options.extend(
        draft
            .dataset_versions
            .iter()
            .copied()
            .filter(|version| *version != own)
            .map(Some),
    );
    // A lane pinned to a version the list no longer shows stays selectable.
    for version in (0..draft.lanes.len()).filter_map(|index| draft.lane_version(index)) {
        if version != own && !options.contains(&Some(version)) {
            options.push(Some(version));
        }
    }
    options
}

/// The picker label for one lane version option: "v22", or "v22 ·
/// good-release" when the version carries tags.
fn lane_version_label(
    option: Option<u64>,
    own: u64,
    tags: &std::collections::BTreeMap<u64, Vec<String>>,
) -> String {
    let version = option.unwrap_or(own);
    let number = version.to_string();
    let tag_names = tags
        .get(&version)
        .filter(|names| !names.is_empty())
        .map(|names| names.join(", "));
    match (option, tag_names) {
        (None, None) => crate::localization::format(
            "lance.search_lab.lane_version_current",
            &[("version", &number)],
        ),
        (None, Some(names)) => crate::localization::format(
            "lance.search_lab.lane_version_current_tagged",
            &[("version", &number), ("tags", &names)],
        ),
        (Some(_), None) => crate::localization::format(
            "lance.search_lab.lane_version_option",
            &[("version", &number)],
        ),
        (Some(_), Some(names)) => crate::localization::format(
            "lance.search_lab.lane_version_option_tagged",
            &[("version", &number), ("tags", &names)],
        ),
    }
}

fn lab_select_subscription(
    select: &Entity<SelectState<Vec<String>>>,
    window: &mut Window,
    cx: &mut Context<SearchLabView>,
    apply: impl Fn(&mut SearchLabView, usize, &mut Context<SearchLabView>) + 'static,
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
            apply(this, index, cx);
            cx.notify();
        },
    )
}

#[cfg(test)]
mod lane_version_label_tests {
    use super::lane_version_label;

    #[test]
    fn tagged_versions_name_their_tags() {
        let tags = std::collections::BTreeMap::from([
            (22, vec!["good-release".to_string()]),
            (23, vec!["bad-release".to_string(), "head".to_string()]),
        ]);
        assert_eq!(
            lane_version_label(Some(22), 23, &tags),
            "v22 · good-release"
        );
        assert_eq!(lane_version_label(Some(21), 23, &tags), "v21");
        assert_eq!(
            lane_version_label(None, 23, &tags),
            "Lab version (v23 · bad-release, head)"
        );
        assert_eq!(lane_version_label(None, 21, &tags), "Lab version (v21)");
    }
}
