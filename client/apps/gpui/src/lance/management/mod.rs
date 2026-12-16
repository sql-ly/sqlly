use std::cell::RefCell;
use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::scroll::ScrollableElement;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::CancellationToken;
use sqlly_lance::RecordBatch;
use sqlly_lance::mutation::{CommitReceipt, MutationIntent, MutationPreview};

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid};

use super::management_backend::{
    ColumnMapping, DetectedClass, ExportFormat, ExportReceipt, ExportRequest, ImportFormat,
    ImportPreparationOptions, ImportReview, ImportReviewRequest, LanceMutationBackend,
    LanceTransferBackend, ManagementError, ManagementResult, MappingStatus,
    NativeLanceMutationBackend, OperationConfirmation, PreparedImport, ReviewedColumnMapping,
    SharedMutationBackend, SharedTransferBackend, TransferProgressCell,
};
use super::management_model::{
    CommitRejection, MutationFormError, MutationFormKind, MutationFormModel, PreviewGate,
    PreviewTicket, ReviewGuard, ReviewReceipt, ReviewStatus, WritePermission, count_confirms,
};
use super::op_host;
use super::view_model::{LanceErrorKind, OperationPhase, OperationState};
use super::view_support::{
    beside_inputs, danger_style, empty_text, error_text, field, grid_pane, note, note_text,
    section_label, status_slot, sub_tab_bar, tab_bar_status, text_column, warning_text,
};

#[cfg(test)]
mod announce_tests;
mod catalog;
pub(super) mod catalog_model;
mod evolution;
pub(super) mod evolution_model;
mod grids;
mod io;
mod mutation;
mod placeholder_model;
pub(crate) mod query_source;
mod render;
mod render_catalog;
mod render_mutation;
mod render_transfer;
mod text;
pub(crate) use text::commit_succeeded_text;
mod transfer;
pub mod transfer_model;
mod transfer_sources;
use catalog::CatalogControls;
use evolution::{EvolutionControls, mutation_kind_labels};
use grids::*;
pub(crate) use grids::{batches_grid, metadata_grid};
use text::*;
pub(crate) use text::{lance_error_kind, management_error_message, review_status_text};
use transfer_sources::TransferSourceControls;

const MUTATION_SAMPLE_LIMIT: usize = 20;
const IMPORT_REJECT_LIMIT: usize = 100;

/// Initial mode of [`LanceManagementView`]: `Full` shows every management tab,
/// `ExportOnly` hosts Browse → Export without loading row-mutation hints, and
/// `CreateOnly` hosts the "New Lance table" create form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagementMode {
    Full,
    ExportOnly,
    CreateOnly,
}

#[derive(Debug, Clone)]
pub enum LanceManagementEvent {
    WriteOptInRequested,
    TimeMachineRequested,
    Committed(CommitReceipt),
    Exported(ExportReceipt),
    /// An import created or published a table on this connection.
    TablesChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagementSection {
    Mutation,
    Import,
    Export,
    /// Conversion, media folder and chunked imports, and code export.
    Interop,
    /// Create and drop tables.
    Catalog,
}

impl ManagementSection {
    /// The sub-tabs of Management. Export is a read, so it is not one of
    /// them: it opens on its own under Browse (see
    /// [`LanceManagementView::set_export_only`]).
    const TABS: [Self; 4] = [Self::Mutation, Self::Import, Self::Interop, Self::Catalog];

    /// The section's sub-tab, or `None` for Export.
    fn index(self) -> Option<usize> {
        Self::TABS.iter().position(|section| *section == self)
    }

    fn at(index: usize) -> Option<Self> {
        Self::TABS.get(index).copied()
    }

    fn tab_key(self) -> &'static str {
        match self {
            Self::Mutation => "lance.management.mutation_tab",
            Self::Import => "lance.management.import_tab",
            Self::Export => "lance.management.export_tab",
            Self::Interop => "lance.management.interop_tab",
            Self::Catalog => "lance.management.catalog_tab",
        }
    }

    fn adjacent(self, forward: bool) -> Self {
        let count = Self::TABS.len();
        let index = match (self.index(), forward) {
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
            (None, _) => 0,
        };
        Self::at(index).expect("management section is in range")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PanelValidation {
    Form(MutationFormError),
    Gate(PreviewGate),
    Commit(CommitRejection),
    ImportSourceRequired,
    ImportReviewRequired,
    ImportMappingBlocked,
    ImportLossyAcknowledgmentRequired,
    ImportRejectAcknowledgmentRequired,
    ImportEmpty,
    ExportDestinationRequired,
    ExportScope(transfer_model::ExportScopeError),
    ImportQueryConnectionRequired,
    ImportQueryRequired,
    MappingSourceRequired { line: usize },
    MappingTargetRequired { line: usize },
    MappingDuplicateTarget { target: String },
}

pub struct LanceManagementView {
    profile: ConnectionProfile,
    table: String,
    checkout_version: Option<u64>,
    mutation_backend: SharedMutationBackend,
    transfer_backend: SharedTransferBackend,
    section: ManagementSection,
    form: MutationFormModel,
    review: ReviewGuard,
    mutation_preview: Option<MutationPreview>,
    before_grid: Option<Entity<SqllyDataTable>>,
    after_grid: Option<Entity<SqllyDataTable>>,
    receipt: Option<CommitReceipt>,
    mutation_error: Option<ManagementError>,
    validation: Option<PanelValidation>,
    preview_operation: OperationState,
    commit_operation: OperationState,
    predicate_input: Entity<TextareaState>,
    expected_count_input: Entity<InputState>,
    assignments_input: Entity<TextareaState>,
    confirmation_input: Entity<InputState>,
    confirmation_reset_pending: bool,
    kind_select: Entity<SelectState<Vec<String>>>,
    kind_select_dirty: bool,
    syncing_kind: bool,
    /// Guards programmatic `set_value` / `set_selected_index` calls in `render`
    /// against triggering re-entrant `Change` / `Confirm` invalidations.
    syncing_inputs: bool,
    import_source: String,
    import_mapping: String,
    import_format: ImportFormat,
    import_review: Option<ImportReview>,
    prepared_import: Option<PreparedImport>,
    import_source_grid: Option<Entity<SqllyDataTable>>,
    import_target_grid: Option<Entity<SqllyDataTable>>,
    import_mapping_grid: Option<Entity<SqllyDataTable>>,
    import_reject_grid: Option<Entity<SqllyDataTable>>,
    import_error: Option<ManagementError>,
    import_progress: TransferProgressCell,
    accept_lossy_csv: bool,
    accept_rejects: bool,
    import_source_input: Entity<InputState>,
    import_mapping_input: Entity<TextareaState>,
    import_format_select: Entity<SelectState<Vec<String>>>,
    import_operation: OperationState,
    prepare_operation: OperationState,
    pending_import_path: Option<PathBuf>,
    export_destination: String,
    export_format: ExportFormat,
    /// Export keeps search score columns; on by default like the backend.
    export_include_scores: bool,
    export_receipt: Option<ExportReceipt>,
    export_error: Option<ManagementError>,
    export_progress: TransferProgressCell,
    transfer_ticking: bool,
    /// Speaks each commit and export outcome once for screen readers.
    announcer: crate::announce::StatusAnnouncer,
    export_destination_input: Entity<InputState>,
    export_format_select: Entity<SelectState<Vec<String>>>,
    export_operation: OperationState,
    pending_export_path: Option<PathBuf>,
    /// The open import-source or export-destination dialog; a newer dialog
    /// replaces it and shutdown drops it.
    path_prompt: Option<Task<()>>,
    /// Schema change, merge and rename-check state for the Change rows tab.
    evolution: EvolutionControls,
    /// The Convert and import tab, created the first time it is shown.
    io_view: Option<Entity<io::LanceIoView>>,
    /// Create- and drop-table state for the Tables tab.
    catalog: CatalogControls,
    /// Export row scopes and the query import source.
    sources: TransferSourceControls,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    /// Only the Tables create form, for a "New Lance table" tab.
    create_only: bool,
    /// Shows only the Export section, with no write lock: export reads.
    export_only: bool,
    /// Change rows hints built from the table's columns, once loaded.
    examples: SharedExamples,
    /// The hints arrived and the inputs still show the generic text.
    examples_pending: bool,
    _subscriptions: Vec<Subscription>,
}

type SharedExamples = Rc<RefCell<Option<placeholder_model::MutationExamples>>>;

fn predicate_placeholder(examples: Option<&placeholder_model::MutationExamples>) -> String {
    match examples {
        Some(examples) => crate::localization::format(
            "lance.management.predicate_example_placeholder",
            &[("example", examples.predicate.as_str())],
        ),
        None => crate::localization::text("lance.management.predicate_placeholder"),
    }
}

fn assignments_placeholder(examples: Option<&placeholder_model::MutationExamples>) -> String {
    match examples.and_then(|examples| examples.assignment.as_deref()) {
        Some(example) => crate::localization::format(
            "lance.management.assignments_example_placeholder",
            &[("example", example)],
        ),
        None => crate::localization::text("lance.management.assignments_placeholder"),
    }
}

impl EventEmitter<LanceManagementEvent> for LanceManagementView {}

impl Focusable for LanceManagementView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LanceManagementView {
    pub fn new(
        profile: ConnectionProfile,
        table: String,
        checkout_version: Option<u64>,
        transfer_backend: Arc<dyn LanceTransferBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_mode(
            profile,
            table,
            checkout_version,
            transfer_backend,
            ManagementMode::Full,
            window,
            cx,
        )
    }

    pub fn new_with_mode(
        profile: ConnectionProfile,
        table: String,
        checkout_version: Option<u64>,
        transfer_backend: Arc<dyn LanceTransferBackend>,
        mode: ManagementMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mutation_backend = Arc::new(NativeLanceMutationBackend::new(profile.clone()));
        Self::with_backends_mode(
            profile,
            table,
            checkout_version,
            mutation_backend,
            transfer_backend,
            mode,
            window,
            cx,
        )
    }

    pub fn with_backends(
        profile: ConnectionProfile,
        table: String,
        checkout_version: Option<u64>,
        mutation_backend: Arc<dyn LanceMutationBackend>,
        transfer_backend: Arc<dyn LanceTransferBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_backends_mode(
            profile,
            table,
            checkout_version,
            mutation_backend,
            transfer_backend,
            ManagementMode::Full,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_backends_mode(
        profile: ConnectionProfile,
        table: String,
        checkout_version: Option<u64>,
        mutation_backend: Arc<dyn LanceMutationBackend>,
        transfer_backend: Arc<dyn LanceTransferBackend>,
        mode: ManagementMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let examples: SharedExamples = Rc::new(RefCell::new(None));
        let predicate_input = cx.new(|cx| {
            let examples = examples.clone();
            TextareaState::new(window, cx).auto_grow(2, 5).placeholder(
                crate::localization::input_placeholder_with(window, cx, move || {
                    predicate_placeholder(examples.borrow().as_ref())
                }),
            )
        });
        let expected_count_input = cx.new(|cx| InputState::new(window, cx).default_value("1"));
        let assignments_input = cx.new(|cx| {
            let examples = examples.clone();
            TextareaState::new(window, cx).auto_grow(2, 6).placeholder(
                crate::localization::input_placeholder_with(window, cx, move || {
                    assignments_placeholder(examples.borrow().as_ref())
                }),
            )
        });
        let confirmation_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.management.confirmation_hash_placeholder",
            ))
        });
        let kind_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, mutation_kind_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let import_source_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.import.source_placeholder",
            ))
        });
        let import_mapping_input = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(2, 5).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.import.mapping_placeholder",
                ),
            )
        });
        let import_format_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    "CSV".to_string(),
                    "JSON Lines".to_string(),
                    "Parquet".to_string(),
                    "Arrow IPC".to_string(),
                ],
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let export_destination_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.export.destination_placeholder",
            ))
        });
        let export_format_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    "CSV".to_string(),
                    "JSON Lines".to_string(),
                    "Parquet".to_string(),
                    "Arrow IPC".to_string(),
                ],
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let permission = WritePermission::from_profile(&profile, checkout_version);
        let (evolution, mut subscriptions) = Self::evolution_controls(window, cx);
        let (catalog, catalog_subscriptions) = Self::catalog_controls(window, cx);
        subscriptions.extend(catalog_subscriptions);
        let (sources, source_subscriptions) = Self::transfer_source_controls(&table, window, cx);
        subscriptions.extend(source_subscriptions);
        subscriptions.push(cx.subscribe_in(
            &predicate_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                if matches!(event, InputEvent::Change) && !this.commit_operation.is_active() {
                    let value = input.read(cx).value().to_string();
                    if this.form.predicate != value {
                        this.form.predicate = value;
                        this.invalidate_mutation(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &expected_count_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                if matches!(event, InputEvent::Change) && !this.commit_operation.is_active() {
                    let value = input.read(cx).value().to_string();
                    if this.form.expected_count != value {
                        this.form.expected_count = value;
                        this.invalidate_mutation(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &assignments_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                if matches!(event, InputEvent::Change) && !this.commit_operation.is_active() {
                    let value = input.read(cx).value().to_string();
                    if this.form.assignments != value {
                        this.form.assignments = value;
                        this.invalidate_mutation(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &confirmation_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                if matches!(event, InputEvent::Change) && !this.commit_operation.is_active() {
                    let value = input.read(cx).value().to_string();
                    // The number of rows the preview changes confirms it;
                    // the reviewed hash stays the bound one-time approval.
                    this.review.confirm_typed(&value, |typed, review| {
                        count_confirms(typed, review.affected_rows)
                    });
                    this.validation = None;
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &kind_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_kind || this.syncing_inputs || this.commit_operation.is_active() {
                    return;
                }
                let Some(kind) = select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| MutationFormKind::at(index.row))
                else {
                    return;
                };
                if this.form.kind != kind {
                    this.form.kind = kind;
                    this.invalidate_mutation(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &import_source_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    if this.import_source != value {
                        this.import_source = value;
                        this.invalidate_import(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &import_mapping_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    if this.import_mapping != value {
                        this.import_mapping = value;
                        this.invalidate_import(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &import_format_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_inputs {
                    return;
                }
                let format = match select.read(cx).selected_index(cx).map(|index| index.row) {
                    Some(0) => ImportFormat::Csv,
                    Some(1) => ImportFormat::Json,
                    Some(2) => ImportFormat::Parquet,
                    Some(3) => ImportFormat::ArrowIpc,
                    _ => return,
                };
                if this.import_format != format {
                    this.import_format = format;
                    this.invalidate_import(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &export_destination_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if this.syncing_inputs {
                    return;
                }
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    if this.export_destination != value {
                        this.export_destination = value;
                        this.export_receipt = None;
                        this.export_error = None;
                        cx.notify();
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &export_format_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_inputs {
                    return;
                }
                let format = match select.read(cx).selected_index(cx).map(|index| index.row) {
                    Some(0) => ExportFormat::Csv,
                    Some(1) => ExportFormat::Json,
                    Some(2) => ExportFormat::Parquet,
                    Some(3) => ExportFormat::ArrowIpc,
                    _ => return,
                };
                if this.export_format != format {
                    this.export_format = format;
                    this.export_receipt = None;
                    this.export_error = None;
                    cx.notify();
                }
            },
        ));
        let (section, create_only, export_only) = match mode {
            ManagementMode::Full => (ManagementSection::Mutation, false, false),
            ManagementMode::ExportOnly => (ManagementSection::Export, false, true),
            ManagementMode::CreateOnly => (ManagementSection::Catalog, true, false),
        };
        let mut this = Self {
            profile,
            table,
            checkout_version,
            mutation_backend,
            transfer_backend,
            section,
            form: MutationFormModel::default(),
            review: ReviewGuard::new(permission),
            mutation_preview: None,
            before_grid: None,
            after_grid: None,
            receipt: None,
            mutation_error: None,
            validation: None,
            preview_operation: OperationState::default(),
            commit_operation: OperationState::default(),
            predicate_input,
            expected_count_input,
            assignments_input,
            confirmation_input,
            confirmation_reset_pending: false,
            kind_select,
            kind_select_dirty: false,
            syncing_kind: false,
            syncing_inputs: false,
            import_source: String::new(),
            import_mapping: String::new(),
            import_format: ImportFormat::Csv,
            import_review: None,
            prepared_import: None,
            import_source_grid: None,
            import_target_grid: None,
            import_mapping_grid: None,
            import_reject_grid: None,
            import_error: None,
            import_progress: TransferProgressCell::default(),
            accept_lossy_csv: false,
            accept_rejects: false,
            import_source_input,
            import_mapping_input,
            import_format_select,
            import_operation: OperationState::default(),
            prepare_operation: OperationState::default(),
            pending_import_path: None,
            export_destination: String::new(),
            export_format: ExportFormat::Csv,
            export_include_scores: true,
            export_receipt: None,
            export_error: None,
            export_progress: TransferProgressCell::default(),
            transfer_ticking: false,
            announcer: Default::default(),
            export_destination_input,
            export_format_select,
            export_operation: OperationState::default(),
            pending_export_path: None,
            path_prompt: None,
            evolution,
            io_view: None,
            catalog,
            sources,
            focus_handle: cx.focus_handle(),
            focus_pending: true,
            closed: false,
            create_only,
            export_only,
            examples,
            examples_pending: false,
            _subscriptions: subscriptions,
        };
        let localization_sub =
            op_host::observe_localization_changed(window, cx, |this: &mut Self, _window, cx| {
                this.relocalize_grids(cx);
            });
        this._subscriptions.push(localization_sub);
        if mode == ManagementMode::Full {
            this.load_mutation_examples(cx);
        }
        this
    }

    fn relocalize_grids(&mut self, cx: &mut Context<Self>) {
        if let Some(review) = &self.import_review {
            self.import_source_grid = grids::schema_grid(&review.source_schema, cx);
            self.import_target_grid = grids::schema_grid(&review.target_schema, cx);
            self.import_mapping_grid = grids::import_mapping_grid(review, cx);
            self.import_reject_grid = grids::import_reject_grid(review, cx);
        }
        if let Some(draft) = &self.catalog.draft {
            self.catalog.draft_grid = catalog::draft_grid(draft, cx);
        }
        cx.notify();
    }

    /// Reads the table's columns once so the Change rows hints name real
    /// columns. A failure keeps the generic hints; it is not an error.
    fn load_mutation_examples(&mut self, cx: &mut Context<Self>) {
        let backend = self.transfer_backend.clone();
        let table = self.table.clone();
        let version = self.checkout_version;
        op_host::spawn_blocking(
            cx,
            async move {
                backend
                    .table_columns(&table, version, CancellationToken::new())
                    .await
            },
            |this, result, cx| {
                let Ok(columns) = result else {
                    return;
                };
                let Some(examples) = placeholder_model::mutation_examples(&columns) else {
                    return;
                };
                *this.examples.borrow_mut() = Some(examples);
                this.examples_pending = true;
                cx.notify();
            },
        );
    }

    /// Shows only the Tables create form: no section tabs, no drop.
    pub fn set_create_only(&mut self, cx: &mut Context<Self>) {
        self.create_only = true;
        self.set_section(ManagementSection::Catalog, cx);
    }

    /// Shows only Export: no section tabs and no write lock, since an
    /// export only reads the table. Browse → Export hosts the panel this way.
    /// Whether this view is the Browse → Export panel.
    pub fn is_export_only(&self) -> bool {
        self.export_only
    }

    pub fn set_export_only(&mut self, cx: &mut Context<Self>) {
        self.export_only = true;
        self.set_section(ManagementSection::Export, cx);
    }

    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    pub fn table(&self) -> &str {
        &self.table
    }

    pub fn observe_head(&mut self, actual_head_version: u64, cx: &mut Context<Self>) {
        self.review.observe_head(actual_head_version);
        cx.notify();
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = match self.section {
            ManagementSection::Mutation => {
                self.preview_operation.cancel()
                    | self.commit_operation.cancel()
                    | self.evolution.rename_operation.cancel()
            }
            ManagementSection::Import => {
                self.import_operation.cancel() | self.prepare_operation.cancel()
            }
            ManagementSection::Export => self.export_operation.cancel(),
            ManagementSection::Interop => self
                .io_view
                .clone()
                .is_some_and(|view| view.update(cx, |view, cx| view.cancel_active_operation(cx))),
            ManagementSection::Catalog => op_host::cancel_all(&mut self.catalog.operations_mut()),
        };
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.path_prompt = None;
        self.transfer_backend.clear_pending_plans();
        // Dropping the last handle shuts the child panel down.
        self.io_view = None;
        for operation in self.operations_mut() {
            operation.close();
        }
        self.evolution.rename_operation.close();
        op_host::close_all(&mut self.catalog.operations_mut());
    }

    fn operations_mut(&mut self) -> [&mut OperationState; 5] {
        [
            &mut self.preview_operation,
            &mut self.commit_operation,
            &mut self.import_operation,
            &mut self.prepare_operation,
            &mut self.export_operation,
        ]
    }

    fn transfer_progress_snapshot(
        &self,
    ) -> [Option<(sqlly_lance::transfer::TransferPhase, u64, u64)>; 2] {
        let read = |cell: &TransferProgressCell| {
            cell.lock()
                .ok()
                .and_then(|slot| *slot)
                .map(|p| (p.phase, p.rows, p.bytes))
        };
        [read(&self.import_progress), read(&self.export_progress)]
    }

    pub(super) fn ensure_transfer_ticker(&mut self, cx: &mut Context<Self>) {
        if self.transfer_ticking || self.closed {
            return;
        }
        self.transfer_ticking = true;
        let mut last = self.transfer_progress_snapshot();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let active = !this.closed
                            && (this.import_operation.is_active()
                                || this.export_operation.is_active());
                        if active {
                            let current = this.transfer_progress_snapshot();
                            if current != last {
                                last = current;
                                cx.notify();
                            }
                        } else {
                            this.transfer_ticking = false;
                        }
                        active
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn set_section(&mut self, section: ManagementSection, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            self.validation = None;
            if section == ManagementSection::Import {
                self.sources.profiles_dirty = true;
            }
            cx.notify();
        }
    }

    fn spawn_backend<B, T, F, Fut, A>(
        backend: Arc<B>,
        generation: u64,
        cancellation: CancellationToken,
        operation: F,
        apply: A,
        cx: &mut Context<Self>,
    ) where
        B: Send + Sync + 'static + ?Sized,
        T: Send + 'static,
        F: FnOnce(Arc<B>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ManagementResult<T>> + Send + 'static,
        A: FnOnce(&mut Self, &mut Context<Self>, u64, ManagementResult<T>) + 'static,
    {
        op_host::spawn_blocking(
            cx,
            async move { operation(backend, cancellation).await },
            move |this, result, cx| apply(this, cx, generation, result),
        );
    }
}

impl LanceManagementView {
    /// Shows inner tab `index` of the tab row (palette jump or ⌘⌥digit);
    /// `false` when the row has no such tab.
    pub fn show_tab(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(section) = ManagementSection::at(index) else {
            return false;
        };
        self.set_section(section, cx);
        cx.notify();
        true
    }

    /// The selected inner tab (past the end when none is).
    pub fn selected_tab(&self) -> usize {
        self.section
            .index()
            .unwrap_or(ManagementSection::TABS.len())
    }

    /// How many tabs the inner tab row shows.
    pub fn tab_count() -> usize {
        ManagementSection::TABS.len()
    }
}

impl Render for LanceManagementView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        self.announce_outcomes();
        let body = match self.section {
            ManagementSection::Mutation => self.render_mutation(cx),
            ManagementSection::Import => self.render_import(cx),
            ManagementSection::Export => self.render_export(cx),
            ManagementSection::Interop => self.render_interop(window, cx),
            ManagementSection::Catalog => self.render_catalog(cx),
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
                if !keystroke.modifiers.alt
                    || !keystroke.modifiers.shift
                    || keystroke.modifiers.control
                    || keystroke.modifiers.platform
                {
                    return;
                }
                let forward = match keystroke.key.as_str() {
                    "right" => true,
                    "left" => false,
                    _ => return,
                };
                if this.create_only || this.export_only {
                    return;
                }
                let section = this.section.adjacent(forward);
                this.set_section(section, cx);
                cx.stop_propagation();
            }))
            .child({
                let tabs = (!self.create_only && !self.export_only).then(|| self.render_tabs(cx));
                self.render_header(tabs, cx)
            })
            // With sub-tabs (or as Export) the message sits at the right end of
            // the bar or header instead.
            .when(self.create_only, |panel| {
                panel.child(status_slot(self.render_validation()))
            })
            .child(body)
    }
}

impl Drop for LanceManagementView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn parse_column_mapping(input: &str) -> Result<Vec<ColumnMapping>, PanelValidation> {
    let mut mappings = Vec::new();
    let mut targets = BTreeSet::new();
    for (index, line) in input.lines().enumerate() {
        let line_number = index + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (source, target) = match line.split_once('=') {
            Some((source, target)) => (source.trim(), target.trim()),
            None => return Err(PanelValidation::MappingTargetRequired { line: line_number }),
        };
        if source.is_empty() {
            return Err(PanelValidation::MappingSourceRequired { line: line_number });
        }
        if target.is_empty() {
            return Err(PanelValidation::MappingTargetRequired { line: line_number });
        }
        if !targets.insert(target.to_ascii_lowercase()) {
            return Err(PanelValidation::MappingDuplicateTarget {
                target: target.to_string(),
            });
        }
        mappings.push(ColumnMapping {
            source: source.to_string(),
            target: target.to_string(),
        });
    }
    Ok(mappings)
}
