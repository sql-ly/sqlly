//! Index Autopsy: benchmark exact search against approximate (ANN)
//! configurations on a sampled query set, read the recall/latency frontier,
//! explain why a result went missing with the parsed engine plan, inspect
//! fragment statistics and a sampled distribution estimate, and compare
//! candidate indexes on disposable copies before offering to build one on
//! the real dataset.

#[path = "index_lab_model.rs"]
pub(super) mod index_lab_model;

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, App, BorderStyle, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, Pixels, Render, Subscription, TextAlign, Window, canvas, div, fill, outline,
    point, prelude::*, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::IndexMetadata;
use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogReceipt};
use sqlly_retrieval::MetricStatus;
use sqlly_services::index_lab::{
    CandidateBuildRequest, CandidateComparison, CandidateCostPreview, ConfigurationOutcome,
    FragmentStatistics, IndexLabMode, IndexLabReport, ParsedPlan, QueryBenchmarkStatus, StatSource,
    VectorDistributionEstimate,
};
use sqlly_services::index_lab_queries::{BenchmarkSampleIssueKind, PreparedIndexLab};

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid, selected_source_row};

use super::lab_backend::{
    IndexCandidate, LabSchema, NativeLabBackend, RecordLookup, SharedCatalogBackend,
    SharedIndexLabBackend,
};
use super::management::{management_error_message, metadata_grid};
use super::management_backend::ManagementError;
use super::management_model::WritePermission;
use super::op_host::{self, LanceOpHost};
use super::view_model::{OperationPhase, OperationState};
use super::view_support::{
    ChartInsets, column, disabled_because, disclosure_toggle, empty_text, error_text, field,
    filling_grid, metric_at, metric_index, metric_items, note, note_text, optional_f64,
    paint_label, paint_line, path_status_line, resizable_pane, sanitize_filename, section_label,
    section_text, shape_label, sized_grid_pane, status_line, text_column, verdict_line,
    warning_text,
};
use index_lab_model::{
    AnnLaneDraft, ApplyReview, AttemptRow, ChartPoint, ChartScale, ConfigurationRow, IndexLabForm,
    IndexLabValidation, QueryRow, RecallScale, RehearsalForm, RehearsalValidation, SampleIssueRow,
    VerdictCase, ann_verdict, attempt_rows, chart_points, configuration_rows, problem_query_count,
    query_rows, sample_issues, selected_query, verdict_tone,
};

#[path = "candidates_model.rs"]
mod candidates_model;
mod chart;
mod comparison;
mod comparison_grids;
mod controls;
mod grids;
mod objective;
mod operations;
mod render;
mod render_compare;
mod render_detail;
mod text;
use candidates_model::{CandidateList, CandidateValidation, OutcomeRow, default_workspace};
use chart::*;
use comparison_grids::*;
use controls::*;
use grids::*;
use objective::{ObjectiveForm, objective_at, objective_index, objective_items};
use text::*;

/// Emitted after a rehearsed candidate index was built on the real dataset.
#[derive(Debug, Clone)]
pub enum IndexLabEvent {
    Committed(CatalogReceipt),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabSection {
    Setup,
    Results,
    Evidence,
    Storage,
    Rehearsal,
}

impl LabSection {
    const ALL: [Self; 5] = [
        Self::Setup,
        Self::Results,
        Self::Evidence,
        Self::Storage,
        Self::Rehearsal,
    ];

    fn index(self) -> usize {
        match self {
            Self::Setup => 0,
            Self::Results => 1,
            Self::Evidence => 2,
            Self::Storage => 3,
            Self::Rehearsal => 4,
        }
    }

    fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    fn tab_key(self) -> &'static str {
        match self {
            Self::Setup => "lance.index_lab.setup_tab",
            Self::Results => "lance.index_lab.results_tab",
            Self::Evidence => "lance.index_lab.evidence_tab",
            Self::Storage => "lance.index_lab.storage_tab",
            Self::Rehearsal => "lance.index_lab.rehearsal_tab",
        }
    }
}

struct LaneInputs {
    id: String,
    name: Entity<InputState>,
    nprobes: Entity<InputState>,
    refine: Entity<InputState>,
    ef: Entity<InputState>,
}

#[derive(Debug, Default)]
struct Errors {
    load: Option<ManagementError>,
    prepare: Option<ManagementError>,
    run: Option<ManagementError>,
    rehearsal: Option<ManagementError>,
    apply: Option<ManagementError>,
    export: Option<ManagementError>,
    records: Option<ManagementError>,
    storage: Option<ManagementError>,
    estimate: Option<ManagementError>,
}

pub struct IndexLabView {
    backend: Option<SharedIndexLabBackend>,
    catalog: Option<SharedCatalogBackend>,
    table: String,
    version: Option<u64>,
    /// The profile itself allows writes (write opt-in, no runtime
    /// read-only). Combined with the checkout to give `can_write`, so
    /// returning to HEAD unlocks the panel again.
    profile_writable: bool,
    can_write: bool,
    /// A cloud connection: read-only for good, so no setting is suggested.
    cloud: bool,
    form: IndexLabForm,
    rehearsal_form: RehearsalForm,
    section: LabSection,
    schema: Option<LabSchema>,
    indexes: Vec<IndexMetadata>,
    prepared: Option<PreparedIndexLab>,
    report: Option<Arc<IndexLabReport>>,
    /// "About these numbers" on the Results tab (collapsed by default).
    caveats_open: bool,
    chart: Arc<[ChartPoint]>,
    candidate_list: CandidateList,
    candidate_validation: Option<CandidateValidation>,
    /// Workspace typed or defaulted for the next comparison.
    workspace: String,
    /// Whether the workspace field is open for typing. Until then the
    /// default temporary folder shows as one short line with its path on
    /// hover, not a long system temp path.
    workspace_editing: bool,
    /// The workspace a preview or comparison created; discarded on close.
    workspace_in_use: Option<PathBuf>,
    /// The cost preview and the exact request it measured.
    cost_preview: Option<(CandidateBuildRequest, CandidateCostPreview)>,
    comparison: Option<Arc<CandidateComparison>>,
    outcome_rows: Vec<OutcomeRow>,
    rehearsal_chart: Arc<[ChartPoint]>,
    fragments: Option<FragmentStatistics>,
    distribution: Option<VectorDistributionEstimate>,
    parsed_plan: Option<ParsedPlan>,
    selected_configuration: Option<String>,
    selected_query: Option<String>,
    apply_review: Option<ApplyReview>,
    apply_receipt: Option<CatalogReceipt>,
    export_path: Option<String>,
    status: Option<&'static str>,
    /// Speaks each finished benchmark and export once for screen readers.
    announcer: crate::announce::StatusAnnouncer,
    validation: Option<IndexLabValidation>,
    rehearsal_validation: Option<RehearsalValidation>,
    errors: Errors,
    configuration_rows: Vec<ConfigurationRow>,
    rehearsal_rows: Vec<ConfigurationRow>,
    query_rows: Vec<QueryRow>,
    /// The Queries grid lists only the problem queries (failed, or missed
    /// records) until the reader asks for every query.
    show_all_queries: bool,
    attempt_rows: Vec<AttemptRow>,
    issue_rows: Vec<SampleIssueRow>,
    configuration_grid: Option<Entity<SqllyDataTable>>,
    rehearsal_grid: Option<Entity<SqllyDataTable>>,
    candidate_grid: Option<Entity<SqllyDataTable>>,
    outcome_grid: Option<Entity<SqllyDataTable>>,
    fragment_grid: Option<Entity<SqllyDataTable>>,
    plan_grid: Option<Entity<SqllyDataTable>>,
    query_grid: Option<Entity<SqllyDataTable>>,
    attempt_grid: Option<Entity<SqllyDataTable>>,
    issue_grid: Option<Entity<SqllyDataTable>>,
    record_grid: Option<Entity<SqllyDataTable>>,
    lane_inputs: Vec<LaneInputs>,
    vector_select: Entity<SelectState<Vec<String>>>,
    id_select: Entity<SelectState<Vec<String>>>,
    metric_select: Entity<SelectState<Vec<String>>>,
    configuration_select: Entity<SelectState<Vec<String>>>,
    query_select: Entity<SelectState<Vec<String>>>,
    rehearsal_family_select: Entity<SelectState<Vec<String>>>,
    rehearsal_metric_select: Entity<SelectState<Vec<String>>>,
    sub_vectors_input: Entity<InputState>,
    hnsw_m_input: Entity<InputState>,
    ef_construction_input: Entity<InputState>,
    objective_select: Entity<SelectState<Vec<String>>>,
    objective_input: Entity<InputState>,
    objective_form: ObjectiveForm,
    /// Recommendation for `objective_form` over `report`, or why the typed
    /// threshold was rejected; `None` until a report exists.
    objective: Option<
        Result<
            sqlly_services::index_lab::ObjectiveRecommendation,
            sqlly_services::index_lab::ObjectiveInputError,
        >,
    >,
    objective_grid: Option<Entity<SqllyDataTable>>,
    top_k_input: Entity<InputState>,
    filter_input: Entity<InputState>,
    query_budget_input: Entity<InputState>,
    candidate_budget_input: Entity<InputState>,
    row_budget_input: Entity<InputState>,
    seed_input: Entity<InputState>,
    repetitions_input: Entity<InputState>,
    partitions_input: Entity<InputState>,
    index_name_input: Entity<InputState>,
    copy_limit_input: Entity<InputState>,
    workspace_input: Entity<InputState>,
    apply_hash_input: Entity<InputState>,
    load_operation: OperationState,
    prepare_operation: OperationState,
    run_operation: OperationState,
    rehearsal_operation: OperationState,
    apply_operation: OperationState,
    export_operation: OperationState,
    records_operation: OperationState,
    storage_operation: OperationState,
    estimate_operation: OperationState,
    controls_dirty: bool,
    syncing_controls: bool,
    synced_apply_preview: Option<u64>,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for IndexLabView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<IndexLabEvent> for IndexLabView {}

impl IndexLabView {
    /// `backend` is opened natively in the background when `None`;
    /// `catalog` is `Some` only when the profile allows writes, because
    /// applying a candidate index is the one operation that touches the
    /// dataset.
    pub fn new(
        profile: ConnectionProfile,
        table: impl Into<String>,
        version: Option<u64>,
        backend: Option<SharedIndexLabBackend>,
        catalog: Option<SharedCatalogBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = IndexLabForm::default();
        let rehearsal_form = RehearsalForm::default();
        let vector_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let id_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let metric_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, metric_items),
                Some(IndexPath::new(metric_index(form.metric))),
                window,
                cx,
            )
        });
        let configuration_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let query_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let rehearsal_family_select = cx.new(|cx| {
            SelectState::new(
                index_lab_model::RehearsalIndexFamily::ALL
                    .iter()
                    .map(|f| f.label().to_string())
                    .collect(),
                Some(IndexPath::new(rehearsal_form.family.index())),
                window,
                cx,
            )
        });
        let rehearsal_metric_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, metric_items),
                Some(IndexPath::new(metric_index(rehearsal_form.metric))),
                window,
                cx,
            )
        });
        let sub_vectors_input = text_input(cx, window, &rehearsal_form.sub_vectors);
        let hnsw_m_input = text_input(cx, window, &rehearsal_form.hnsw_m);
        let ef_construction_input = text_input(cx, window, &rehearsal_form.ef_construction);
        let objective_form = ObjectiveForm::default();
        let objective_select = cx.new(|cx| {
            SelectState::new(
                objective_items(),
                Some(IndexPath::new(objective_index(objective_form.kind))),
                window,
                cx,
            )
        });
        let objective_input = text_input(cx, window, &objective_form.threshold);
        let top_k_input = text_input(cx, window, &form.top_k);
        let filter_input = text_input(cx, window, &form.filter);
        let query_budget_input = text_input(cx, window, &form.query_budget);
        let candidate_budget_input = text_input(cx, window, &form.candidate_budget);
        let row_budget_input = text_input(cx, window, &form.row_budget);
        let seed_input = text_input(cx, window, &form.seed);
        let repetitions_input = text_input(cx, window, &form.repetitions);
        let partitions_input = text_input(cx, window, &rehearsal_form.num_partitions);
        let index_name_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.index_lab.index_name_placeholder",
            ))
        });
        let copy_limit_input = text_input(cx, window, &rehearsal_form.copy_limit_mib);
        let workspace = default_workspace();
        let workspace_input = text_input(cx, window, &workspace);
        let apply_hash_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.index_lab.apply_hash_placeholder",
            ))
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(select_subscription(
            &vector_select,
            window,
            cx,
            |this, index, _cx| {
                let selected = this
                    .schema
                    .as_ref()
                    .and_then(|schema| schema.vector_columns.get(index))
                    .map(|column| column.path.clone());
                if selected.is_some() {
                    this.form.vector_column = selected;
                    this.invalidate_prepared();
                }
            },
        ));
        subscriptions.push(select_subscription(
            &id_select,
            window,
            cx,
            |this, index, _cx| {
                let selected = this
                    .schema
                    .as_ref()
                    .and_then(|schema| schema.id_columns.get(index).cloned());
                if selected.is_some() {
                    this.form.id_column = selected;
                    this.invalidate_prepared();
                }
            },
        ));
        subscriptions.push(select_subscription(
            &metric_select,
            window,
            cx,
            |this, index, _cx| {
                if let Some(metric) = metric_at(index) {
                    this.form.metric = metric;
                    this.invalidate_prepared();
                }
            },
        ));
        subscriptions.push(select_subscription(
            &configuration_select,
            window,
            cx,
            |this, index, cx| {
                let selected = this.configuration_rows.get(index).map(|row| row.id.clone());
                if selected.is_some() {
                    this.selected_configuration = selected;
                    this.rebuild_query_grid(cx);
                    this.rebuild_attempt_grid(cx);
                }
            },
        ));
        subscriptions.push(select_subscription(
            &query_select,
            window,
            cx,
            |this, index, cx| {
                let selected = this.query_rows.get(index).map(|row| row.query_id.clone());
                if selected.is_some() {
                    this.selected_query = selected;
                    this.rebuild_attempt_grid(cx);
                }
            },
        ));
        subscriptions.push(select_subscription(
            &rehearsal_family_select,
            window,
            cx,
            |this, index, cx| {
                if let Some(family) = index_lab_model::RehearsalIndexFamily::from_index(index) {
                    this.rehearsal_form.family = family;
                    this.rehearsal_validation = None;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(select_subscription(
            &rehearsal_metric_select,
            window,
            cx,
            |this, index, _cx| {
                if let Some(metric) = metric_at(index) {
                    this.rehearsal_form.metric = metric;
                    this.rehearsal_validation = None;
                }
            },
        ));
        subscriptions.push(change_subscription(
            &sub_vectors_input,
            window,
            cx,
            |this, value, _cx| {
                this.rehearsal_form.sub_vectors = value.to_owned();
                this.rehearsal_validation = None;
            },
        ));
        subscriptions.push(change_subscription(
            &hnsw_m_input,
            window,
            cx,
            |this, value, _cx| {
                this.rehearsal_form.hnsw_m = value.to_owned();
                this.rehearsal_validation = None;
            },
        ));
        subscriptions.push(change_subscription(
            &ef_construction_input,
            window,
            cx,
            |this, value, _cx| {
                this.rehearsal_form.ef_construction = value.to_owned();
                this.rehearsal_validation = None;
            },
        ));
        subscriptions.push(select_subscription(
            &objective_select,
            window,
            cx,
            |this, index, cx| {
                if let Some(kind) = objective_at(index) {
                    this.objective_form.kind = kind;
                    this.refresh_objective(cx);
                }
            },
        ));
        subscriptions.push(change_subscription(
            &objective_input,
            window,
            cx,
            |this, value, cx| {
                this.objective_form.threshold = value.to_owned();
                this.refresh_objective(cx);
            },
        ));
        for input in [
            &top_k_input,
            &filter_input,
            &query_budget_input,
            &candidate_budget_input,
            &row_budget_input,
            &seed_input,
            &repetitions_input,
        ] {
            subscriptions.push(change_subscription(
                input,
                window,
                cx,
                |this, _value, _cx| {
                    this.validation = None;
                    this.invalidate_prepared();
                },
            ));
        }
        for (input, apply) in [
            (
                &partitions_input,
                (|this: &mut IndexLabView, value: &str, _cx: &mut Context<IndexLabView>| {
                    this.rehearsal_form.num_partitions = value.to_owned();
                    this.rehearsal_validation = None;
                }) as fn(&mut IndexLabView, &str, &mut Context<IndexLabView>),
            ),
            (&index_name_input, |this, value, _cx| {
                this.rehearsal_form.index_name = value.to_owned();
                this.rehearsal_validation = None;
            }),
            (&copy_limit_input, |this, value, _cx| {
                this.rehearsal_form.copy_limit_mib = value.to_owned();
                this.rehearsal_validation = None;
            }),
            (&workspace_input, |this, value, _cx| {
                this.workspace = value.to_owned();
                this.candidate_validation = None;
            }),
            (&apply_hash_input, |this, value, _cx| {
                if let Some(review) = &mut this.apply_review {
                    review.typed_confirmation = value.to_owned();
                }
            }),
        ] {
            subscriptions.push(change_subscription(input, window, cx, apply));
        }

        // Select labels and grid headers are plain strings once installed;
        // rebuild them when the application language changes.
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.controls_dirty = true;
                this.rebuild_localized_grids(cx);
                cx.notify();
            },
        ));
        let profile_writable =
            WritePermission::from_profile(&profile, None).context_allows_writes();
        let mut this = Self {
            backend,
            catalog,
            table: table.into(),
            version,
            profile_writable,
            can_write: profile_writable && version.is_none(),
            cloud: profile.is_lance_remote(),
            form,
            rehearsal_form,
            section: LabSection::Setup,
            schema: None,
            indexes: Vec::new(),
            prepared: None,
            report: None,
            caveats_open: false,
            chart: Arc::from([]),
            candidate_list: CandidateList::default(),
            candidate_validation: None,
            workspace,
            workspace_editing: false,
            workspace_in_use: None,
            cost_preview: None,
            comparison: None,
            outcome_rows: Vec::new(),
            rehearsal_chart: Arc::from([]),
            fragments: None,
            distribution: None,
            parsed_plan: None,
            selected_configuration: None,
            selected_query: None,
            apply_review: None,
            apply_receipt: None,
            export_path: None,
            status: None,
            announcer: Default::default(),
            validation: None,
            rehearsal_validation: None,
            errors: Errors::default(),
            configuration_rows: Vec::new(),
            rehearsal_rows: Vec::new(),
            query_rows: Vec::new(),
            show_all_queries: false,
            attempt_rows: Vec::new(),
            issue_rows: Vec::new(),
            configuration_grid: None,
            rehearsal_grid: None,
            candidate_grid: None,
            outcome_grid: None,
            fragment_grid: None,
            plan_grid: None,
            query_grid: None,
            attempt_grid: None,
            issue_grid: None,
            record_grid: None,
            lane_inputs: Vec::new(),
            vector_select,
            id_select,
            metric_select,
            configuration_select,
            query_select,
            rehearsal_family_select,
            rehearsal_metric_select,
            sub_vectors_input,
            hnsw_m_input,
            ef_construction_input,
            objective_select,
            objective_input,
            objective_form,
            objective: None,
            objective_grid: None,
            top_k_input,
            filter_input,
            query_budget_input,
            candidate_budget_input,
            row_budget_input,
            seed_input,
            repetitions_input,
            partitions_input,
            index_name_input,
            copy_limit_input,
            workspace_input,
            apply_hash_input,
            load_operation: OperationState::default(),
            prepare_operation: OperationState::default(),
            run_operation: OperationState::default(),
            rehearsal_operation: OperationState::default(),
            apply_operation: OperationState::default(),
            export_operation: OperationState::default(),
            records_operation: OperationState::default(),
            storage_operation: OperationState::default(),
            estimate_operation: OperationState::default(),
            controls_dirty: true,
            syncing_controls: false,
            synced_apply_preview: None,
            focus_handle: cx.focus_handle(),
            focus_pending: true,
            closed: false,
            _subscriptions: subscriptions,
        };
        this.rebuild_lane_inputs(window, cx);
        if this.backend.is_none() {
            this.open_native_backend(profile, cx);
        } else {
            this.load(cx);
        }
        this
    }

    /// Reloads the schema and whatever the panel had cached against it.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = op_host::cancel_all(&mut [
            &mut self.run_operation,
            &mut self.rehearsal_operation,
            &mut self.apply_operation,
            &mut self.prepare_operation,
            &mut self.records_operation,
            &mut self.export_operation,
            &mut self.storage_operation,
            &mut self.estimate_operation,
            &mut self.load_operation,
        ]);
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        if let Some(workspace) = self.workspace_in_use.take() {
            comparison::discard_in_background(workspace);
        }
        op_host::close_all(&mut [
            &mut self.load_operation,
            &mut self.prepare_operation,
            &mut self.run_operation,
            &mut self.rehearsal_operation,
            &mut self.apply_operation,
            &mut self.export_operation,
            &mut self.records_operation,
            &mut self.storage_operation,
            &mut self.estimate_operation,
        ]);
    }

    /// The dataset moved under the panel: cached samples and reports are
    /// stale, so they are dropped and the schema is reloaded.
    pub fn observe_head(&mut self, new_version: u64, cx: &mut Context<Self>) {
        let _ = new_version;
        self.load_operation.invalidate();
        self.prepare_operation.invalidate();
        self.run_operation.invalidate();
        self.rehearsal_operation.invalidate();
        self.apply_operation.invalidate();
        self.export_operation.invalidate();
        self.records_operation.invalidate();
        self.storage_operation.invalidate();
        self.estimate_operation.invalidate();
        self.version = None;
        self.can_write = self.profile_writable;
        self.prepared = None;
        self.report = None;
        self.chart = Arc::from([]);
        self.comparison = None;
        self.cost_preview = None;
        self.outcome_rows.clear();
        self.outcome_grid = None;
        self.rehearsal_rows.clear();
        self.rehearsal_grid = None;
        self.rehearsal_chart = Arc::from([]);
        self.fragments = None;
        self.fragment_grid = None;
        self.distribution = None;
        self.apply_review = None;
        self.clear_result_grids();
        self.controls_dirty = true;
        self.load(cx);
    }

    /// Opens the native backend under the load operation, so a refresh,
    /// cancel or shutdown in the meantime discards the late handle instead of
    /// clobbering newer state.
    fn open_native_backend(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.load_operation,
            move |_cancellation| async move { NativeLabBackend::open(&profile).await },
            |this, generation, result, cx| {
                match result {
                    Ok(backend) => {
                        if !this.load_operation.succeed(generation) {
                            return;
                        }
                        this.backend = Some(Arc::new(backend));
                        this.errors.load = None;
                        this.load(cx);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.load,
                            &mut this.load_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let table = self.table.clone();
        let version = self.version;
        self.spawn_operation(
            |this| &mut this.load_operation,
            move |cancellation| async move {
                let schema = backend
                    .schema(&table, version, cancellation.clone())
                    .await?;
                let indexes = backend.indexes(&table, cancellation).await?;
                Ok((schema, indexes.indices))
            },
            |this, generation, result, cx| {
                match result {
                    Ok((schema, indexes)) => {
                        if !this.load_operation.succeed(generation) {
                            return;
                        }
                        this.errors.load = None;
                        this.form.set_schema(&schema, None);
                        this.schema = Some(schema);
                        this.indexes = indexes;
                        this.controls_dirty = true;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.load,
                            &mut this.load_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    fn invalidate_prepared(&mut self) {
        let had_sample = self.prepared.take().is_some();
        let had_report = self.report.take().is_some();
        if had_sample || had_report {
            self.chart = Arc::from([]);
            self.clear_result_grids();
        }
    }

    fn rebuild_localized_grids(&mut self, cx: &mut Context<Self>) {
        self.configuration_grid = configuration_grid(&self.configuration_rows, cx);
        self.rehearsal_grid = configuration_grid(&self.rehearsal_rows, cx);
        self.candidate_grid = candidate_grid(&self.candidate_list.candidates, cx);
        self.outcome_grid = outcome_grid(&self.outcome_rows, cx);
        self.fragment_grid = self
            .fragments
            .as_ref()
            .and_then(|statistics| fragment_grid(statistics, cx));
        self.plan_grid = self
            .parsed_plan
            .as_ref()
            .and_then(|plan| plan_grid(plan, cx));
        self.issue_grid = issue_grid(&self.issue_rows, cx);
        if self.report.is_some() {
            self.rebuild_query_grid(cx);
            self.refresh_objective(cx);
        }
    }

    fn clear_result_grids(&mut self) {
        self.configuration_rows.clear();
        self.query_rows.clear();
        self.attempt_rows.clear();
        self.issue_rows.clear();
        self.configuration_grid = None;
        self.query_grid = None;
        self.attempt_grid = None;
        self.issue_grid = None;
    }

    // ---- setup -------------------------------------------------------------

    // ---- rehearsal ---------------------------------------------------------

    fn historical(&self) -> bool {
        self.version.is_some()
    }

    // ---- rendering ---------------------------------------------------------
}

// ---- chart ---------------------------------------------------------------

impl IndexLabView {
    /// Shows inner tab `index` of the tab row (palette jump or ⌘⌥digit);
    /// `false` when the row has no such tab.
    pub fn show_tab(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(section) = LabSection::at(index) else {
            return false;
        };
        self.section = section;
        self.validation = None;
        self.rehearsal_validation = None;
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

impl Render for IndexLabView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        let body = match self.section {
            LabSection::Setup => self.render_setup(cx),
            LabSection::Results => self.render_results(cx),
            LabSection::Evidence => self.render_evidence(cx),
            LabSection::Storage => self.render_storage(cx),
            LabSection::Rehearsal => self.render_rehearsal(cx),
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
                        LabSection::Setup => this.prepare(cx),
                        LabSection::Evidence => this.look_up_missed(cx),
                        LabSection::Rehearsal => this.preview_candidates(cx),
                        LabSection::Storage => this.load_fragments(cx),
                        LabSection::Results => {}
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
                let count = LabSection::ALL.len();
                let next = if forward {
                    (this.section.index() + 1) % count
                } else {
                    (this.section.index() + count - 1) % count
                };
                this.section = LabSection::at(next).expect("section index is in range");
                cx.notify();
                cx.stop_propagation();
            }))
            .child({
                let tabs = self.render_tabs(cx);
                self.render_header(tabs, cx)
            })
            .children(self.render_status())
            .children(self.render_validation())
            .child(body)
    }
}

impl LanceOpHost for IndexLabView {
    fn is_closed(&self) -> bool {
        self.closed
    }
}

impl Drop for IndexLabView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use sqlly_lance::DistanceMetric;

    use super::*;

    #[test]
    fn metric_select_indices_round_trip() {
        for metric in [
            DistanceMetric::L2,
            DistanceMetric::Cosine,
            DistanceMetric::Dot,
        ] {
            assert_eq!(metric_at(metric_index(metric)), Some(metric));
        }
        assert_eq!(metric_at(3), None);
    }

    #[test]
    fn lab_sections_round_trip_through_tab_indices() {
        for (index, section) in LabSection::ALL.into_iter().enumerate() {
            assert_eq!(section.index(), index);
            assert_eq!(LabSection::at(index), Some(section));
        }
        assert_eq!(LabSection::at(LabSection::ALL.len()), None);
    }

    #[test]
    fn built_in_configurations_read_in_words_and_named_lanes_stay_as_typed() {
        assert_eq!(configuration_label("exact"), "Exact search");
        assert_eq!(configuration_label("ann_current"), "Current index settings");
        assert_eq!(configuration_label("ann_nprobes_8"), "Index, nprobes 8");
        assert_eq!(configuration_label("ann_lane_3"), "Index lane 3");
        assert_eq!(configuration_label("ann_nprobes_x"), "ann_nprobes_x");
        assert_eq!(configuration_label("my_lane"), "my_lane");
        assert_eq!(
            configuration_label("ivf_pq/ann_current"),
            "ivf_pq / Current index settings"
        );
        assert_eq!(
            configuration_labels(&["exact".into(), "fast".into()]),
            "Exact search, fast"
        );
    }

    #[test]
    fn execution_labels_fall_back_to_unknown() {
        assert_eq!(execution_key("exact"), "lance.index_lab.execution_exact");
        assert_eq!(
            execution_key("hybrid_rrf"),
            "lance.index_lab.execution_hybrid"
        );
        assert_eq!(
            execution_key("something-new"),
            "lance.index_lab.execution_unknown"
        );
    }
}
