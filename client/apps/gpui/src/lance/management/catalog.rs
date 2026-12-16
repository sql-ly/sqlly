//! The Tables tab: create a table from the schema editor and drop the open
//! table. Both go through the engine's catalog preview, an explicit one-time
//! approval and the head-guarded commit; a drop also needs the table name
//! typed back. Read-only profiles and historical checkouts never reach the
//! preview.

use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogIntent, CatalogPreview, CatalogReceipt};

use super::super::lab_backend::{NativeCatalogBackend, SharedCatalogBackend};
use super::catalog_model::{self, CatalogFormError, TableDraft};
use super::*;

/// Which catalog action the pending preview is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CatalogAction {
    Create,
    Drop,
}

pub(super) struct CatalogControls {
    pub name_input: Entity<InputState>,
    pub columns_input: Entity<TextareaState>,
    pub metadata_input: Entity<TextareaState>,
    pub drop_name_input: Entity<InputState>,
    pub name: String,
    pub columns: String,
    pub metadata: String,
    pub typed_drop_name: String,
    pub backend: Option<SharedCatalogBackend>,
    pub preview_operation: OperationState,
    pub commit_operation: OperationState,
    pub action: Option<CatalogAction>,
    pub preview: Option<CatalogPreview>,
    /// The parsed create form the preview was made from.
    pub draft: Option<TableDraft>,
    pub draft_grid: Option<Entity<SqllyDataTable>>,
    pub approved: bool,
    pub receipt: Option<(CatalogAction, CatalogReceipt)>,
    pub error: Option<ManagementError>,
    pub form_error: Option<CatalogFormError>,
    /// Inputs to clear on the next render, after a commit.
    pub reset_pending: bool,
}

impl CatalogControls {
    pub(super) fn operations_mut(&mut self) -> [&mut OperationState; 2] {
        [&mut self.preview_operation, &mut self.commit_operation]
    }

    fn busy(&self) -> bool {
        self.preview_operation.is_active() || self.commit_operation.is_active()
    }

    /// Any edit drops the pending preview and its approval.
    fn invalidate(&mut self) {
        if self.commit_operation.is_active() {
            return;
        }
        self.preview_operation.invalidate();
        self.preview = None;
        self.action = None;
        self.draft = None;
        self.draft_grid = None;
        self.approved = false;
        self.form_error = None;
        self.error = None;
    }
}

impl LanceManagementView {
    pub(super) fn catalog_controls(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (CatalogControls, Vec<Subscription>) {
        let input = |key: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(crate::localization::input_placeholder(window, cx, key))
            })
        };
        let textarea =
            |key: &'static str, rows: usize, window: &mut Window, cx: &mut Context<Self>| {
                cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .auto_grow(rows, 10)
                        .placeholder(crate::localization::input_placeholder(window, cx, key))
                })
            };
        let name_input = input("lance.catalog.table_name_placeholder", window, cx);
        let columns_input = textarea("lance.catalog.columns_placeholder", 4, window, cx);
        let metadata_input = textarea("lance.catalog.metadata_placeholder", 2, window, cx);
        let drop_name_input = input("lance.catalog.drop_name_placeholder", window, cx);
        let subscriptions = vec![
            cx.subscribe_in(
                &name_input,
                window,
                |this, input, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.catalog.name = input.read(cx).value().to_string();
                        this.invalidate_catalog_create(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &columns_input,
                window,
                |this, input, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.catalog.columns = input.read(cx).value().to_string();
                        this.invalidate_catalog_create(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &metadata_input,
                window,
                |this, input, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.catalog.metadata = input.read(cx).value().to_string();
                        this.invalidate_catalog_create(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &drop_name_input,
                window,
                |this, input, event: &InputEvent, _, cx| {
                    if this.syncing_inputs {
                        return;
                    }
                    if matches!(event, InputEvent::Change) {
                        let value = input.read(cx).value().to_string();
                        if this.catalog.typed_drop_name != value {
                            this.catalog.typed_drop_name = value;
                            this.catalog.form_error = None;
                            cx.notify();
                        }
                    }
                },
            ),
        ];
        (
            CatalogControls {
                name_input,
                columns_input,
                metadata_input,
                drop_name_input,
                name: String::new(),
                columns: String::new(),
                metadata: String::new(),
                typed_drop_name: String::new(),
                backend: None,
                preview_operation: OperationState::default(),
                commit_operation: OperationState::default(),
                action: None,
                preview: None,
                draft: None,
                draft_grid: None,
                approved: false,
                receipt: None,
                error: None,
                form_error: None,
                reset_pending: false,
            },
            subscriptions,
        )
    }

    /// Clears the inputs after a commit so the next action starts fresh.
    pub(super) fn sync_catalog_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.catalog.reset_pending) {
            return;
        }
        self.catalog.typed_drop_name.clear();
        self.syncing_inputs = true;
        self.catalog.drop_name_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.syncing_inputs = false;
    }

    fn invalidate_catalog_create(&mut self, cx: &mut Context<Self>) {
        if self.catalog.action == Some(CatalogAction::Create) || self.catalog.action.is_none() {
            self.catalog.invalidate();
        }
        cx.notify();
    }

    fn catalog_backend(&mut self) -> SharedCatalogBackend {
        let profile = self.profile.clone();
        self.catalog
            .backend
            .get_or_insert_with(|| Arc::new(NativeCatalogBackend::new(profile)))
            .clone()
    }

    /// The panel's write gates (profile, runtime, historical checkout, panel
    /// lock) apply to catalog actions exactly as to row changes.
    fn catalog_gate(&mut self, cx: &mut Context<Self>) -> bool {
        match self.review.preview_gate() {
            Ok(()) => true,
            Err(gate) => {
                self.validation = Some(PanelValidation::Gate(gate));
                cx.notify();
                false
            }
        }
    }

    pub(super) fn preview_create_table(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.catalog.busy() || !self.catalog_gate(cx) {
            return;
        }
        let draft = match catalog_model::table_draft(
            &self.catalog.name,
            &self.catalog.columns,
            &self.catalog.metadata,
        ) {
            Ok(draft) => draft,
            Err(error) => {
                self.catalog.invalidate();
                self.catalog.form_error = Some(error);
                cx.notify();
                return;
            }
        };
        self.catalog.invalidate();
        self.catalog.draft_grid = draft_grid(&draft, cx);
        self.catalog.draft = Some(draft.clone());
        self.start_catalog_preview(CatalogAction::Create, draft.intent(), cx);
    }

    pub(super) fn preview_drop_table(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.catalog.busy() || !self.catalog_gate(cx) {
            return;
        }
        self.catalog.invalidate();
        let intent = CatalogIntent::DropTable {
            table: self.table.clone(),
        };
        self.start_catalog_preview(CatalogAction::Drop, intent, cx);
    }

    fn start_catalog_preview(
        &mut self,
        action: CatalogAction,
        intent: CatalogIntent,
        cx: &mut Context<Self>,
    ) {
        let backend = self.catalog_backend();
        self.validation = None;
        self.catalog.receipt = None;
        self.catalog.action = Some(action);
        let expected = intent.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.catalog.preview_operation,
            move |cancellation| async move { backend.preview(intent, cancellation).await },
            move |this, generation, result: ManagementResult<CatalogPreview>, cx| {
                match result {
                    Ok(preview) => {
                        if !this.catalog.preview_operation.succeed(generation) {
                            return;
                        }
                        if preview.intent != expected || preview.operation_hash.trim().is_empty() {
                            this.catalog.error = Some(ManagementError::detected(
                                DetectedClass::InvalidApproval,
                                "lance.catalog.error_preview_mismatch",
                            ));
                        } else {
                            this.catalog.preview = Some(preview);
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        op_host::record_failure(
                            &mut this.catalog.error,
                            &mut this.catalog.preview_operation,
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

    pub(super) fn commit_catalog(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.catalog.busy() || !self.catalog_gate(cx) {
            return;
        }
        let (Some(preview), Some(action)) = (self.catalog.preview.clone(), self.catalog.action)
        else {
            return;
        };
        if !self.catalog.approved {
            self.catalog.form_error = None;
            self.validation = Some(PanelValidation::Commit(
                CommitRejection::OneTimeApprovalRequired,
            ));
            cx.notify();
            return;
        }
        if action == CatalogAction::Drop
            && let Err(error) =
                catalog_model::check_drop_name(&self.catalog.typed_drop_name, &self.table)
        {
            self.catalog.form_error = Some(error);
            cx.notify();
            return;
        }
        let backend = self.catalog_backend();
        let approval = ApprovedCatalogAction {
            preview_id: preview.preview_id,
            operation_hash: preview.operation_hash.clone(),
        };
        self.validation = None;
        self.catalog.error = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.catalog.commit_operation,
            move |cancellation| async move { backend.commit(approval, cancellation).await },
            move |this, generation, result: ManagementResult<CatalogReceipt>, cx| {
                match result {
                    Ok(receipt) => {
                        if !this.catalog.commit_operation.succeed(generation) {
                            return;
                        }
                        // The preview is single-use whatever the outcome.
                        this.catalog.preview = None;
                        this.catalog.approved = false;
                        this.catalog.reset_pending = true;
                        this.catalog.receipt = Some((action, receipt));
                        cx.emit(LanceManagementEvent::TablesChanged);
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        if !op_host::record_failure(
                            &mut this.catalog.error,
                            &mut this.catalog.commit_operation,
                            generation,
                            kind,
                            error,
                        ) {
                            return;
                        }
                        // The preview is single-use whatever the outcome.
                        this.catalog.preview = None;
                        this.catalog.approved = false;
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn set_catalog_approved(&mut self, approved: bool, cx: &mut Context<Self>) {
        if !self.catalog.commit_operation.is_active() {
            self.catalog.approved = approved;
            self.validation = None;
            cx.notify();
        }
    }
}

pub(super) fn draft_grid(draft: &TableDraft, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        text_column(
            &crate::localization::text("lance.import.column_name_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.import.column_type_column"),
            "Utf8",
        ),
        ResultColumn {
            name: crate::localization::text("lance.import.column_nullable_column"),
            data_type: "Boolean".into(),
            nullable: false,
        },
        text_column(
            &crate::localization::text("lance.catalog.column_metadata_column"),
            "Utf8",
        ),
    ];
    let rows = draft
        .columns
        .iter()
        .map(|column| {
            vec![
                CellValue::String(column.name.clone()),
                CellValue::String(catalog_model::type_label(&column.data_type)),
                CellValue::Bool(column.nullable),
                CellValue::String(
                    column
                        .metadata
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .collect::<Vec<_>>()
                        .join("; "),
                ),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn catalog_form_error_text(error: &CatalogFormError) -> String {
    use crate::localization::{format, text};
    match error {
        CatalogFormError::TableNameRequired => text("lance.catalog.error_name_required"),
        CatalogFormError::TableNameInvalid => text("lance.catalog.error_name_invalid"),
        CatalogFormError::ColumnNameInvalid { line } => format(
            "lance.catalog.error_column_name",
            &[("line", &line.to_string())],
        ),
        CatalogFormError::DuplicateColumn { column } => format(
            "lance.catalog.error_duplicate_column",
            &[("column", column)],
        ),
        CatalogFormError::UnknownType { line, type_name } => format(
            "lance.catalog.error_unknown_type",
            &[("line", &line.to_string()), ("type_name", type_name)],
        ),
        CatalogFormError::VectorDimensionsInvalid { line } => format(
            "lance.catalog.error_vector_dimensions",
            &[("line", &line.to_string())],
        ),
        CatalogFormError::UnknownWord { line, word } => format(
            "lance.catalog.error_unknown_word",
            &[("line", &line.to_string()), ("word", word)],
        ),
        CatalogFormError::MetadataInvalid { line } => format(
            "lance.catalog.error_metadata_invalid",
            &[("line", &line.to_string())],
        ),
        CatalogFormError::MetadataReserved { key } => {
            format("lance.catalog.error_metadata_reserved", &[("key", key)])
        }
        CatalogFormError::DuplicateMetadata { key } => {
            format("lance.catalog.error_metadata_duplicate", &[("key", key)])
        }
        CatalogFormError::TooManyColumns => text("lance.catalog.error_too_many_columns"),
        CatalogFormError::TooManyMetadataEntries => text("lance.catalog.error_too_many_metadata"),
        CatalogFormError::DropNameRequired => text("lance.catalog.error_drop_name_required"),
        CatalogFormError::DropNameMismatch => text("lance.catalog.error_drop_name_mismatch"),
    }
}
