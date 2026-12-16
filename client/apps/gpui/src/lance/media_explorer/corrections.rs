//! Label correction in the review queue and the reusable filter export.
//! Corrections are never written directly: the selected ids become an update
//! intent that is previewed (old → new label per record), confirmed by typing
//! the number of rows it changes (the preview's operation hash stays bound
//! inside the review) and committed once through the shared mutation
//! backend. Cloud profiles, read-only profiles and pinned versions cannot
//! write, and the panel says why.

use sqlly_lance::mutation::{CommitReceipt, MutationIntent, MutationPreview};
use sqlly_services::media_lab::{label_changes, label_update_intent};

use super::label_model::{
    CorrectionIssue, FilterExportIssue, LabelPreviewRow, LabelSelection, correction_request,
    preview_rows, reusable_filter, writable_label_columns, write_block,
};
use super::*;
use crate::lance::management_backend::{
    NativeLanceMutationBackend, OperationConfirmation, SharedMutationBackend,
};
use crate::lance::management_model::{
    CommitRejection, PreviewTicket, ReviewGuard, ReviewReceipt, ReviewStatus, WritePermission,
    count_confirms,
};

/// Preview sample rows. The mutation engine caps samples well below the selection
/// limit, so a large selection previews the first rows and flags the rest as truncated.
pub(super) const LABEL_SAMPLE_LIMIT: usize = sqlly_lance::mutation::MAX_MUTATION_SAMPLE_LIMIT;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LabelIssue {
    Correction(CorrectionIssue),
    Commit(CommitRejection),
    Export(FilterExportIssue),
}

/// Everything label correction and filter export add to the panel.
/// What the Media Explorer tells its table tab.
#[derive(Debug, Clone)]
pub enum MediaExplorerEvent {
    /// A label correction committed: the table's head moved.
    Committed(CommitReceipt),
}

impl gpui::EventEmitter<MediaExplorerEvent> for MediaExplorerView {}

pub(super) struct LabelCorrections {
    pub backend: SharedMutationBackend,
    pub cloud: bool,
    pub guard: ReviewGuard,
    pub selection: LabelSelection,
    pub label_column: Option<String>,
    pub new_label: String,
    pub label_column_select: Entity<SelectState<Vec<String>>>,
    pub new_label_input: Entity<InputState>,
    pub confirmation_input: Entity<InputState>,
    pub ticket: Option<PreviewTicket>,
    pub preview: Option<MutationPreview>,
    pub preview_rows: Vec<LabelPreviewRow>,
    pub preview_grid: Option<Entity<SqllyDataTable>>,
    pub receipt: Option<CommitReceipt>,
    pub error: Option<ManagementError>,
    pub issue: Option<LabelIssue>,
    pub preview_operation: OperationState,
    pub commit_operation: OperationState,
    pub filter_export_operation: OperationState,
    pub filter_export_path: Option<String>,
    pub filter_export_error: Option<ManagementError>,
    pub selection_note: Option<&'static str>,
    pub confirmation_reset_pending: bool,
}

impl LabelCorrections {
    pub(super) fn new(
        profile: &ConnectionProfile,
        version: Option<u64>,
        window: &mut Window,
        cx: &mut Context<MediaExplorerView>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Self {
        let label_column_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let new_label_input = text_input(
            cx,
            window,
            "",
            Some("lance.media.labels.new_label_placeholder"),
        );
        let confirmation_input = text_input(
            cx,
            window,
            "",
            Some("lance.media.labels.confirmation_placeholder"),
        );
        subscriptions.push(select_subscription(
            &label_column_select,
            window,
            cx,
            |this, index, cx| {
                let columns = this.correction_label_columns();
                let Some(column) = columns.get(index).cloned() else {
                    return;
                };
                if this.labels.label_column.as_deref() != Some(column.as_str()) {
                    this.labels.label_column = Some(column);
                    this.invalidate_label_preview(cx);
                }
            },
        ));
        subscriptions.push(change_subscription(
            &new_label_input,
            window,
            cx,
            |this, value, cx| {
                if this.labels.new_label != value {
                    this.labels.new_label = value.to_owned();
                    this.invalidate_label_preview(cx);
                }
            },
        ));
        subscriptions.push(change_subscription(
            &confirmation_input,
            window,
            cx,
            |this, value, _cx| {
                // The number of rows the preview changes confirms it; the
                // reviewed hash stays the bound one-time approval.
                this.labels.guard.confirm_typed(value, |typed, review| {
                    count_confirms(typed, review.affected_rows)
                });
                this.labels.issue = None;
            },
        ));
        Self {
            backend: Arc::new(NativeLanceMutationBackend::new(profile.clone())),
            cloud: profile.is_lance_remote(),
            guard: ReviewGuard::new(WritePermission::from_profile(profile, version)),
            selection: LabelSelection::default(),
            label_column: None,
            new_label: String::new(),
            label_column_select,
            new_label_input,
            confirmation_input,
            ticket: None,
            preview: None,
            preview_rows: Vec::new(),
            preview_grid: None,
            receipt: None,
            error: None,
            issue: None,
            preview_operation: OperationState::default(),
            commit_operation: OperationState::default(),
            filter_export_operation: OperationState::default(),
            filter_export_path: None,
            filter_export_error: None,
            selection_note: None,
            confirmation_reset_pending: false,
        }
    }
}

impl MediaExplorerView {
    pub(super) fn correction_label_columns(&self) -> Vec<String> {
        self.schema
            .as_ref()
            .map(|schema| writable_label_columns(schema, &self.form))
            .unwrap_or_default()
    }

    /// The label column the correction writes: the user's pick when it is
    /// still writable, else the form's label column.
    pub(super) fn effective_label_column(&self) -> Option<String> {
        let columns = self.correction_label_columns();
        self.labels
            .label_column
            .clone()
            .or_else(|| self.form.label_column.clone())
            .filter(|column| columns.contains(column))
    }

    pub(super) fn sync_label_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let columns = self.correction_label_columns();
        let selected = self.effective_label_column();
        let index = selected
            .as_deref()
            .and_then(|column| columns.iter().position(|candidate| candidate == column));
        sync_select(&self.labels.label_column_select, columns, index, window, cx);
    }

    /// Clears the typed confirmation after a new preview, commit or reset.
    pub(super) fn reset_label_confirmation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.labels.confirmation_reset_pending {
            self.labels.confirmation_reset_pending = false;
            self.labels
                .confirmation_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// The review-queue ids under the grid's current selection (any cells of
    /// a row select that row's item).
    pub(super) fn selected_review_ids(&self, cx: &App) -> Vec<String> {
        let (Some(grid), Some(gallery)) = (self.review_grid.as_ref(), self.gallery.as_ref()) else {
            return Vec::new();
        };
        let rows = review_rows(gallery, self.similarity.as_ref());
        let state = grid.read(cx).state.read(cx);
        let mut display_rows: Vec<usize> = state
            .selected_cells()
            .into_iter()
            .map(|(row, _)| row)
            .collect();
        display_rows.dedup();
        display_rows
            .into_iter()
            .filter_map(|display| state.resident_row_for_display(display))
            .filter_map(|row| rows.get(row).map(|row| row.id.clone()))
            .collect()
    }

    pub(super) fn add_selected_to_correction(&mut self, cx: &mut Context<Self>) {
        let ids = self.selected_review_ids(cx);
        if ids.is_empty() {
            self.labels.selection_note = Some("lance.media.labels.select_rows_first");
        } else {
            self.labels.selection_note = None;
            if self.labels.selection.add(ids.iter().map(String::as_str)) > 0 {
                self.invalidate_label_preview(cx);
            }
        }
        cx.notify();
    }

    pub(super) fn clear_correction_selection(&mut self, cx: &mut Context<Self>) {
        self.labels.selection.clear();
        self.labels.selection_note = None;
        self.invalidate_label_preview(cx);
    }

    pub(super) fn set_label_writes_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.labels
            .guard
            .set_panel_write_enabled(enabled && !self.labels.cloud);
        self.invalidate_label_preview(cx);
    }

    /// Forgets the reviewed preview: any change to the selection, column,
    /// value or permission needs a new preview before a write.
    pub(super) fn invalidate_label_preview(&mut self, cx: &mut Context<Self>) {
        self.reset_label_preview();
        cx.notify();
    }

    /// [`Self::invalidate_label_preview`] without a context, for gallery
    /// invalidation. A running commit keeps its preview until it settles.
    pub(super) fn reset_label_preview(&mut self) {
        if self.labels.commit_operation.is_active() {
            return;
        }
        self.labels.preview_operation.invalidate();
        self.labels.guard.invalidate();
        self.labels.ticket = None;
        self.labels.preview = None;
        self.labels.preview_rows.clear();
        self.labels.preview_grid = None;
        self.labels.issue = None;
        self.labels.error = None;
        self.labels.confirmation_reset_pending = true;
    }

    /// The gallery reloaded: keep only selected ids it still shows.
    pub(super) fn prune_label_selection(&mut self, cx: &mut Context<Self>) {
        let Some(gallery) = self.gallery.as_ref() else {
            return;
        };
        let before = self.labels.selection.len();
        self.labels.selection.retain_known(&gallery.items);
        if self.labels.selection.len() != before {
            self.invalidate_label_preview(cx);
        }
    }

    pub(super) fn preview_label_correction(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.labels.commit_operation.is_active() {
            return;
        }
        if let Some(block) = write_block(self.labels.cloud, &self.labels.guard) {
            self.labels.issue = Some(LabelIssue::Correction(CorrectionIssue::Blocked(block)));
            cx.notify();
            return;
        }
        let Some(schema) = self.schema.clone() else {
            return;
        };
        if self.gallery.is_none() {
            self.labels.issue = Some(LabelIssue::Correction(CorrectionIssue::GalleryRequired));
            cx.notify();
            return;
        }
        let label_column = self.effective_label_column();
        let request = match correction_request(
            &self.table,
            &schema,
            &self.form,
            label_column.as_deref(),
            &self.labels.new_label,
            &self.labels.selection,
        ) {
            Ok(request) => request,
            Err(issue) => {
                self.labels.issue = Some(LabelIssue::Correction(issue));
                cx.notify();
                return;
            }
        };
        let intent = match label_update_intent(&request) {
            Ok(intent) => intent,
            Err(error) => {
                self.labels.issue = Some(LabelIssue::Correction(CorrectionIssue::InvalidIds(
                    error.to_string(),
                )));
                cx.notify();
                return;
            }
        };
        let ticket = match self
            .labels
            .guard
            .begin_preview(intent.kind(), self.table.clone())
        {
            Ok(ticket) => ticket,
            Err(gate) => {
                self.labels.issue = Some(LabelIssue::Correction(CorrectionIssue::Blocked(
                    super::label_model::LabelWriteBlock::Gate(gate),
                )));
                cx.notify();
                return;
            }
        };
        self.labels.ticket = Some(ticket.clone());
        self.labels.preview = None;
        self.labels.preview_rows.clear();
        self.labels.preview_grid = None;
        self.labels.receipt = None;
        self.labels.issue = None;
        self.labels.error = None;
        self.labels.confirmation_reset_pending = true;
        let backend = self.labels.backend.clone();
        let expected = intent.clone();
        self.spawn_operation(
            |this| &mut this.labels.preview_operation,
            move |cancellation| async move {
                backend
                    .preview(intent, LABEL_SAMPLE_LIMIT, cancellation)
                    .await
            },
            move |this, generation, result, cx| {
                this.apply_label_preview(generation, ticket, expected, request, result, cx)
            },
            cx,
        );
    }

    fn apply_label_preview(
        &mut self,
        generation: u64,
        ticket: PreviewTicket,
        expected: MutationIntent,
        request: sqlly_services::media_lab::LabelCorrectionRequest,
        result: Result<MutationPreview, ManagementError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(preview) => {
                if !self.labels.preview_operation.succeed(generation) {
                    return;
                }
                let valid = preview.intent == expected
                    && preview.target.table == self.table
                    && !preview.operation_hash.is_empty()
                    && self.labels.guard.complete_preview(
                        &ticket,
                        preview.operation_hash.clone(),
                        preview.observed_head_version,
                        preview.affected_rows,
                    );
                if !valid {
                    self.labels.guard.fail_preview(&ticket);
                    self.labels.error = Some(ManagementError::detected(
                        crate::lance::management_backend::DetectedClass::InvalidApproval,
                        "lance.media.labels.error_preview_mismatch",
                    ));
                    cx.notify();
                    return;
                }
                let changes = label_changes(
                    &preview.samples.before,
                    &preview.samples.after,
                    &request.id_column,
                    &request.label_column,
                );
                self.labels.preview_rows = preview_rows(&request.ids, &changes);
                self.labels.preview_grid = label_preview_grid(&self.labels.preview_rows, cx);
                self.labels.preview = Some(preview);
                self.labels.error = None;
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.labels.preview_operation.fail(generation, kind) {
                    return;
                }
                self.labels.guard.fail_preview(&ticket);
                self.labels.error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn commit_label_correction(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.labels.commit_operation.is_active() {
            return;
        }
        if let Some(block) = write_block(self.labels.cloud, &self.labels.guard) {
            self.labels.issue = Some(LabelIssue::Correction(CorrectionIssue::Blocked(block)));
            cx.notify();
            return;
        }
        let reviewed = match self.labels.guard.begin_commit() {
            Ok(reviewed) => reviewed,
            Err(rejection) => {
                self.labels.issue = Some(LabelIssue::Commit(rejection));
                cx.notify();
                return;
            }
        };
        let Some(preview) = self.labels.preview.clone() else {
            self.labels.guard.mark_stale();
            self.labels.issue = Some(LabelIssue::Commit(CommitRejection::PreviewRequired));
            cx.notify();
            return;
        };
        if preview.operation_hash != reviewed.operation_hash {
            self.labels.guard.mark_stale();
            self.labels.issue = Some(LabelIssue::Commit(CommitRejection::StalePreview));
            cx.notify();
            return;
        }
        let confirmation = OperationConfirmation {
            operation_hash: self.labels.guard.confirmation_hash().trim().to_owned(),
            one_time_approved: self.labels.guard.one_time_approved(),
        };
        self.labels.issue = None;
        self.labels.error = None;
        let backend = self.labels.backend.clone();
        self.spawn_operation(
            |this| &mut this.labels.commit_operation,
            move |cancellation| async move {
                backend.commit(preview, confirmation, cancellation).await
            },
            |this, generation, result, cx| this.apply_label_receipt(generation, result, cx),
            cx,
        );
    }

    fn apply_label_receipt(
        &mut self,
        generation: u64,
        result: Result<CommitReceipt, ManagementError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(receipt) => {
                if !self.labels.commit_operation.succeed(generation) {
                    return;
                }
                let review = ReviewReceipt {
                    operation_hash: receipt.operation_hash.clone(),
                    old_version: receipt.old_version,
                    new_version: receipt.new_version,
                };
                let counted = self
                    .labels
                    .guard
                    .review()
                    .is_some_and(|reviewed| reviewed.affected_rows == receipt.affected_rows);
                if !counted || !self.labels.guard.complete_commit(&review) {
                    self.labels.guard.mark_outcome_unknown();
                    self.labels.error = Some(ManagementError::OutcomeUnknown {
                        operation_hash: receipt.operation_hash.clone(),
                        old_version: receipt.old_version,
                        new_version: Some(receipt.new_version),
                        reason: Box::new(crate::localization::deferred_text(
                            "lance.media.labels.error_receipt_mismatch",
                        )),
                    });
                } else {
                    self.labels.preview = None;
                    self.labels.preview_rows.clear();
                    self.labels.preview_grid = None;
                    self.labels.ticket = None;
                    self.labels.confirmation_reset_pending = true;
                    self.labels.receipt = Some(receipt.clone());
                    // The head moved; reload at the new head so the header
                    // version, gallery and review queue show the corrected
                    // labels, and let the table tab refresh like after any
                    // other commit.
                    self.reload_head(cx);
                    cx.emit(MediaExplorerEvent::Committed(receipt));
                }
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.labels.commit_operation.fail(generation, kind) {
                    return;
                }
                self.labels.guard.fail_commit(error.is_outcome_unknown());
                if !matches!(
                    error,
                    ManagementError::StaleHead { .. } | ManagementError::OutcomeUnknown { .. }
                ) {
                    self.labels.preview = None;
                    self.labels.preview_grid = None;
                    self.labels.preview_rows.clear();
                }
                self.labels.error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    /// Ids of the items the current gallery filter shows.
    fn matched_ids(&self) -> Vec<String> {
        self.items.iter().map(|card| card.id.clone()).collect()
    }

    /// Saves the current gallery filter as a reusable predicate: WHERE text
    /// plus table, version, filter and the selected ids, as JSON.
    pub(super) fn export_reusable_filter(&mut self, cx: &mut Context<Self>) {
        let (Some(schema), Some(gallery)) = (self.schema.as_ref(), self.gallery.as_ref()) else {
            self.labels.issue = Some(LabelIssue::Export(FilterExportIssue::GalleryRequired));
            cx.notify();
            return;
        };
        let exported = match reusable_filter(
            &self.table,
            gallery.resolved_version,
            schema,
            &self.form,
            &self.filter,
            &self.matched_ids(),
            self.labels.selection.ids(),
        ) {
            Ok(exported) => exported,
            Err(issue) => {
                self.labels.issue = Some(LabelIssue::Export(issue));
                cx.notify();
                return;
            }
        };
        self.labels.issue = None;
        self.labels.filter_export_path = None;
        self.labels.filter_export_error = None;
        let filename = format!("{}-media-filter.json", sanitize_filename(&self.table));
        op_host::save_file_as(
            self,
            cx,
            |this| &mut this.labels.filter_export_operation,
            &filename,
            move |cancellation| {
                if cancellation.is_cancelled() {
                    return Err(ManagementError::Cancelled);
                }
                Ok(exported.to_json())
            },
            ManagementError::failed,
            |this, generation, result, cx| {
                match result {
                    Ok(Some(path)) => {
                        if this.labels.filter_export_operation.succeed(generation) {
                            this.labels.filter_export_path = Some(path.display().to_string());
                        }
                    }
                    Ok(None) => {
                        let _ = this
                            .labels
                            .filter_export_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(error) => {
                        let _ = Self::fail(
                            &mut this.labels.filter_export_error,
                            &mut this.labels.filter_export_operation,
                            generation,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }

    /// Copies the current filter's WHERE clause to the clipboard.
    pub(super) fn copy_filter_where(&mut self, cx: &mut Context<Self>) {
        let (Some(schema), Some(gallery)) = (self.schema.as_ref(), self.gallery.as_ref()) else {
            self.labels.issue = Some(LabelIssue::Export(FilterExportIssue::GalleryRequired));
            cx.notify();
            return;
        };
        match reusable_filter(
            &self.table,
            gallery.resolved_version,
            schema,
            &self.form,
            &self.filter,
            &self.matched_ids(),
            self.labels.selection.ids(),
        ) {
            Ok(exported) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(exported.where_sql));
                self.labels.issue = None;
                self.status = Some("lance.media.labels.where_copied");
            }
            Err(issue) => self.labels.issue = Some(LabelIssue::Export(issue)),
        }
        cx.notify();
    }

    pub(super) fn label_review_status(&self) -> Option<ReviewStatus> {
        self.labels.guard.status()
    }
}

pub(super) fn label_preview_grid(
    rows: &[LabelPreviewRow],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.media.labels.id_column", "Utf8"),
        column("lance.media.labels.old_label_column", "Utf8"),
        column("lance.media.labels.new_label_column", "Utf8"),
        column("lance.media.labels.outcome_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(row.id.clone()),
                CellValue::String(row.before.clone()),
                CellValue::String(row.after.clone()),
                CellValue::String(text(row.outcome.key())),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}
