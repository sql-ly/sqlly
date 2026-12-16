//! Restore rehearsal, approval and commit of a retained version.

use super::scope_model::CompareScope;
use super::*;

impl LanceTimeMachineView {
    pub(super) fn rehearse_restore(&mut self, cx: &mut Context<Self>) {
        if self.closed
            || self.restore_preview_operation.is_active()
            || self.restore_commit_operation.is_active()
            || self.model.restore.status() == Some(ReviewStatus::OutcomeUnknown)
        {
            return;
        }
        // A restore runs from the table's real current version to the picked
        // version that is not current, whichever picker holds which.
        let (Some(base_version), Some(target_version)) =
            (self.model.head_version(), self.model.restore_target())
        else {
            self.validation = Some(TimeValidation::Restore(RestoreGate::ComparisonRequired));
            cx.notify();
            return;
        };
        let Some(key_column) = self.model.key_column.clone() else {
            self.validation = Some(TimeValidation::Compare(CompareGate::KeyRequired));
            cx.notify();
            return;
        };
        let pre_restore_tag = match self.pre_restore_tag() {
            Ok(tag) => tag,
            Err(gate) => {
                self.refs.validation = Some(gate);
                cx.notify();
                return;
            }
        };
        let ticket = match self.model.begin_restore(&self.table) {
            Ok(ticket) => ticket,
            Err(error) => {
                self.validation = Some(TimeValidation::Restore(error));
                cx.notify();
                return;
            }
        };
        let request = RestorePreviewRequest {
            table: self.table.clone(),
            base_version,
            target_version,
            key_columns: vec![key_column],
            row_budget: self
                .scope
                .applied
                .as_ref()
                .map_or(sqlly_lance::history::DEFAULT_HISTORY_ROW_BUDGET, |scope| {
                    scope.row_budget
                }),
            sample_limit: RESTORE_SAMPLE_LIMIT,
            pre_restore_tag: pre_restore_tag.clone(),
        };
        let Some((generation, cancellation)) = self.restore_preview_operation.begin() else {
            return;
        };
        self.validation = None;
        self.refs.validation = None;
        self.restore_error = None;
        self.receipt = None;
        self.refs.rehearsal_tag = pre_restore_tag;
        self.refs.restored_tag = None;
        self.restore_preview = None;
        self.restore_delta = None;
        self.restore_delta_grid = None;
        self.confirmation_reset_pending = true;
        let backend = self.mutation_backend.clone();
        let scoped = ScopedCompareRequest {
            table: request.table.clone(),
            base_version,
            target_version,
            key_column: request.key_columns[0].clone(),
            // The rehearsal compares every key up to the budget, with no filter.
            scope: CompareScope {
                row_budget: request.row_budget,
                ..CompareScope::default()
            },
        };
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.preview_restore(request, cancellation).await
            },
            move |this, cx, generation, result| {
                this.apply_restore_preview(generation, ticket, &scoped, result, cx)
            },
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_restore_preview(
        &mut self,
        generation: u64,
        ticket: PreviewTicket,
        scoped: &ScopedCompareRequest,
        result: ManagementResult<RestorePreview>,
        cx: &mut Context<Self>,
    ) {
        let target_version = scoped.target_version;
        match result {
            Ok(RestorePreview { preview, delta }) => {
                if !self.restore_preview_operation.succeed(generation) {
                    return;
                }
                // The change set is head -> target, keyed like the compare above it.
                let delta = scoped_comparison(scoped, delta)
                    .ok()
                    .filter(|delta| delta.base_version == preview.observed_head_version);
                let valid = matches!(
                    &preview.intent,
                    MutationIntent::Restore { version, .. } if *version == target_version
                ) && preview.target.table == self.table
                    && self.model.head_version() == Some(preview.observed_head_version)
                    && !preview.operation_hash.is_empty();
                if !valid
                    || delta.is_none()
                    || !self.model.restore.complete_preview(
                        &ticket,
                        preview.operation_hash.clone(),
                        preview.observed_head_version,
                        preview.affected_rows,
                    )
                {
                    self.model.restore.fail_preview(&ticket);
                    self.restore_error = Some(ManagementError::detected(
                        DetectedClass::InvalidApproval,
                        "lance.time_machine.error_rehearsal_mismatch",
                    ));
                    cx.notify();
                    return;
                }
                self.restore_delta_grid = delta
                    .as_ref()
                    .and_then(|delta| comparison_row_grid(delta, true, cx));
                self.restore_delta = delta;
                self.restore_preview = Some(preview);
                self.restore_error = None;
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.restore_preview_operation.fail(generation, kind) {
                    return;
                }
                self.model.restore.fail_preview(&ticket);
                self.restore_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn commit_restore(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.restore_commit_operation.is_active() {
            return;
        }
        let reviewed = match self.model.restore.begin_commit() {
            Ok(reviewed) => reviewed,
            Err(error) => {
                self.validation = Some(TimeValidation::Commit(error));
                cx.notify();
                return;
            }
        };
        let Some(preview) = self.restore_preview.clone() else {
            self.model.restore.mark_stale();
            self.validation = Some(TimeValidation::Commit(CommitRejection::PreviewRequired));
            cx.notify();
            return;
        };
        if preview.operation_hash != reviewed.operation_hash {
            self.model.restore.mark_stale();
            self.validation = Some(TimeValidation::Commit(CommitRejection::StalePreview));
            cx.notify();
            return;
        }
        let Some((generation, cancellation)) = self.restore_commit_operation.begin() else {
            return;
        };
        let confirmation = OperationConfirmation {
            operation_hash: self.model.restore.confirmation_hash().to_string(),
            one_time_approved: self.model.restore.one_time_approved(),
        };
        self.validation = None;
        self.restore_error = None;
        let backend = self.mutation_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend
                    .commit_restore(preview, confirmation, cancellation)
                    .await
            },
            |this, cx, generation, result| this.apply_restore_receipt(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_restore_receipt(
        &mut self,
        generation: u64,
        result: ManagementResult<CommitReceipt>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(receipt) => {
                if !self.restore_commit_operation.succeed(generation) {
                    return;
                }
                let review_receipt = ReviewReceipt {
                    operation_hash: receipt.operation_hash.clone(),
                    old_version: receipt.old_version,
                    new_version: receipt.new_version,
                };
                let target_matches = receipt.restored_version == self.model.restore_target()
                    && self
                        .model
                        .restore
                        .review()
                        .is_some_and(|review| review.affected_rows == receipt.affected_rows)
                    && matches!(
                        receipt.outcome,
                        sqlly_lance::mutation::MutationOutcome::Restored
                    );
                if !target_matches || !self.model.complete_restore(&review_receipt) {
                    self.model.restore.mark_outcome_unknown();
                    self.restore_error = Some(ManagementError::OutcomeUnknown {
                        operation_hash: receipt.operation_hash.clone(),
                        old_version: receipt.old_version,
                        new_version: Some(receipt.new_version),
                        reason: Box::new(crate::localization::deferred_text(
                            "lance.time_machine.error_restore_receipt_mismatch",
                        )),
                    });
                } else {
                    self.restore_preview = None;
                    self.restore_delta = None;
                    self.restore_delta_grid = None;
                    // The comparison that led to the restore stays on screen
                    // (labelled as from before it), and the pickers now offer
                    // the check: the restored version against the new head.
                    self.comparison_predates_restore = self.comparison.is_some();
                    self.stale_comparison_open = false;
                    if let Some(restored) = receipt.restored_version {
                        self.model.base_version = Some(restored);
                        self.model.target_version = Some(receipt.new_version);
                    }
                    self.receipt_scroll_pending = true;
                    self.confirmation_reset_pending = true;
                    self.selects_dirty = true;
                    self.arm_restore_verification(&receipt);
                    self.receipt = Some(receipt.clone());
                    self.refs.restored_tag = self.refs.rehearsal_tag.take();
                    // The restore moved the head: point the version picker at
                    // it and reload the references so neither shows the old head.
                    self.refs.selected_version = Some(receipt.new_version);
                    self.load_refs(cx);
                    cx.emit(LanceTimeMachineEvent::Restored(receipt));
                    if let Some(head) = self.model.base_version {
                        self.load_schema_for_head(head, cx);
                    }
                }
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.restore_commit_operation.fail(generation, kind) {
                    return;
                }
                self.model.restore.fail_commit(error.is_outcome_unknown());
                if !matches!(
                    error,
                    ManagementError::StaleHead { .. } | ManagementError::OutcomeUnknown { .. }
                ) {
                    self.restore_preview = None;
                    self.restore_delta = None;
                    self.restore_delta_grid = None;
                }
                self.restore_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn load_schema_for_head(&mut self, _head: u64, cx: &mut Context<Self>) {
        self.load_schema(cx);
    }

    pub(super) fn invalidate_restore(&mut self, cx: &mut Context<Self>) {
        self.restore_preview_operation.invalidate();
        self.model.restore.invalidate();
        self.refs.rehearsal_tag = None;
        self.restore_preview = None;
        self.restore_delta = None;
        self.restore_delta_grid = None;
        self.restore_error = None;
        self.confirmation_reset_pending = true;
        cx.notify();
    }
}
