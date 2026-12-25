//! Embedding Observatory: profiles a vector column for missing, empty,
//! invalid, duplicate and outlier embeddings, shows the norm and label
//! distributions, a PCA scatter coloured by metadata, sampled component and
//! neighbour-density statistics, model provenance, version drift with
//! uncertainty, and checks the run against versioned validation rules the
//! user edits. Repair is never performed here: a planned predicate whose
//! match count was previewed is handed to Management, which still requires
//! its own preview and approval.

#[path = "observatory_model.rs"]
mod observatory_model;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, BorderStyle, Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase,
    Entity, EventEmitter, FocusHandle, Focusable, Hsla, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, Subscription, Task, Window, canvas, div,
    fill, outline, point, prelude::*, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::embedding_lab::{
    AnomalyClass, DensityOptions, EmbeddingObservatoryRun, EmbeddingProfileReport,
    MAX_PROFILE_ROW_BUDGET, NormHistogramBin, ObservatoryOptions, PcaPoint2d, ProjectionAlgorithm,
    RetrievalDriftReport, RuleEvaluation, RuleStatus, VersionDriftSummary, VersionOverlayReport,
    VersionPointStatus,
};

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid, selected_source_row};

use super::lab_backend::{LabSchema, NativeLabBackend, RecordLookup, SharedObservatoryBackend};
use super::management::{management_error_message, metadata_grid};
use super::management_backend::ManagementError;
use super::op_host::{self, LanceOpHost};
use super::view_model::{LanceErrorKind, OperationPhase, OperationState};
use super::view_support::{
    ChartInsets, column, disclosure_toggle, empty_text, error_text, field, fitted_grid_pane, note,
    note_text, paint_label, paint_line, path_status_line, resizable_pane, sanitize_filename,
    section_label, status_line, warning_text,
};
use drift_model::{DriftForm, DriftValidation};
use drift_signal::DriftControls;
use observatory_model::{
    AnomalyRow, HitCandidate, LabelRow, Lasso, MAX_SCATTER_POINTS, NULL_LABEL, ObservatoryForm,
    ObservatoryValidation, PlanePoint, ProfileVerdict, ProjectedOverlayPoint, ScatterPointCategory,
    ScatterScale, ScatterSpread, SelectedScatterPoint, VersionOverlayColorRole,
    VersionOverlayStats, anomaly_rows, build_detective_handoff, duplicate_partner_map,
    hit_test_scatter, label_color_indices, label_rows, norm_stats, profile_verdict,
    project_version_overlay, scatter_paint_indices, visible_anomaly_rows,
};
use rules_model::{
    RepairDraft, RepairDraftError, RepairState, RuleDraft, RuleDraftError, RuleEditor, RulesError,
};

mod drift_model;
mod drift_signal;
mod grids;
mod operations;
mod render;
mod render_extras;
mod render_rules;
mod rule_controls;
mod rule_grids;
mod rules;
mod rules_model;
mod scatter;
mod text;
use grids::*;
use rule_controls::RuleControls;
use rule_grids::*;
use text::*;

/// Hand-offs from Embedding Observatory to other sections of the table tab.
#[derive(Debug, Clone)]
pub enum ObservatoryEvent {
    /// Asks the workbench to switch to Management with `predicate` filled into
    /// its delete form. The mutation still goes through preview and approval.
    RepairRequested(String),
    /// Jumps to the Data tab filtered to `row_id`.
    InspectInData { row_id: String, id_column: String },
    /// Jumps to the Media Explorer tab for `row_id`.
    OpenInMedia { row_id: String, id_column: String },
    /// Opens Retrieval Detective with `row_id` as the expected target and an
    /// optional active query vector from the scatter overlay.
    SendToDetective {
        row_id: String,
        id_column: String,
        vector_column: Option<String>,
        query_vector: Option<Vec<f32>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObservatorySection {
    Profile,
    Scatter,
    Sample,
    Versions,
    Rules,
    Repair,
}

impl ObservatorySection {
    const ALL: [Self; 6] = [
        Self::Profile,
        Self::Scatter,
        Self::Sample,
        Self::Versions,
        Self::Rules,
        Self::Repair,
    ];

    fn index(self) -> usize {
        match self {
            Self::Profile => 0,
            Self::Scatter => 1,
            Self::Sample => 2,
            Self::Versions => 3,
            Self::Rules => 4,
            Self::Repair => 5,
        }
    }

    fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    fn tab_key(self) -> &'static str {
        match self {
            Self::Profile => "lance.observatory.profile_tab",
            Self::Scatter => "lance.observatory.scatter_tab",
            Self::Sample => "lance.observatory.sample_tab",
            Self::Versions => "lance.observatory.versions_tab",
            Self::Rules => "lance.observatory.rules_tab",
            Self::Repair => "lance.observatory.repair_tab",
        }
    }
}

#[derive(Debug, Default)]
struct Errors {
    load: Option<ManagementError>,
    profile: Option<ManagementError>,
    records: Option<ManagementError>,
    export: Option<ManagementError>,
    repair: Option<ManagementError>,
    rules: Option<RulesError>,
    drift: Option<ManagementError>,
    suite: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayRole {
    None,
    Both,
    ExactOnly,
    AnnOnly,
}

/// One plotted point in plane coordinates with its resolved colour.
#[derive(Debug, Clone)]
struct ScatterPoint {
    plane: PlanePoint,
    color: Hsla,
    selected: bool,
    overlay: OverlayRole,
}

type ScatterThemeKey = (Hsla, [Hsla; crate::theme::CATEGORICAL_LEN]);

struct CachedScatterPoints {
    theme_key: ScatterThemeKey,
    points: Arc<Vec<ScatterPoint>>,
}

#[derive(Debug, Clone)]
struct LegendEntry {
    label: String,
    count: usize,
    color: Hsla,
}

/// Placement of the plot area inside the scatter canvas, recorded at paint
/// time so mouse positions can be mapped back to plane coordinates.
#[derive(Debug, Clone, Copy)]
struct ScatterLayout {
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
}

impl ScatterLayout {
    fn plane(self, position: Point<Pixels>) -> PlanePoint {
        let x = ((f32::from(position.x) - self.origin_x) / self.width).clamp(0.0, 1.0);
        let y = ((f32::from(position.y) - self.origin_y) / self.height).clamp(0.0, 1.0);
        PlanePoint::new(x as f64, y as f64)
    }

    fn window(self, point: PlanePoint) -> (f32, f32) {
        (
            self.origin_x + point.x as f32 * self.width,
            self.origin_y + point.y as f32 * self.height,
        )
    }
}

/// Legend rows above this are folded into a single "more labels" line.
const LEGEND_LIMIT: usize = 24;

fn text_input(
    cx: &mut Context<ObservatoryView>,
    window: &mut Window,
    value: &str,
) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).default_value(value))
}

fn select_subscription(
    select: &Entity<SelectState<Vec<String>>>,
    window: &mut Window,
    cx: &mut Context<ObservatoryView>,
    apply: impl Fn(&mut ObservatoryView, usize, &mut Context<ObservatoryView>) + 'static,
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

fn change_subscription(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut Context<ObservatoryView>,
    apply: impl Fn(&mut ObservatoryView, &str, &mut Context<ObservatoryView>) + 'static,
) -> Subscription {
    cx.subscribe_in(
        input,
        window,
        move |this, input, event: &InputEvent, _window, cx| match event {
            InputEvent::Change if !this.syncing_controls => {
                let value = input.read(cx).value().to_string();
                apply(this, &value, cx);
                cx.notify();
            }
            _ => {}
        },
    )
}

pub struct ObservatoryView {
    backend: Option<SharedObservatoryBackend>,
    table: String,
    version: Option<u64>,
    form: ObservatoryForm,
    section: ObservatorySection,
    schema: Option<LabSchema>,
    versions: Vec<u64>,
    /// The last observatory run; `report` is its profile.
    run: Option<Arc<EmbeddingObservatoryRun>>,
    report: Option<Arc<EmbeddingProfileReport>>,
    projection: ProjectionAlgorithm,
    lasso: Lasso,
    /// Empty means no filter: every sampled point is listed.
    selected_ids: Vec<String>,
    scatter_scale: ScatterScale,
    color_indices: BTreeMap<String, usize>,
    points: Vec<PcaPoint2d>,
    scatter_points_cache: Option<CachedScatterPoints>,
    rule_editor: RuleEditor,
    rule_draft: RuleDraft,
    rule_validation: Option<RuleDraftError>,
    evaluation: Option<RuleEvaluation>,
    repair_draft: RepairDraft,
    repair: RepairState,
    repair_validation: Option<RepairDraftError>,
    export_path: Option<String>,
    status: Option<&'static str>,
    /// Speaks each finished profile and export once for screen readers.
    announcer: crate::announce::StatusAnnouncer,
    validation: Option<ObservatoryValidation>,
    errors: Errors,
    anomaly_grid: Option<Entity<SqllyDataTable>>,
    /// Anomaly row indexes behind the grid's rows (see
    /// `visible_anomaly_rows`).
    anomaly_shown: Vec<usize>,
    /// "Show all checks": list the anomaly checks that found nothing too.
    show_all_checks: bool,
    /// "What each anomaly means" under the anomaly grid (collapsed).
    anomaly_notes_open: bool,
    /// "Histogram bins" under the norm histogram (collapsed): the chart is
    /// the primary view, the per-bin counts are the receipt.
    histogram_bins_open: bool,
    label_grid: Option<Entity<SqllyDataTable>>,
    histogram_grid: Option<Entity<SqllyDataTable>>,
    stats_grid: Option<Entity<SqllyDataTable>>,
    points_grid: Option<Entity<SqllyDataTable>>,
    drift_grid: Option<Entity<SqllyDataTable>>,
    rules_grid: Option<Entity<SqllyDataTable>>,
    rule_list_grid: Option<Entity<SqllyDataTable>>,
    drift_flag_grid: Option<Entity<SqllyDataTable>>,
    component_grid: Option<Entity<SqllyDataTable>>,
    density_grid: Option<Entity<SqllyDataTable>>,
    review_grid: Option<Entity<SqllyDataTable>>,
    record_grid: Option<Entity<SqllyDataTable>>,
    rule_controls: RuleControls,
    drift_controls: DriftControls,
    drift_form: DriftForm,
    drift_report: Option<RetrievalDriftReport>,
    drift_validation: Option<DriftValidation>,
    signal_grid: Option<Entity<SqllyDataTable>>,
    anchor_grid: Option<Entity<SqllyDataTable>>,
    judged_grid: Option<Entity<SqllyDataTable>>,
    fixed_layout_grid: Option<Entity<SqllyDataTable>>,
    variable_layout_grid: Option<Entity<SqllyDataTable>>,
    drift_operation: OperationState,
    suite_operation: OperationState,
    /// The open judged-suite file dialog.
    suite_prompt: Option<Task<()>>,
    vector_select: Entity<SelectState<Vec<String>>>,
    id_select: Entity<SelectState<Vec<String>>>,
    label_select: Entity<SelectState<Vec<String>>>,
    compare_select: Entity<SelectState<Vec<String>>>,
    row_budget_input: Entity<InputState>,
    sample_budget_input: Entity<InputState>,
    query_overlay_input: Entity<InputState>,
    query_overlay_text: String,
    query_overlay: Option<sqlly_services::embedding_lab::QueryOverlayResult>,
    query_overlay_vector: Option<Vec<f32>>,
    query_overlay_error: Option<String>,
    query_overlay_operation: OperationState,
    show_version_overlay: bool,
    selected_point: Option<SelectedScatterPoint>,
    load_operation: OperationState,
    profile_operation: OperationState,
    records_operation: OperationState,
    export_operation: OperationState,
    rules_operation: OperationState,
    repair_operation: OperationState,
    scatter_layout: Rc<Cell<Option<ScatterLayout>>>,
    controls_dirty: bool,
    syncing_controls: bool,
    focus_handle: FocusHandle,
    focus_pending: bool,
    /// The open rules-file dialog; a newer dialog replaces it.
    rules_prompt: Option<Task<()>>,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for ObservatoryView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ObservatoryEvent> for ObservatoryView {}

impl ObservatoryView {
    /// `backend` is opened natively in the background when `None`.
    pub fn new(
        profile: ConnectionProfile,
        table: impl Into<String>,
        version: Option<u64>,
        backend: Option<SharedObservatoryBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = ObservatoryForm::default();
        let vector_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let id_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let label_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let compare_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let row_budget_input = text_input(cx, window, &form.row_budget);
        let sample_budget_input = text_input(cx, window, &form.sample_budget);
        let query_overlay_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("[0.1, -0.2, ...]"));

        let mut subscriptions = Vec::new();
        subscriptions.push(select_subscription(
            &vector_select,
            window,
            cx,
            |this, index, _cx| {
                let selected = this
                    .vector_choices()
                    .get(index)
                    .map(|choice| choice.path.clone());
                if selected.is_some() {
                    this.form.vector_column = selected;
                    this.invalidate_report();
                }
            },
        ));
        subscriptions.push(change_subscription(
            &query_overlay_input,
            window,
            cx,
            |this, value, _cx| {
                this.query_overlay_text = value.to_owned();
                this.query_overlay_error = None;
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
                    if this.form.label_column == this.form.id_column {
                        this.form.label_column = None;
                    }
                    this.controls_dirty = true;
                    this.invalidate_report();
                }
            },
        ));
        subscriptions.push(select_subscription(
            &label_select,
            window,
            cx,
            |this, index, _cx| {
                let selected = this
                    .label_candidates()
                    .get(index.wrapping_sub(1))
                    .map(ToOwned::to_owned);
                let selected = if index == 0 { None } else { selected };
                if this.form.label_column != selected {
                    this.form.label_column = selected;
                    this.invalidate_report();
                }
            },
        ));
        subscriptions.push(select_subscription(
            &compare_select,
            window,
            cx,
            |this, index, _cx| {
                let selected = if index == 0 {
                    None
                } else {
                    this.versions.get(index - 1).copied()
                };
                if this.form.compare_version != selected {
                    this.form.compare_version = selected;
                    this.invalidate_report();
                }
            },
        ));
        for input in [&row_budget_input, &sample_budget_input] {
            subscriptions.push(change_subscription(
                input,
                window,
                cx,
                |this, _value, _cx| {
                    this.validation = None;
                    this.invalidate_report();
                },
            ));
        }
        subscriptions.push(change_subscription(
            &row_budget_input,
            window,
            cx,
            |this, value, _cx| this.form.row_budget = value.to_owned(),
        ));
        subscriptions.push(change_subscription(
            &sample_budget_input,
            window,
            cx,
            |this, value, _cx| this.form.sample_budget = value.to_owned(),
        ));

        let rule_controls = RuleControls::new(window, cx, &mut subscriptions);
        let drift_controls = DriftControls::new(window, cx, &mut subscriptions);

        // Select labels and grid headers are plain strings once installed;
        // re-read them when the application language changes.
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.relocalize(cx);
            },
        ));
        let mut this = Self {
            backend,
            table: table.into(),
            version,
            form,
            section: ObservatorySection::Profile,
            schema: None,
            versions: Vec::new(),
            run: None,
            report: None,
            projection: ProjectionAlgorithm::Pca,
            lasso: Lasso::default(),
            selected_ids: Vec::new(),
            scatter_scale: ScatterScale::default(),
            color_indices: BTreeMap::new(),
            points: Vec::new(),
            scatter_points_cache: None,
            rule_editor: RuleEditor::default(),
            rule_draft: RuleDraft::default(),
            rule_validation: None,
            evaluation: None,
            repair_draft: RepairDraft::default(),
            repair: RepairState::default(),
            repair_validation: None,
            export_path: None,
            status: None,
            announcer: Default::default(),
            validation: None,
            errors: Errors::default(),
            anomaly_grid: None,
            anomaly_shown: Vec::new(),
            show_all_checks: false,
            anomaly_notes_open: false,
            histogram_bins_open: false,
            label_grid: None,
            histogram_grid: None,
            stats_grid: None,
            points_grid: None,
            drift_grid: None,
            rules_grid: None,
            rule_list_grid: None,
            drift_flag_grid: None,
            component_grid: None,
            density_grid: None,
            review_grid: None,
            record_grid: None,
            rule_controls,
            drift_controls,
            drift_form: DriftForm::default(),
            drift_report: None,
            drift_validation: None,
            signal_grid: None,
            anchor_grid: None,
            judged_grid: None,
            fixed_layout_grid: None,
            variable_layout_grid: None,
            drift_operation: OperationState::default(),
            suite_operation: OperationState::default(),
            suite_prompt: None,
            vector_select,
            id_select,
            label_select,
            compare_select,
            row_budget_input,
            sample_budget_input,
            query_overlay_input,
            query_overlay_text: String::new(),
            query_overlay: None,
            query_overlay_vector: None,
            query_overlay_error: None,
            query_overlay_operation: OperationState::default(),
            show_version_overlay: true,
            selected_point: None,
            load_operation: OperationState::default(),
            profile_operation: OperationState::default(),
            records_operation: OperationState::default(),
            export_operation: OperationState::default(),
            rules_operation: OperationState::default(),
            repair_operation: OperationState::default(),
            scatter_layout: Rc::new(Cell::new(None)),
            controls_dirty: true,
            syncing_controls: false,
            focus_handle: cx.focus_handle(),
            focus_pending: true,
            rules_prompt: None,
            closed: false,
            _subscriptions: subscriptions,
        };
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
            &mut self.profile_operation,
            &mut self.drift_operation,
            &mut self.suite_operation,
            &mut self.records_operation,
            &mut self.export_operation,
            &mut self.rules_operation,
            &mut self.repair_operation,
            &mut self.load_operation,
        ]);
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.rules_prompt = None;
        self.suite_prompt = None;
        self.closed = true;
        op_host::close_all(&mut [
            &mut self.load_operation,
            &mut self.drift_operation,
            &mut self.suite_operation,
            &mut self.profile_operation,
            &mut self.records_operation,
            &mut self.export_operation,
            &mut self.rules_operation,
            &mut self.repair_operation,
        ]);
    }

    /// The dataset moved under the panel: the profile is stale and is
    /// dropped, then the schema and version list are reloaded.
    pub fn observe_head(&mut self, new_version: u64, cx: &mut Context<Self>) {
        let _ = new_version;
        self.load_operation.invalidate();
        self.drift_operation.invalidate();
        self.suite_operation.invalidate();
        self.profile_operation.invalidate();
        self.records_operation.invalidate();
        self.export_operation.invalidate();
        self.rules_operation.invalidate();
        self.repair_operation.invalidate();
        self.version = None;
        self.invalidate_report();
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

    fn relocalize(&mut self, cx: &mut Context<Self>) {
        self.controls_dirty = true;
        if !self.points.is_empty() {
            self.rebuild_points_grid(cx);
        }
        if let Some(report) = self.report.clone() {
            let labels = label_rows(&report.label_counts);
            self.label_grid = label_grid(&labels, cx);
            self.histogram_grid = histogram_grid(&report.norm_distribution.histogram, cx);
            self.stats_grid = stats_grid(&norm_stats(&report.norm_distribution), cx);
            self.drift_grid = report
                .drift
                .as_ref()
                .and_then(|drift| drift_grid(drift, cx));
            self.rebuild_anomaly_grid(cx);
            self.rebuild_layout_grids(cx);
        }
        if let Some(run) = self.run.as_ref() {
            self.component_grid = run
                .components
                .as_ref()
                .and_then(|components| component_grid(components, cx));
            self.density_grid = run
                .density
                .as_ref()
                .and_then(|density| density_grid(density, cx));
        }
        self.rebuild_rule_grids(cx);
        if let Some(plan) = self.repair.plan.as_ref() {
            self.review_grid = review_queue_grid(plan, cx);
        }
        self.rebuild_drift_signal_grids(cx);
        cx.notify();
    }

    // ---- lasso --------------------------------------------------------------

    // ---- rendering ---------------------------------------------------------
}

// ---- charts ---------------------------------------------------------------

// ---- grids ----------------------------------------------------------------

impl ObservatoryView {
    /// Shows inner tab `index` of the tab row (palette jump or ⌘⌥digit);
    /// `false` when the row has no such tab.
    pub fn show_tab(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(section) = ObservatorySection::at(index) else {
            return false;
        };
        self.section = section;
        cx.notify();
        true
    }

    /// The selected inner tab (past the end when none is).
    pub fn selected_tab(&self) -> usize {
        self.section.index()
    }

    /// How many tabs the inner tab row shows.
    pub fn tab_count() -> usize {
        ObservatorySection::ALL.len()
    }
}

impl Render for ObservatoryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        let body = match self.section {
            ObservatorySection::Profile => self.render_profile(cx),
            ObservatorySection::Scatter => self.render_scatter(cx),
            ObservatorySection::Sample => self.render_sample(cx),
            ObservatorySection::Versions => self.render_versions(cx),
            ObservatorySection::Rules => self.render_rules(cx),
            ObservatorySection::Repair => self.render_repair(cx),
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
                    if (!this.selected_ids.is_empty() || this.selected_point.is_some())
                        && !this.profile_operation.is_active()
                    {
                        this.clear_selection(cx);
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
                    this.profile(cx);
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
                let count = ObservatorySection::ALL.len();
                let next = if forward {
                    (this.section.index() + 1) % count
                } else {
                    (this.section.index() + count - 1) % count
                };
                this.section = ObservatorySection::at(next).expect("section index is in range");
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

impl LanceOpHost for ObservatoryView {
    fn is_closed(&self) -> bool {
        self.closed
    }
}

impl Drop for ObservatoryView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::observatory_model::AnomalyKind;
    use super::scatter::scatter_layout;
    use super::*;

    /// Labels take the theme's categorical colours by sorted name (see
    /// `color_indices`), cycling past the end, so a label keeps its colour
    /// between renders and versions and every colour clears 3:1 on the
    /// panel (`theme.rs::wcag`).
    #[test]
    fn label_colours_cycle_through_the_categorical_palette() {
        let len = crate::theme::CATEGORICAL_LEN;
        assert_eq!(Theme::categorical(len), Theme::categorical(0));
        let colours: Vec<_> = (0..len).map(Theme::categorical).collect();
        for (index, colour) in colours.iter().enumerate() {
            assert!(!colours[index + 1..].contains(colour));
        }
    }

    #[test]
    fn sections_round_trip_through_tab_indices() {
        for section in ObservatorySection::ALL {
            assert_eq!(ObservatorySection::at(section.index()), Some(section));
        }
        assert_eq!(ObservatorySection::at(ObservatorySection::ALL.len()), None);
    }

    #[test]
    fn anomaly_kinds_have_unique_names_and_buckets() {
        let keys: Vec<&str> = AnomalyKind::ALL.iter().map(|kind| kind.key()).collect();
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(keys.len(), unique.len());
        assert!(
            keys.iter()
                .all(|key| key.starts_with("lance.observatory.anomaly_"))
        );
    }

    #[test]
    fn percent_text_is_empty_without_rows() {
        assert_eq!(percent_text(1, 0), "");
        assert_eq!(percent_text(1, 4), "25.00%");
    }

    #[test]
    fn scatter_layout_maps_the_plane_onto_the_padded_bounds() {
        let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(210.0), px(110.0)));
        let layout = scatter_layout(bounds);
        let (x, y) = layout.window(PlanePoint::new(0.0, 0.0));
        assert_eq!(x, layout.origin_x);
        assert_eq!(y, layout.origin_y);
        let back = layout.plane(point(px(x + 10.0), px(y)));
        assert!((back.x - 10.0 / f64::from(layout.width)).abs() < 1e-6);
        assert_eq!(back.y, 0.0);
    }

    #[test]
    fn validation_and_rule_errors_have_localized_text() {
        for error in [
            ObservatoryValidation::VectorColumnRequired,
            ObservatoryValidation::IdColumnRequired,
            ObservatoryValidation::SameColumn,
            ObservatoryValidation::LabelColumnReserved,
            ObservatoryValidation::RowBudget,
            ObservatoryValidation::SampleBudget,
            ObservatoryValidation::SameVersion,
            ObservatoryValidation::ExpectedDimensions,
        ] {
            let text = validation_text(error);
            assert!(!text.is_empty() && !text.starts_with("lance."), "{text}");
        }
        for error in [
            DriftValidation::ProfileColumns,
            DriftValidation::CandidateColumn,
            DriftValidation::K,
            DriftValidation::Anchors,
            DriftValidation::Seed,
            DriftValidation::SameSide,
        ] {
            let text = drift_validation_text(error);
            assert!(!text.is_empty() && !text.starts_with("lance."), "{text}");
        }
        for error in [
            RulesError::Unreadable("rules.json: denied".into()),
            RulesError::Invalid("eof".into()),
        ] {
            let text = rules_error_text(&error);
            assert!(!text.is_empty() && !text.starts_with("lance."), "{text}");
        }
    }
}
