//! Row and schema changes: the update/append/delete, merge and column-change
//! forms flow through preview, one-time approval and commit.

use std::collections::BTreeMap;

use sqlly_lance::SchemaRef;
use sqlly_lance::mutation::{ColumnChange, MergeOptions, NewColumn};

use super::*;

/// Lightweight identity of a [`MutationIntent`] used to verify a returned
/// preview without cloning or element-wise comparing `Vec<RecordBatch>`.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum MutationIntentSignature {
    Append {
        table: String,
        schema: Option<SchemaRef>,
        batch_count: usize,
        row_count: usize,
    },
    Delete {
        table: String,
        predicate: String,
        expected_count: u64,
    },
    Update {
        table: String,
        predicate: String,
        assignments: BTreeMap<String, String>,
        expected_count: u64,
    },
    Restore {
        table: String,
        version: u64,
    },
    Merge {
        table: String,
        schema: Option<SchemaRef>,
        batch_count: usize,
        row_count: usize,
        options: MergeOptions,
    },
    AddColumns {
        table: String,
        columns: Vec<NewColumn>,
    },
    DropColumns {
        table: String,
        columns: Vec<String>,
    },
    AlterColumns {
        table: String,
        changes: Vec<ColumnChange>,
    },
}

impl MutationIntentSignature {
    fn of(intent: &MutationIntent) -> Self {
        match intent {
            MutationIntent::Append { table, batches } => Self::Append {
                table: table.clone(),
                schema: batches.first().map(|batch| batch.schema()),
                batch_count: batches.len(),
                row_count: batches.iter().map(RecordBatch::num_rows).sum(),
            },
            MutationIntent::Delete {
                table,
                predicate,
                expected_count,
            } => Self::Delete {
                table: table.clone(),
                predicate: predicate.clone(),
                expected_count: *expected_count,
            },
            MutationIntent::Update {
                table,
                predicate,
                assignments,
                expected_count,
            } => Self::Update {
                table: table.clone(),
                predicate: predicate.clone(),
                assignments: assignments.clone(),
                expected_count: *expected_count,
            },
            MutationIntent::Restore { table, version } => Self::Restore {
                table: table.clone(),
                version: *version,
            },
            MutationIntent::Merge {
                table,
                batches,
                options,
            } => Self::Merge {
                table: table.clone(),
                schema: batches.first().map(|batch| batch.schema()),
                batch_count: batches.len(),
                row_count: batches.iter().map(RecordBatch::num_rows).sum(),
                options: options.clone(),
            },
            MutationIntent::AddColumns { table, columns } => Self::AddColumns {
                table: table.clone(),
                columns: columns.clone(),
            },
            MutationIntent::DropColumns { table, columns } => Self::DropColumns {
                table: table.clone(),
                columns: columns.clone(),
            },
            MutationIntent::AlterColumns { table, changes } => Self::AlterColumns {
                table: table.clone(),
                changes: changes.clone(),
            },
        }
    }
}

impl LanceManagementView {
    /// Fills the delete form with a predicate proposed by another panel, such
    /// as the Embedding Observatory's cleanup predicate. Nothing runs until
    /// the deletion is previewed and approved here.
    pub fn suggest_delete_predicate(
        &mut self,
        predicate: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.form.kind = MutationFormKind::Delete;
        self.form.predicate = predicate.to_owned();
        self.syncing_inputs = true;
        self.predicate_input.update(cx, |input, cx| {
            input.set_value(predicate, window, cx);
        });
        self.syncing_inputs = false;
        self.kind_select_dirty = true;
        self.invalidate_mutation(cx);
        cx.notify();
    }

    pub(super) fn invalidate_mutation(&mut self, cx: &mut Context<Self>) {
        self.preview_operation.invalidate();
        self.review.invalidate();
        self.mutation_preview = None;
        self.before_grid = None;
        self.after_grid = None;
        self.receipt = None;
        self.mutation_error = None;
        self.validation = None;
        self.confirmation_reset_pending = true;
        self.evolution.rename_operation.invalidate();
        self.evolution.rename = None;
        cx.notify();
    }

    pub(super) fn invalidate_import(&mut self, cx: &mut Context<Self>) {
        self.import_operation.invalidate();
        self.prepare_operation.invalidate();
        self.transfer_backend.clear_pending_plans();
        self.import_review = None;
        self.prepared_import = None;
        self.import_source_grid = None;
        self.import_target_grid = None;
        self.import_mapping_grid = None;
        self.import_reject_grid = None;
        self.import_error = None;
        self.accept_lossy_csv = false;
        self.accept_rejects = false;
        if self.form.kind.needs_import_batches() {
            self.invalidate_mutation(cx);
        }
        cx.notify();
    }

    pub(super) fn preview_mutation(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.preview_operation.is_active()
            || self.commit_operation.is_active()
            || self.review.status() == Some(ReviewStatus::OutcomeUnknown)
        {
            return;
        }
        if self.form.kind == MutationFormKind::RenameTable {
            self.check_rename(cx);
            return;
        }
        let batches = self
            .prepared_import
            .as_ref()
            .map(|import| import.batches.as_slice());
        let intent = match self.form.intent(&self.table, batches) {
            Ok(intent) => intent,
            Err(error) => {
                self.validation = Some(PanelValidation::Form(error));
                cx.notify();
                return;
            }
        };
        let ticket = match self.review.begin_preview(intent.kind(), self.table.clone()) {
            Ok(ticket) => ticket,
            Err(gate) => {
                self.validation = Some(PanelValidation::Gate(gate));
                cx.notify();
                return;
            }
        };
        let Some((generation, cancellation)) = self.preview_operation.begin() else {
            return;
        };
        self.validation = None;
        self.mutation_error = None;
        self.receipt = None;
        self.mutation_preview = None;
        self.before_grid = None;
        self.after_grid = None;
        self.confirmation_reset_pending = true;
        let expected_intent = MutationIntentSignature::of(&intent);
        let backend = self.mutation_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend
                    .preview(intent, MUTATION_SAMPLE_LIMIT, cancellation)
                    .await
            },
            move |this, cx, generation, result| {
                this.apply_mutation_preview(generation, ticket, expected_intent, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_mutation_preview(
        &mut self,
        generation: u64,
        ticket: PreviewTicket,
        expected_intent: MutationIntentSignature,
        result: ManagementResult<MutationPreview>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(preview) => {
                if !self.preview_operation.succeed(generation) {
                    return;
                }
                let valid = MutationIntentSignature::of(&preview.intent) == expected_intent
                    && preview.intent.kind() == ticket.kind
                    && preview.target.table == ticket.target
                    && preview.observed_head_version > 0
                    && !preview.operation_hash.is_empty();
                if !valid
                    || !self.review.complete_preview(
                        &ticket,
                        preview.operation_hash.clone(),
                        preview.observed_head_version,
                        preview.affected_rows,
                    )
                {
                    self.review.fail_preview(&ticket);
                    self.mutation_error = Some(ManagementError::detected(
                        DetectedClass::InvalidApproval,
                        "lance.management.error_preview_mismatch",
                    ));
                    cx.notify();
                    return;
                }
                self.before_grid = batches_grid(&preview.samples.before, cx);
                self.after_grid = batches_grid(&preview.samples.after, cx);
                self.mutation_preview = Some(preview);
                self.mutation_error = None;
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.preview_operation.fail(generation, kind) {
                    return;
                }
                self.review.fail_preview(&ticket);
                self.mutation_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn commit_mutation(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.commit_operation.is_active() {
            return;
        }
        // The typed table name is checked only once the review itself could
        // commit, so the hash and approval messages keep their priority.
        if self.review.commit_gate().is_ok()
            && let Err(error) = self.table_name_gate()
        {
            self.validation = Some(PanelValidation::Form(error));
            cx.notify();
            return;
        }
        let reviewed = match self.review.begin_commit() {
            Ok(reviewed) => reviewed,
            Err(error) => {
                self.validation = Some(PanelValidation::Commit(error));
                cx.notify();
                return;
            }
        };
        let Some(preview) = self.mutation_preview.clone() else {
            self.review.mark_stale();
            self.validation = Some(PanelValidation::Commit(CommitRejection::PreviewRequired));
            cx.notify();
            return;
        };
        if preview.operation_hash != reviewed.operation_hash {
            self.review.mark_stale();
            self.validation = Some(PanelValidation::Commit(CommitRejection::StalePreview));
            cx.notify();
            return;
        }
        let Some((generation, cancellation)) = self.commit_operation.begin() else {
            return;
        };
        let confirmation = OperationConfirmation {
            operation_hash: self.review.confirmation_hash().to_string(),
            one_time_approved: self.review.one_time_approved(),
        };
        self.validation = None;
        self.mutation_error = None;
        let backend = self.mutation_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.commit(preview, confirmation, cancellation).await
            },
            |this, cx, generation, result| this.apply_mutation_receipt(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_mutation_receipt(
        &mut self,
        generation: u64,
        result: ManagementResult<CommitReceipt>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(receipt) => {
                if !self.commit_operation.succeed(generation) {
                    return;
                }
                let review_receipt = ReviewReceipt {
                    operation_hash: receipt.operation_hash.clone(),
                    old_version: receipt.old_version,
                    new_version: receipt.new_version,
                };
                let operation_matches = self.review.review().is_some_and(|review| {
                    review.ticket.kind == receipt.operation
                        && review.affected_rows == receipt.affected_rows
                }) && matches!(
                    receipt.outcome,
                    sqlly_lance::mutation::MutationOutcome::Committed
                ) && receipt.restored_version.is_none();
                if !operation_matches || !self.review.complete_commit(&review_receipt) {
                    self.review.mark_outcome_unknown();
                    self.mutation_error = Some(ManagementError::OutcomeUnknown {
                        operation_hash: receipt.operation_hash.clone(),
                        old_version: receipt.old_version,
                        new_version: Some(receipt.new_version),
                        reason: Box::new(crate::localization::deferred_text(
                            "lance.management.error_receipt_mismatch",
                        )),
                    });
                } else {
                    self.mutation_preview = None;
                    self.confirmation_reset_pending = true;
                    self.receipt = Some(receipt.clone());
                    cx.emit(LanceManagementEvent::Committed(receipt));
                }
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.commit_operation.fail(generation, kind) {
                    return;
                }
                self.review.fail_commit(error.is_outcome_unknown());
                if !matches!(
                    error,
                    ManagementError::StaleHead { .. } | ManagementError::OutcomeUnknown { .. }
                ) {
                    self.mutation_preview = None;
                }
                self.mutation_error = Some(error);
            }
        }
        cx.notify();
    }
}
