//! Starting, cancelling and settling the tab's backend calls, plus the file
//! dialogs and the code export actions.

use gpui::{ClipboardItem, Context};
use sqlly_core::CellValue;
use sqlly_lance::transfer::{self, PartialImport, RecoveryAction};

use super::model::{IoValidation, resume_request};
use super::*;
use crate::lance::management::lance_error_kind;
use crate::lance::op_host::{self, record_failure};
use crate::lance::view_model::LanceErrorKind;
use crate::lance::view_support::{column as view_column, metadata_grid, text_column};

fn reset(progress: &ProgressCell) {
    if let Ok(mut slot) = progress.lock() {
        *slot = None;
    }
}

fn string_cell(value: impl Into<String>) -> CellValue {
    CellValue::String(value.into())
}

fn is_under_connection_root(
    connection_root: Option<&std::path::Path>,
    dataset: &std::path::Path,
) -> bool {
    let Some(root) = connection_root else {
        return false;
    };
    if let (Ok(root), Ok(dataset)) = (std::fs::canonicalize(root), std::fs::canonicalize(dataset)) {
        return dataset.starts_with(root);
    }
    dataset.starts_with(root)
}

impl LanceIoView {
    fn reject(&mut self, validation: IoValidation, cx: &mut Context<Self>) {
        self.validation = Some(validation);
        cx.notify();
    }

    pub(super) fn choose_path(&mut self, field: PathField, cx: &mut Context<Self>) {
        let apply = move |this: &mut Self, path, cx: &mut Context<Self>| {
            this.path_prompt = None;
            if !this.closed {
                this.pending_paths.push((field, path));
                cx.notify();
            }
        };
        let prompt_key = match field {
            PathField::ConvertSource => "lance.io.convert_source_prompt",
            PathField::MediaFolder => "lance.io.media_folder_prompt",
            PathField::ChunkedSource => "lance.io.chunked_source_prompt",
            PathField::ConvertTarget => {
                let name = format!("converted.{}", self.convert.form.target_extension());
                let default_dir = op_host::default_export_directory();
                let rx = cx.prompt_for_new_path(&default_dir, Some(&name));
                self.path_prompt = Some(op_host::await_path(cx, rx, apply));
                return;
            }
        };
        // A Lance source is a dataset directory; files are offered too.
        let directories = field == PathField::MediaFolder
            || (field == PathField::ConvertSource
                && self.convert.form.source_format == transfer::DatasetFormat::Lance);
        self.path_prompt = Some(op_host::pick_path(
            cx,
            field != PathField::MediaFolder,
            directories,
            prompt_key,
            apply,
        ));
    }

    pub(super) fn run_convert(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.convert.operation.is_active() {
            return;
        }
        let request = match self
            .convert
            .form
            .request(self.connection_root.as_deref(), self.permission)
        {
            Ok(request) => request,
            Err(validation) => return self.reject(validation, cx),
        };
        self.validation = None;
        self.clear_convert_result();
        reset(&self.convert.progress);
        let backend = self.backend.clone();
        let progress = self.convert.progress.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.convert.operation,
            move |cancellation| async move { backend.convert(request, progress, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(report) => {
                        if this.convert.operation.succeed(generation) {
                            this.convert.loss_grid = loss_grid(&report, cx);
                            this.convert.report = Some(report);
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        record_failure(
                            &mut this.convert.error,
                            &mut this.convert.operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
        self.ensure_ticker(cx);
    }

    pub(super) fn scan_media(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.media.scan_operation.is_active() {
            return;
        }
        let request = match self.media.form.scan_request() {
            Ok(request) => request,
            Err(validation) => return self.reject(validation, cx),
        };
        self.validation = None;
        self.clear_media_scan();
        reset(&self.media.progress);
        let backend = self.backend.clone();
        let progress = self.media.progress.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.media.scan_operation,
            move |cancellation| async move { backend.scan_media(request, progress, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(manifest) => {
                        if this.media.scan_operation.succeed(generation) {
                            this.media.entry_grid = media_entry_grid(&manifest, cx);
                            this.media.quarantine_grid = quarantine_grid(&manifest, cx);
                            this.media.manifest = Some(Arc::new(manifest));
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        record_failure(
                            &mut this.media.error,
                            &mut this.media.scan_operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
        self.ensure_ticker(cx);
    }

    pub(super) fn import_media(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.media.import_operation.is_active() {
            return;
        }
        let entries = self
            .media
            .manifest
            .as_ref()
            .map(|manifest| manifest.entries.len());
        let plan = match self.media.form.import_plan(entries, self.permission) {
            Ok(plan) => plan,
            Err(validation) => return self.reject(validation, cx),
        };
        let Some(manifest) = self.media.manifest.clone() else {
            return self.reject(IoValidation::ScanRequired, cx);
        };
        self.validation = None;
        self.media.receipt = None;
        self.media.error = None;
        reset(&self.media.progress);
        let backend = self.backend.clone();
        let progress = self.media.progress.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.media.import_operation,
            move |cancellation| async move {
                backend
                    .import_media(manifest, plan, progress, cancellation)
                    .await
            },
            |this, generation, result, cx| {
                match result {
                    Ok(receipt) => {
                        if this.media.import_operation.succeed(generation) {
                            this.media.receipt = Some(receipt);
                            cx.emit(TablesChanged);
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        record_failure(
                            &mut this.media.error,
                            &mut this.media.import_operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
        self.ensure_ticker(cx);
    }

    pub(super) fn start_chunked(&mut self, cx: &mut Context<Self>) {
        let request = match self.chunked.form.request(self.permission) {
            Ok(request) => request,
            Err(validation) => return self.reject(validation, cx),
        };
        self.run_chunked(request, None, cx);
    }

    fn run_chunked(
        &mut self,
        request: model::ChunkedImportRequest,
        run_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.closed || self.chunked.operation.is_active() {
            return;
        }
        self.validation = None;
        self.chunked.report = None;
        self.chunked.reject_grid = None;
        self.chunked.error = None;
        self.chunked.recovery_done = None;
        self.chunked.discard.clear();
        reset(&self.chunked.progress);
        let root = request.root();
        let backend = self.backend.clone();
        let progress = self.chunked.progress.clone();
        let connection_root = self.connection_root.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.chunked.operation,
            move |cancellation| async move {
                let report = backend
                    .chunked_import(request, run_id, progress, cancellation)
                    .await?;
                let in_connection = report.dataset.as_deref().is_some_and(|dataset| {
                    is_under_connection_root(connection_root.as_deref(), dataset)
                });
                Ok((report, in_connection))
            },
            move |this, generation, result, cx| {
                match result {
                    Ok((report, in_connection)) => {
                        if this.chunked.operation.succeed(generation) {
                            this.chunked.reject_grid = rejection_grid(&report, cx);
                            this.chunked.report = Some(report);
                            if in_connection {
                                cx.emit(TablesChanged);
                            }
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        record_failure(
                            &mut this.chunked.error,
                            &mut this.chunked.operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                // Any run may have left (or cleared) a partial import.
                this.list_partials_in(root, cx);
                cx.notify();
            },
        );
        self.ensure_ticker(cx);
    }

    pub(super) fn refresh_partials(&mut self, cx: &mut Context<Self>) {
        match self.chunked.form.recovery_root() {
            Some(root) => self.list_partials_in(root, cx),
            None => self.reject(IoValidation::SourceRequired, cx),
        }
    }

    fn list_partials_in(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.chunked.recovery_error = None;
        let backend = self.backend.clone();
        let listed_root = root.clone();
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.chunked.list_operation,
            move |cancellation| async move { backend.list_partial_imports(root, cancellation).await },
            move |this, generation, result, cx| {
                match result {
                    Ok(partials) => {
                        if this.chunked.list_operation.succeed(generation) {
                            this.chunked.partials = Some(partials);
                            this.chunked.partials_root = Some(listed_root);
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        record_failure(
                            &mut this.chunked.recovery_error,
                            &mut this.chunked.list_operation,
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

    pub(super) fn recovery_action(
        &mut self,
        partial: &PartialImport,
        action: RecoveryAction,
        cx: &mut Context<Self>,
    ) {
        if self.closed || self.chunked.action_operation.is_active() {
            return;
        }
        let Some(root) = self.chunked.partials_root.clone() else {
            return;
        };
        if let Some(block) = model::WriteBlock::from_permission(self.permission) {
            return self.reject(IoValidation::Write(block), cx);
        }
        let run_id = partial.run_id.clone();
        match action {
            RecoveryAction::Resume => {
                if let Some(request) = resume_request(partial) {
                    self.run_chunked(request, Some(run_id), cx);
                }
            }
            RecoveryAction::Discard => {
                if !self.chunked.discard.confirm(&run_id) {
                    self.chunked.discard.request(&run_id);
                    cx.notify();
                    return;
                }
                let backend = self.backend.clone();
                let done = run_id.clone();
                self.spawn_recovery(
                    move |cancellation| async move {
                        backend
                            .discard_partial_import(root, run_id, cancellation)
                            .await
                    },
                    move |_| (RecoveryOutcome::Discarded(done), None),
                    cx,
                );
            }
            RecoveryAction::Publish => {
                let backend = self.backend.clone();
                self.spawn_recovery(
                    move |cancellation| async move {
                        backend
                            .publish_partial_import(root, run_id, cancellation)
                            .await
                    },
                    |path: PathBuf| (RecoveryOutcome::Published(path.clone()), Some(path)),
                    cx,
                );
            }
        }
    }

    fn spawn_recovery<T, Fut>(
        &mut self,
        run: impl FnOnce(sqlly_lance::CancellationToken) -> Fut + Send + 'static,
        describe: impl FnOnce(T) -> (RecoveryOutcome, Option<PathBuf>) + 'static,
        cx: &mut Context<Self>,
    ) where
        T: Send + 'static,
        Fut: std::future::Future<Output = crate::lance::management_backend::ManagementResult<T>>
            + Send
            + 'static,
    {
        self.chunked.recovery_error = None;
        self.chunked.recovery_done = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.chunked.action_operation,
            run,
            move |this, generation, result, cx| {
                match result {
                    Ok(value) => {
                        if this.chunked.action_operation.succeed(generation) {
                            let (outcome, published_dataset) = describe(value);
                            this.chunked.recovery_done = Some(outcome);
                            if published_dataset.as_deref().is_some_and(|dataset| {
                                is_under_connection_root(this.connection_root.as_deref(), dataset)
                            }) {
                                cx.emit(TablesChanged);
                            }
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        record_failure(
                            &mut this.chunked.recovery_error,
                            &mut this.chunked.action_operation,
                            generation,
                            kind,
                            error,
                        );
                    }
                }
                this.refresh_partials_after_action(cx);
                cx.notify();
            },
        );
    }

    fn refresh_partials_after_action(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.chunked.partials_root.clone() {
            self.list_partials_in(root, cx);
        }
    }

    pub(super) fn generate_code(&mut self, cx: &mut Context<Self>) {
        self.clear_code();
        match self.code.form.recipe() {
            Ok(recipe) => {
                match transfer::generate_transfer_code(&recipe, self.code.form.language) {
                    Ok(generated) => self.code.generated = Some(generated),
                    Err(error) => self.code.error = Some(error.to_string()),
                }
                self.validation = None;
            }
            Err(validation) => self.validation = Some(validation),
        }
        cx.notify();
    }

    pub(super) fn copy_code(&mut self, config: bool, cx: &mut Context<Self>) {
        if let Some(generated) = &self.code.generated {
            let text = if config {
                generated.config.clone()
            } else {
                generated.code.clone()
            };
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.code.copied = true;
            cx.notify();
        }
    }

    pub(super) fn save_code(&mut self, cx: &mut Context<Self>) {
        let Some(generated) = self.code.generated.clone() else {
            return;
        };
        self.code.saved = None;
        self.code.error = None;
        op_host::save_file_as(
            self,
            cx,
            |this| &mut this.code.save_operation,
            generated.file_name,
            move |_| Ok::<_, String>(generated.code),
            |message| message,
            |this, generation, result, cx| {
                match result {
                    Ok(Some(path)) => {
                        if this.code.save_operation.succeed(generation) {
                            this.code.saved = Some(path.display().to_string());
                        }
                    }
                    Ok(None) => {
                        this.code
                            .save_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(error) => {
                        record_failure(
                            &mut this.code.error,
                            &mut this.code.save_operation,
                            generation,
                            LanceErrorKind::Failed,
                            error,
                        );
                    }
                }
                cx.notify();
            },
        );
    }
}

pub(super) fn loss_grid(
    report: &transfer::ConversionReport,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    if report.losses.is_empty() {
        return None;
    }
    let columns = vec![
        view_column("lance.io.loss_kind_column", "Utf8"),
        view_column("lance.io.loss_column_column", "Utf8"),
        view_column("lance.io.loss_detail_column", "Utf8"),
    ];
    let rows = report
        .losses
        .iter()
        .map(|loss| {
            vec![
                string_cell(text::loss_kind_text(loss.kind)),
                loss.column.clone().map_or(CellValue::Null, string_cell),
                string_cell(loss.detail.clone()),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn media_entry_grid(
    manifest: &transfer::MediaManifest,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    if manifest.entries.is_empty() {
        return None;
    }
    let columns = vec![
        view_column("lance.io.media_path_column", "Utf8"),
        view_column("lance.io.media_type_column", "Utf8"),
        text_column(
            &crate::localization::text("lance.io.media_size_column"),
            "Int64",
        ),
        view_column("lance.io.media_dimensions_column", "Utf8"),
        view_column("lance.io.media_hash_column", "Utf8"),
    ];
    let rows = manifest
        .entries
        .iter()
        .map(|entry| {
            vec![
                string_cell(entry.relative_path.clone()),
                string_cell(entry.mime.clone()),
                CellValue::I64(i64::try_from(entry.byte_length).unwrap_or(i64::MAX)),
                entry.dimensions.map_or(CellValue::Null, |dimensions| {
                    string_cell(format!("{} × {}", dimensions.width, dimensions.height))
                }),
                string_cell(entry.sha256.clone()),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn quarantine_grid(
    manifest: &transfer::MediaManifest,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    if manifest.quarantine.is_empty() {
        return None;
    }
    let columns = vec![
        view_column("lance.io.quarantine_path_column", "Utf8"),
        view_column("lance.io.quarantine_reason_column", "Utf8"),
        view_column("lance.io.quarantine_detail_column", "Utf8"),
    ];
    let rows = manifest
        .quarantine
        .iter()
        .map(|entry| {
            vec![
                string_cell(entry.relative_path.clone()),
                string_cell(text::quarantine_reason_text(entry.reason)),
                string_cell(entry.message.clone()),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn rejection_grid(
    report: &transfer::ChunkedImportReport,
    cx: &mut gpui::App,
) -> Option<Entity<SqllyDataTable>> {
    if report.rejections.is_empty() {
        return None;
    }
    let columns = vec![
        text_column(
            &crate::localization::text("lance.io.reject_row_column"),
            "Int64",
        ),
        view_column("lance.io.reject_column_column", "Utf8"),
        view_column("lance.io.reject_reason_column", "Utf8"),
    ];
    let rows = report
        .rejections
        .iter()
        .map(|rejection| {
            vec![
                CellValue::I64(i64::try_from(rejection.row).unwrap_or(i64::MAX)),
                rejection
                    .column
                    .clone()
                    .map_or(CellValue::Null, string_cell),
                string_cell(rejection.message.clone()),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}
