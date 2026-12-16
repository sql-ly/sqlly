//! Import review/preparation and export, including the native file dialogs.

use super::super::management_backend::{ImportSource, QueryImportSource};
use super::transfer_model::ImportSourceKind;
use super::*;

impl LanceManagementView {
    pub(super) fn review_import(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.import_operation.is_active() || self.prepare_operation.is_active() {
            return;
        }
        let source = match self.import_source_request() {
            Ok(source) => source,
            Err(validation) => {
                self.validation = Some(validation);
                cx.notify();
                return;
            }
        };
        let mapping = match parse_column_mapping(&self.import_mapping) {
            Ok(mapping) => mapping,
            Err(error) => {
                self.validation = Some(error);
                cx.notify();
                return;
            }
        };
        let request = ImportReviewRequest {
            source,
            target_table: self.table.clone(),
            mapping,
            reject_limit: IMPORT_REJECT_LIMIT,
        };
        let Some((generation, cancellation)) = self.import_operation.begin() else {
            return;
        };
        self.validation = None;
        self.import_error = None;
        self.import_review = None;
        self.prepared_import = None;
        self.import_source_grid = None;
        self.import_target_grid = None;
        self.import_mapping_grid = None;
        self.import_reject_grid = None;
        let backend = self.transfer_backend.clone();
        let expected = request.source.clone();
        if let Ok(mut slot) = self.import_progress.lock() {
            *slot = None;
        }
        let progress = self.import_progress.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend
                    .review_import_with_progress(request, Some(progress), cancellation)
                    .await
            },
            move |this, cx, generation, result| {
                this.apply_import_review(generation, &expected, result, cx);
            },
            cx,
        );
        self.ensure_transfer_ticker(cx);
        cx.notify();
    }

    /// The import source the form describes, or why it is incomplete.
    fn import_source_request(&self) -> Result<ImportSource, PanelValidation> {
        match self.sources.import_source_kind {
            ImportSourceKind::File => {
                if self.import_source.trim().is_empty() {
                    return Err(PanelValidation::ImportSourceRequired);
                }
                Ok(ImportSource::File {
                    path: PathBuf::from(self.import_source.trim()),
                    format: self.import_format,
                })
            }
            ImportSourceKind::Query => {
                let profile = self
                    .sources
                    .query_connection
                    .and_then(|index| self.sources.query_profiles.get(index))
                    .cloned()
                    .ok_or(PanelValidation::ImportQueryConnectionRequired)?;
                if self.sources.query_sql.trim().is_empty() {
                    return Err(PanelValidation::ImportQueryRequired);
                }
                Ok(ImportSource::Query(Box::new(QueryImportSource {
                    profile,
                    sql: self.sources.query_sql.trim().to_owned(),
                    max_rows: query_source::MAX_QUERY_IMPORT_ROWS,
                })))
            }
        }
    }

    pub(super) fn apply_import_review(
        &mut self,
        generation: u64,
        expected: &ImportSource,
        result: ManagementResult<ImportReview>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(review) => {
                if !self.import_operation.succeed(generation) {
                    return;
                }
                if review.review_id.trim().is_empty()
                    || review.request.target_table != self.table
                    || &review.request.source != expected
                {
                    self.import_error = Some(ManagementError::detected(
                        DetectedClass::InvalidInput,
                        "lance.management.error_import_review_mismatch",
                    ));
                } else {
                    self.import_source_grid = schema_grid(&review.source_schema, cx);
                    self.import_target_grid = schema_grid(&review.target_schema, cx);
                    self.import_mapping_grid = import_mapping_grid(&review, cx);
                    self.import_reject_grid = import_reject_grid(&review, cx);
                    self.accept_lossy_csv = false;
                    self.accept_rejects = false;
                    self.import_review = Some(review);
                }
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.import_operation.fail(generation, kind) {
                    return;
                }
                self.import_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn prepare_import(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.prepare_operation.is_active() || self.import_operation.is_active() {
            return;
        }
        let Some(review) = self.import_review.clone() else {
            self.validation = Some(PanelValidation::ImportReviewRequired);
            cx.notify();
            return;
        };
        if review.has_blocking_mapping() {
            self.validation = Some(PanelValidation::ImportMappingBlocked);
            cx.notify();
            return;
        }
        if review.lossy_csv && !self.accept_lossy_csv {
            self.validation = Some(PanelValidation::ImportLossyAcknowledgmentRequired);
            cx.notify();
            return;
        }
        let has_rejects =
            review.rejected_rows.is_some_and(|count| count > 0) || !review.rejects.is_empty();
        if has_rejects && !self.accept_rejects {
            self.validation = Some(PanelValidation::ImportRejectAcknowledgmentRequired);
            cx.notify();
            return;
        }
        if review.accepted_rows == Some(0) {
            self.validation = Some(PanelValidation::ImportEmpty);
            cx.notify();
            return;
        }
        let options = ImportPreparationOptions {
            accept_lossy_csv: self.accept_lossy_csv,
            accept_rejects: self.accept_rejects,
        };
        let Some((generation, cancellation)) = self.prepare_operation.begin() else {
            return;
        };
        self.validation = None;
        self.import_error = None;
        let backend = self.transfer_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.prepare_import(review, options, cancellation).await
            },
            |this, cx, generation, result| this.apply_prepared_import(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_prepared_import(
        &mut self,
        generation: u64,
        result: ManagementResult<PreparedImport>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(prepared) => {
                if !self.prepare_operation.succeed(generation) {
                    return;
                }
                let matches = self.import_review.as_ref().is_some_and(|review| {
                    review.review_id == prepared.review_id
                        && review.request.target_table == self.table
                        && review
                            .accepted_rows
                            .is_none_or(|count| count == prepared.accepted_rows)
                        && review
                            .rejected_rows
                            .is_none_or(|count| count == prepared.rejected_rows)
                });
                if !matches || prepared.batches.is_empty() || prepared.accepted_rows == 0 {
                    self.import_error = Some(ManagementError::detected(
                        DetectedClass::InvalidInput,
                        "lance.management.error_prepared_import_mismatch",
                    ));
                } else {
                    let batch_rows = prepared.batches.iter().try_fold(0_u64, |total, batch| {
                        total.checked_add(batch.num_rows() as u64)
                    });
                    if batch_rows != Some(prepared.accepted_rows) {
                        self.import_error = Some(ManagementError::detected(
                            DetectedClass::InvalidInput,
                            "lance.management.error_prepared_row_count_mismatch",
                        ));
                    } else {
                        self.prepared_import = Some(prepared);
                        self.form.kind = MutationFormKind::Append;
                        self.kind_select_dirty = true;
                        self.invalidate_mutation(cx);
                    }
                }
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.prepare_operation.fail(generation, kind) {
                    return;
                }
                self.import_error = Some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn show_prepared_append(&mut self, cx: &mut Context<Self>) {
        if self.prepared_import.is_none() {
            self.validation = Some(PanelValidation::ImportReviewRequired);
        } else {
            self.form.kind = MutationFormKind::Append;
            self.kind_select_dirty = true;
            self.section = ManagementSection::Mutation;
            self.validation = None;
        }
        cx.notify();
    }

    pub(super) fn choose_import_source(&mut self, cx: &mut Context<Self>) {
        self.path_prompt = Some(op_host::pick_file(
            cx,
            "lance.import.source_prompt",
            |this, path, cx| {
                this.path_prompt = None;
                if this.closed {
                    return;
                }
                this.pending_import_path = Some(path);
                cx.notify();
            },
        ));
    }

    pub(super) fn choose_export_destination(&mut self, cx: &mut Context<Self>) {
        let extension = match self.export_format {
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "jsonl",
            ExportFormat::Parquet => "parquet",
            ExportFormat::ArrowIpc => "arrow",
        };
        let filename = format!("{}.{extension}", self.table);
        let default_dir = op_host::default_export_directory();
        let rx = cx.prompt_for_new_path(&default_dir, Some(&filename));
        self.path_prompt = Some(op_host::await_path(cx, rx, |this, path, cx| {
            this.path_prompt = None;
            if this.closed {
                return;
            }
            this.pending_export_path = Some(path);
            cx.notify();
        }));
    }

    pub(super) fn export(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.export_operation.is_active() {
            return;
        }
        if self.export_destination.trim().is_empty() {
            self.validation = Some(PanelValidation::ExportDestinationRequired);
            cx.notify();
            return;
        }
        let scope = match self.current_export_scope() {
            Ok(scope) => scope,
            Err(error) => {
                self.validation = Some(PanelValidation::ExportScope(error));
                cx.notify();
                return;
            }
        };
        let request = ExportRequest {
            table: self.table.clone(),
            version: self.checkout_version,
            scope,
            destination: PathBuf::from(self.export_destination.trim()),
            format: self.export_format,
            overwrite: false,
            include_score_fields: self.export_include_scores && self.export_scope_has_scores(),
        };
        let Some((generation, cancellation)) = self.export_operation.begin() else {
            return;
        };
        self.validation = None;
        self.export_error = None;
        self.export_receipt = None;
        if let Ok(mut slot) = self.export_progress.lock() {
            *slot = None;
        }
        let progress = self.export_progress.clone();
        let expected = request.clone();
        let backend = self.transfer_backend.clone();
        Self::spawn_backend(
            backend,
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend
                    .export_with_progress(request, Some(progress), cancellation)
                    .await
            },
            move |this, cx, generation, result| {
                this.apply_export_receipt(generation, expected, result, cx);
            },
            cx,
        );
        self.ensure_transfer_ticker(cx);
        cx.notify();
    }

    pub(super) fn apply_export_receipt(
        &mut self,
        generation: u64,
        request: ExportRequest,
        result: ManagementResult<ExportReceipt>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(mut receipt) => {
                if !self.export_operation.succeed(generation) {
                    return;
                }
                if receipt.table != request.table
                    || receipt.format != request.format
                    || !super::transfer_model::same_export_destination(
                        &request.destination,
                        &receipt.destination,
                    )
                    || request
                        .version
                        .is_some_and(|version| receipt.resolved_version != version)
                {
                    self.export_error = Some(ManagementError::detected(
                        DetectedClass::Failed,
                        "lance.management.error_export_receipt_mismatch",
                    ));
                } else {
                    // Same file: show it as the user typed it, so the
                    // receipt does not read /private/tmp under a /tmp field.
                    receipt.destination = request.destination;
                    self.export_receipt = Some(receipt.clone());
                    cx.emit(LanceManagementEvent::Exported(receipt));
                }
            }
            Err(error) => {
                let kind = lance_error_kind(&error);
                if !self.export_operation.fail(generation, kind) {
                    return;
                }
                self.export_error = Some(error);
            }
        }
        cx.notify();
    }
}
