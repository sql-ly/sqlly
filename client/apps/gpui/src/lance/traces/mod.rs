//! RAG Trace Inspector (WOW-09): import an application's JSON Lines traces,
//! line up what each stage retrieved, sent to the model and cited, and name
//! the stage where an expected chunk disappeared. Traces stay local; nothing
//! is replayed except retrieval, and only through the Retrieval Detective.

pub(crate) mod model;
mod operations;
mod render;
mod text;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::scroll::ScrollableElement as _;
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_retrieval::TraceDetectiveSeed;

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid, selected_source_row};

use super::view_model::{OperationPhase, OperationState};
use super::view_support::{
    column, empty_text, error_text, field, note, note_text, section_label, status_line,
    warning_text,
};
use model::TraceLibrary;

/// Emitted when the user hands an expected chunk to the Retrieval Detective.
/// The table view pins the case to the dataset version the trace recorded.
#[derive(Debug, Clone)]
pub enum TraceInspectorEvent {
    OpenInDetective {
        seed: TraceDetectiveSeed,
        vector_json: String,
        /// The trace's query text, or `None` when it is shown as a
        /// fingerprint (the redaction option) or was never recorded.
        query_text: Option<String>,
        /// What the trace says happened to the chunk, so the Detective can
        /// show it beside its own verdict.
        trace_finding: Option<TraceSeedFinding>,
    },
}

/// Where the traced run lost an expected chunk, carried to the Detective as
/// data; its sentence is built when the Detective renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceSeedFinding {
    /// Retrieved (at `rank`, when the retrieval stage was traced), then
    /// absent from `stage`, for `reason` when the trace recorded one.
    LostAt {
        record: String,
        rank: Option<usize>,
        stage: sqlly_retrieval::TraceStage,
        reason: Option<sqlly_retrieval::DropReason>,
    },
    /// Retrieval was traced and never returned the chunk.
    NotRetrieved { record: String },
}

impl TraceSeedFinding {
    pub fn record(&self) -> &str {
        match self {
            Self::LostAt { record, .. } | Self::NotRetrieved { record } => record,
        }
    }

    /// One sentence for under the Detective's verdict.
    pub fn text(&self) -> String {
        match self {
            Self::LostAt {
                record,
                rank: Some(rank),
                stage,
                reason: Some(reason),
            } => crate::localization::format(
                "lance.detective.trace_lost_after_retrieval",
                &[
                    ("record", record.clone()),
                    ("rank", rank.to_string()),
                    (
                        "stage",
                        crate::localization::text(text::trace_stage_key(*stage)),
                    ),
                    (
                        "reason",
                        crate::localization::text(text::trace_drop_reason_key(*reason)),
                    ),
                ],
            ),
            Self::LostAt { record, stage, .. } => crate::localization::format(
                "lance.detective.trace_lost_at",
                &[
                    ("record", record.clone()),
                    (
                        "stage",
                        crate::localization::text(text::trace_stage_key(*stage)),
                    ),
                ],
            ),
            Self::NotRetrieved { record } => crate::localization::format(
                "lance.detective.trace_not_retrieved",
                &[("record", record.clone())],
            ),
        }
    }
}

/// A trace stage's name, for other Lance tools' sentences.
pub fn trace_stage_label(stage: sqlly_retrieval::TraceStage) -> String {
    crate::localization::text(text::trace_stage_key(stage))
}

/// A trace drop reason's name, for other Lance tools' sentences.
pub fn trace_drop_reason_label(reason: sqlly_retrieval::DropReason) -> String {
    crate::localization::text(text::trace_drop_reason_key(reason))
}

/// A failure shown under the toolbar: a catalog message plus the backend's
/// own detail (file paths, line numbers) through a placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TraceError {
    pub key: &'static str,
    pub detail: String,
}

/// Typed status notice shown in the toolbar; formatted in the active language
/// at render time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TraceStatus {
    Imported(usize),
    IdCopied(String),
    ChunkCopied(String),
    ReproSaved(String),
    SuiteSaved(String),
}

pub struct TraceInspectorView {
    library: Option<TraceLibrary>,
    source_path: Option<String>,
    list_grid: Option<Entity<SqllyDataTable>>,
    stage_grid: Option<Entity<SqllyDataTable>>,
    lineage_grid: Option<Entity<SqllyDataTable>>,
    findings_grid: Option<Entity<SqllyDataTable>>,
    /// The chunks of the stage picked on the pipeline strip.
    stage_detail_grid: Option<Entity<SqllyDataTable>>,
    /// Which stage the strip has selected for the detail grid.
    detail_stage: sqlly_retrieval::TraceStage,
    /// Whether the Details disclosure (every stage, chunk and finding) is open.
    details_open: bool,
    /// Whether the "About opening in Detective" disclosure is open.
    detective_about_open: bool,
    /// Whether a rejected import's parser message is shown.
    import_detail_open: bool,
    import_operation: OperationState,
    export_operation: OperationState,
    error: Option<TraceError>,
    status: Option<TraceStatus>,
    /// Which detective seed (expected chunk lost before the model) is offered.
    seed_index: usize,
    vector_input: Entity<InputState>,
    path_prompt: Option<Task<()>>,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TraceInspectorEvent> for TraceInspectorView {}

impl Focusable for TraceInspectorView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TraceInspectorView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let vector_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.traces.vector_placeholder",
            ))
        });
        let subscriptions = vec![super::op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.refresh_localized_grids(cx);
            },
        )];
        Self {
            library: None,
            source_path: None,
            list_grid: None,
            stage_grid: None,
            lineage_grid: None,
            findings_grid: None,
            stage_detail_grid: None,
            detail_stage: sqlly_retrieval::TraceStage::Retrieval,
            details_open: false,
            detective_about_open: false,
            import_detail_open: false,
            import_operation: OperationState::default(),
            export_operation: OperationState::default(),
            error: None,
            status: None,
            seed_index: 0,
            vector_input,
            path_prompt: None,
            focus_handle: cx.focus_handle(),
            focus_pending: false,
            closed: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Re-reads the last imported file, if any.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.source_path.clone() {
            self.read_traces(path.into(), cx);
        }
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = super::op_host::cancel_all(&mut [
            &mut self.import_operation,
            &mut self.export_operation,
        ]);
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.path_prompt = None;
        super::op_host::close_all(&mut [&mut self.import_operation, &mut self.export_operation]);
    }

    /// The table view could not build the detective case; say why here,
    /// where the user asked for it.
    pub fn detective_handoff_failed(&mut self, detail: String, cx: &mut Context<Self>) {
        self.error = Some(TraceError {
            key: "lance.traces.detective_failed",
            detail,
        });
        cx.notify();
    }

    fn busy(&self) -> bool {
        self.import_operation.is_active() || self.export_operation.is_active()
    }

    fn rebuild_grids(&mut self, cx: &mut Context<Self>) {
        let Some(library) = &self.library else {
            self.list_grid = None;
            self.stage_grid = None;
            self.lineage_grid = None;
            self.findings_grid = None;
            self.stage_detail_grid = None;
            return;
        };
        self.list_grid = list_grid(library, cx);
        self.rebuild_detail_grids(cx);
    }

    fn refresh_localized_grids(&mut self, cx: &mut Context<Self>) {
        let Some(library) = &self.library else {
            cx.notify();
            return;
        };
        self.list_grid = list_grid(library, cx);
        if let Some(entry) = library.selected() {
            self.stage_detail_grid =
                render::stage_detail_grid(&entry.analysis, self.detail_stage, cx);
            self.stage_grid = render::stage_grid(&entry.analysis, cx);
            self.lineage_grid = render::lineage_grid(&entry.analysis, cx);
            self.findings_grid = render::findings_grid(&entry.analysis, cx);
        }
        cx.notify();
    }

    fn rebuild_detail_grids(&mut self, cx: &mut Context<Self>) {
        let entry = self.library.as_ref().and_then(TraceLibrary::selected);
        let Some(entry) = entry else {
            self.stage_grid = None;
            self.lineage_grid = None;
            self.findings_grid = None;
            self.stage_detail_grid = None;
            return;
        };
        self.detail_stage = model::default_detail_stage(&entry.analysis);
        self.stage_detail_grid = render::stage_detail_grid(&entry.analysis, self.detail_stage, cx);
        self.stage_grid = render::stage_grid(&entry.analysis, cx);
        self.lineage_grid = render::lineage_grid(&entry.analysis, cx);
        self.findings_grid = render::findings_grid(&entry.analysis, cx);
        self.seed_index = 0;
    }

    /// Follows the trace list's selected row into the detail panes. A
    /// click selects a cell; the list picks a whole trace, so the cell
    /// becomes its row and the highlight spans it.
    fn sync_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(grid) = &self.list_grid {
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, cx| {
                if let Some(row) = whole_row(&state.selection) {
                    state.selection = sqlly_datatable::Selection::Row(row);
                    cx.notify();
                }
            });
        }
        let Some(row) = self
            .list_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
        else {
            return;
        };
        let changed = self
            .library
            .as_mut()
            .is_some_and(|library| library.select(row));
        if changed {
            // Receipts and failures (a refused Detective handoff, say)
            // belong to the trace they were about.
            self.status = None;
            self.error = None;
            self.rebuild_detail_grids(cx);
        }
    }

    /// Lists the chunks of `stage` (picked on the pipeline strip).
    fn select_detail_stage(&mut self, stage: sqlly_retrieval::TraceStage, cx: &mut Context<Self>) {
        if self.detail_stage == stage {
            return;
        }
        self.detail_stage = stage;
        let entry = self.library.as_ref().and_then(TraceLibrary::selected);
        self.stage_detail_grid =
            entry.and_then(|entry| render::stage_detail_grid(&entry.analysis, stage, cx));
        cx.notify();
    }

    fn set_redacted(&mut self, redacted: bool, cx: &mut Context<Self>) {
        if let Some(library) = self.library.as_mut() {
            library.redacted = redacted;
            self.list_grid = list_grid(library, cx);
        }
        cx.notify();
    }
}

/// The row a single-row cell selection lies in (`None` when the selection
/// is already rows, spans rows, or is empty).
fn whole_row(selection: &sqlly_datatable::Selection) -> Option<usize> {
    use sqlly_datatable::Selection;
    match selection {
        Selection::Cell(row, _) => Some(*row),
        Selection::CellRange(r1, _, r2, _) if r1 == r2 => Some(*r1),
        _ => None,
    }
}

/// The trace list with the selected trace's row highlighted, so the list
/// shows which trace the panes below describe (a rebuilt grid starts with
/// no selection).
fn list_grid(library: &TraceLibrary, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    let grid = render::trace_list_grid(library, cx)?;
    if let Some(index) = library.selected_index() {
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, _| {
            state.selection = sqlly_datatable::Selection::Row(index);
        });
    }
    Some(grid)
}

impl Render for TraceInspectorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_selection(cx);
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
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .gap(px(Theme::scaled(10.0)))
                    .p(px(Theme::scaled(12.0)))
                    .children(self.render_import_detail(cx))
                    .child(self.render_body(cx)),
            )
    }
}

impl Drop for TraceInspectorView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod whole_row_tests {
    use super::whole_row;
    use sqlly_datatable::Selection;

    #[test]
    fn a_clicked_cell_selects_its_trace_row() {
        assert_eq!(whole_row(&Selection::Cell(2, 4)), Some(2));
        assert_eq!(whole_row(&Selection::CellRange(1, 0, 1, 3)), Some(1));
        assert_eq!(whole_row(&Selection::CellRange(1, 0, 2, 3)), None);
        assert_eq!(whole_row(&Selection::Row(3)), None);
        assert_eq!(whole_row(&Selection::None), None);
    }
}
