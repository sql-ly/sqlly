//! Ingestion & Chunking Lab (WOW-08) with the database-to-AI bridge
//! (WOW-11). The lab drives `sqlly_services::ingestion`: pick a source, preview
//! it read-only with column classifications, compare chunking strategies,
//! review the cost estimate, dry-run the plan, then write the isolated test
//! table only after the explicit write approval. Every write, paid call and
//! network call is off until the user turns it on for this run.

mod bridge;
mod controls;
mod evaluate;
mod grids;
pub(crate) mod model;
mod operations;
mod render;
mod render_stages;
mod steps;
mod text;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::ingestion::{
    ChunkPreview, DataMovement, IngestionRun, MetadataHit, PipelineExport, SemanticMetadataIndex,
    SourceSnapshot,
};

use crate::lance::management_model::WritePermission;
use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid, selected_source_row};

use super::view_model::{OperationPhase, OperationState};
use super::view_support::{
    column, empty_text, error_text, field, note, note_text, resizable_pane, section_label,
    status_line, warning_text,
};
use model::{DraftError, DraftField, IngestionDraft, LabError, PipelineStage, StrategyKind};
use steps::LabStep;

/// Emitted after the lab wrote a Lance table, so the workbench can refresh
/// the explorer.
#[derive(Debug, Clone)]
pub enum IngestionEvent {
    Written { path: PathBuf, table: String },
}

/// The joined sample, already converted for the grid.
#[derive(Debug, Clone)]
pub(crate) struct JoinOutcome {
    /// The search text the hits came from; `None` is a plain scan sample.
    pub hits_query: Option<String>,
    pub movement: DataMovement,
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

#[derive(Default)]
struct Operations {
    preview: OperationState,
    chunks: OperationState,
    pipeline: OperationState,
    history: OperationState,
    export: OperationState,
    metadata: OperationState,
    join: OperationState,
}

impl Operations {
    fn all(&mut self) -> [&mut OperationState; 7] {
        [
            &mut self.preview,
            &mut self.chunks,
            &mut self.pipeline,
            &mut self.history,
            &mut self.export,
            &mut self.metadata,
            &mut self.join,
        ]
    }
}

#[derive(Default)]
struct Grids {
    columns: Option<Entity<SqllyDataTable>>,
    records: Option<Entity<SqllyDataTable>>,
    comparison: Option<Entity<SqllyDataTable>>,
    chunks: Option<Entity<SqllyDataTable>>,
    counts: Option<Entity<SqllyDataTable>>,
    history: Option<Entity<SqllyDataTable>>,
    metadata: Option<Entity<SqllyDataTable>>,
    join: Option<Entity<SqllyDataTable>>,
}

/// Every select in the lab, rebuilt together when the language changes.
struct Selects {
    source: Entity<SelectState<Vec<String>>>,
    connection: Entity<SelectState<Vec<String>>>,
    format: Entity<SelectState<Vec<String>>>,
    strategy: Entity<SelectState<Vec<String>>>,
    tokenizer: Entity<SelectState<Vec<String>>>,
    embedding_profile: Entity<SelectState<Vec<String>>>,
    provider: Entity<SelectState<Vec<String>>>,
    isolation: Entity<SelectState<Vec<String>>>,
    delete_policy: Entity<SelectState<Vec<String>>>,
    index: Entity<SelectState<Vec<String>>>,
    judgment: Entity<SelectState<Vec<String>>>,
}

pub struct IngestionLabView {
    draft: IngestionDraft,
    profile_writable: bool,
    relational_profiles: Vec<ConnectionProfile>,
    embedding_profiles: Vec<sqlly_services::embedding_profiles::EmbeddingProfile>,
    snapshot: Option<SourceSnapshot>,
    /// Column names of the last previewed source, offered by the column
    /// pickers. Kept when only the column mapping changes (which drops the
    /// snapshot); cleared when the source itself changes.
    source_columns: Vec<String>,
    previews: Vec<(StrategyKind, ChunkPreview)>,
    /// Which comparison row's chunk boundaries are listed.
    preview_index: usize,
    plan: Option<IngestionRun>,
    run: Option<IngestionRun>,
    history: Vec<IngestionRun>,
    export: Option<PipelineExport>,
    metadata_index: Option<Arc<SemanticMetadataIndex>>,
    metadata_hits: Vec<MetadataHit>,
    join: Option<JoinOutcome>,
    failed_at: Option<PipelineStage>,
    draft_error: Option<DraftError>,
    error: Option<LabError>,
    /// The form step the strip has open; only its fields are shown.
    step: LabStep,
    /// The field a draft error named, focused on the next render.
    focus_field: Option<DraftField>,
    status: Option<(&'static str, String)>,
    /// Speaks each run's receipt or failure once for screen readers.
    announcer: crate::announce::StatusAnnouncer,
    ops: Operations,
    grids: Grids,
    inputs: BTreeMap<DraftField, Entity<InputState>>,
    query_input: Entity<TextareaState>,
    sample_input: Entity<TextareaState>,
    metadata_query_input: Entity<InputState>,
    selects: Selects,
    /// Values set from outside an input (file dialogs), applied in render
    /// where the window is available.
    pending_values: Vec<(DraftField, String)>,
    controls_dirty: bool,
    syncing_controls: bool,
    path_prompt: Option<Task<()>>,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<IngestionEvent> for IngestionLabView {}

impl Focusable for IngestionLabView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl IngestionLabView {
    /// `profile` is the Lance tab's connection: an embedded LanceDB folder
    /// is offered as the default destination.
    pub fn new(profile: &ConnectionProfile, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let target = (profile.database_type == DatabaseType::LanceDb)
            .then(|| PathBuf::from(&profile.server));
        let profile_writable = WritePermission::from_profile(profile, None).context_allows_writes();
        let draft = IngestionDraft::new(target.as_deref());
        let mut subscriptions = Vec::new();
        let inputs = controls::build_inputs(&draft, window, cx, &mut subscriptions);
        let query_input = controls::build_textarea(
            "lance.ingestion.query_placeholder",
            window,
            cx,
            &mut subscriptions,
            |this, value| {
                if this.draft.set(DraftField::Query, value) {
                    this.source_columns.clear();
                    this.invalidate_source();
                }
            },
        );
        let sample_input = controls::build_textarea(
            "lance.ingestion.sample_placeholder",
            window,
            cx,
            &mut subscriptions,
            |this, _value| this.invalidate_previews(),
        );
        let metadata_query_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.ingestion.metadata_query_placeholder",
            ))
        });
        let selects = controls::build_selects(window, cx, &mut subscriptions);
        subscriptions.push(super::op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.controls_dirty = true;
                this.rebuild_grids(cx);
                cx.notify();
            },
        ));
        let mut this = Self {
            draft,
            profile_writable,
            relational_profiles: controls::relational_profiles(),
            embedding_profiles: controls::embedding_profiles(),
            snapshot: None,
            source_columns: Vec::new(),
            previews: Vec::new(),
            preview_index: 0,
            plan: None,
            run: None,
            history: Vec::new(),
            export: None,
            metadata_index: None,
            metadata_hits: Vec::new(),
            join: None,
            failed_at: None,
            draft_error: None,
            error: None,
            step: LabStep::default(),
            focus_field: None,
            status: None,
            announcer: Default::default(),
            ops: Operations::default(),
            grids: Grids::default(),
            inputs,
            query_input,
            sample_input,
            metadata_query_input,
            selects,
            pending_values: Vec::new(),
            controls_dirty: true,
            syncing_controls: false,
            path_prompt: None,
            focus_handle: cx.focus_handle(),
            focus_pending: false,
            closed: false,
            _subscriptions: subscriptions,
        };
        this.load_history(cx);
        this
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Re-reads the saved connections and the run history.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.relational_profiles = controls::relational_profiles();
        self.embedding_profiles = controls::embedding_profiles();
        self.controls_dirty = true;
        self.load_history(cx);
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = super::op_host::cancel_all(&mut self.ops.all());
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.path_prompt = None;
        super::op_host::close_all(&mut self.ops.all());
    }

    fn busy(&self) -> bool {
        [
            &self.ops.preview,
            &self.ops.chunks,
            &self.ops.pipeline,
            &self.ops.history,
            &self.ops.export,
            &self.ops.metadata,
            &self.ops.join,
        ]
        .iter()
        .any(|operation| operation.is_active())
    }

    /// The source or its mapping changed: the preview, classifications,
    /// plan and anything built from them are stale.
    fn invalidate_source(&mut self) {
        self.snapshot = None;
        self.grids.columns = None;
        self.grids.records = None;
        self.metadata_index = None;
        self.metadata_hits.clear();
        self.grids.metadata = None;
        self.invalidate_plan();
    }

    fn invalidate_previews(&mut self) {
        self.previews.clear();
        self.grids.comparison = None;
        self.grids.chunks = None;
    }

    /// Any draft change makes the dry run, the export and the write
    /// approval's basis stale.
    fn invalidate_plan(&mut self) {
        self.plan = None;
        self.export = None;
        self.draft_error = None;
        self.failed_at = None;
        self.grids.counts = None;
    }

    fn rebuild_grids(&mut self, cx: &mut Context<Self>) {
        self.grids.columns = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| grids::columns_grid(snapshot, cx));
        self.grids.records = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| grids::records_grid(snapshot, cx));
        self.grids.comparison = grids::comparison_grid(&self.previews, cx);
        self.grids.chunks = self
            .previews
            .get(self.preview_index)
            .and_then(|(_, preview)| grids::chunks_grid(preview, cx));
        self.grids.counts = self
            .run
            .as_ref()
            .or(self.plan.as_ref())
            .and_then(|run| grids::counts_grid(run, cx));
        self.grids.history = grids::history_grid(&self.history, cx);
        self.grids.metadata = grids::metadata_grid(&self.metadata_hits, cx);
        self.grids.join = self.join.as_ref().and_then(|join| {
            build_result_grid(
                &ToolQuerySet {
                    columns: join.columns.clone(),
                    rows: join.rows.clone(),
                },
                cx,
            )
        });
    }

    /// The history row the user selected, if any.
    fn selected_history_run(&self, cx: &App) -> Option<&IngestionRun> {
        let row = self
            .grids
            .history
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))?;
        self.history.get(row)
    }

    /// Follows the comparison grid's selected row into the boundary list.
    fn sync_preview_selection(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self
            .grids
            .comparison
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
        else {
            return;
        };
        if row != self.preview_index && row < self.previews.len() {
            self.preview_index = row;
            self.grids.chunks = grids::chunks_grid(&self.previews[row].1, cx);
        }
    }

    /// Records a failure and opens the step whose settings drive the stage
    /// that failed, so the fix is on screen.
    fn set_error(&mut self, error: LabError) {
        self.failed_at = error.stage;
        if let Some(stage) = error.stage {
            self.step = steps::step_for_stage(stage);
        }
        self.error = Some(error);
    }

    /// Records a draft problem, opens the step holding its field and
    /// focuses that field, so a Dry run pressed on another step shows the
    /// field it is waiting for.
    fn report_draft_error(&mut self, error: DraftError) {
        if let Some(step) = steps::step_for_draft_error(&error) {
            self.step = step;
        }
        self.focus_field = error.field();
        self.draft_error = Some(error);
    }

    fn open_step(&mut self, step: LabStep, cx: &mut Context<Self>) {
        if self.step != step {
            self.step = step;
            cx.notify();
        }
    }
}

impl Render for IngestionLabView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        self.sync_preview_selection(cx);
        if let Some(field) = self.focus_field.take() {
            if field == DraftField::Query {
                self.query_input
                    .update(cx, |state, cx| state.focus(window, cx));
            } else if let Some(input) = self.inputs.get(&field) {
                input.update(cx, |state, cx| state.focus(window, cx));
            }
        }
        let page = match self.step {
            LabStep::Source => self.render_source(cx),
            LabStep::Chunking => self.render_chunking(cx),
            LabStep::Embedding => self.render_embedding(cx),
            LabStep::Destination => self.render_target(cx),
            LabStep::History => self.render_history(cx),
            LabStep::Export => self.render_export(cx),
            LabStep::Bridge => self.render_bridge(cx),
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
            .child(self.render_toolbar(cx))
            .child(self.render_graph(cx))
            // One step's form at a time; the strip above opens the others.
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p(px(Theme::scaled(12.0)))
                    .child(page),
            )
            .child(self.render_footer(cx))
    }
}

impl Drop for IngestionLabView {
    fn drop(&mut self) {
        self.shutdown();
    }
}
