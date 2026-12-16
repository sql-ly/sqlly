//! Approved-root picking, review-manifest export and filter import.

use super::*;

/// Maximum filter JSON file size accepted on import (8 MiB).
const MAX_FILTER_FILE_BYTES: u64 = 8 * 1024 * 1024;

enum ReviewExportOutcome {
    Written(Vec<PathBuf>),
    NothingToReview,
    Dismissed,
}

impl MediaExplorerView {
    pub(super) fn pick_approved_root(&mut self, cx: &mut Context<Self>) {
        self.root_prompt = Some(op_host::pick_directory(
            cx,
            "lance.media.approved_root_prompt",
            |this, path, cx| {
                this.root_prompt = None;
                if this.closed {
                    return;
                }
                this.form.approved_root = Some(path.display().to_string());
                this.controls_dirty = true;
                this.invalidate_gallery();
                cx.notify();
            },
        ));
    }

    pub(super) fn export_review(&mut self, cx: &mut Context<Self>) {
        let Some(gallery) = self.gallery.clone() else {
            self.status = Some("lance.media.load_gallery_first");
            cx.notify();
            return;
        };
        if self.reasons.is_empty() {
            self.status = Some("lance.media.nothing_to_review");
            cx.notify();
            return;
        }
        let similarity = self.similarity.clone();
        let filter = ReviewFilter::capture(&self.table, &self.form, &self.filter);
        let filename = format!("{}-media-review.jsonl", sanitize_filename(&self.table));
        self.export_path = None;
        self.errors.export = None;
        let Some((generation, cancellation)) = self.export_operation.begin() else {
            return;
        };
        let default_dir = op_host::default_export_directory();
        let rx = cx.prompt_for_new_path(&default_dir, Some(filename.as_str()));
        self.export_prompt = Some(cx.spawn(async move |this, cx| {
            let outcome: Result<ReviewExportOutcome, ManagementError> = match rx.await {
                Ok(Ok(Some(path))) => {
                    let task = cx.background_spawn(async move {
                        if cancellation.is_cancelled() {
                            return Err(ManagementError::Cancelled);
                        }
                        let entries = build_media_review_queue(&gallery, similarity.as_ref());
                        if entries.is_empty() {
                            return Ok(ReviewExportOutcome::NothingToReview);
                        }
                        let manifest = export_review_manifest_jsonl(&entries)
                            .map_err(|error| ManagementError::failed(error.to_string()))?;
                        let filter_json = filter.to_json();
                        if cancellation.is_cancelled() {
                            return Err(ManagementError::Cancelled);
                        }
                        crate::fs_safe::write_atomic(&path, manifest.as_bytes())
                            .map_err(|error| ManagementError::failed(error.to_string()))?;
                        if cancellation.is_cancelled() {
                            return Err(ManagementError::Cancelled);
                        }
                        let filter_path = filter_path_for(&path);
                        crate::fs_safe::write_atomic(&filter_path, filter_json.as_bytes())
                            .map_err(|error| ManagementError::failed(error.to_string()))?;
                        Ok(ReviewExportOutcome::Written(vec![path, filter_path]))
                    });
                    task.await
                }
                _ => Ok(ReviewExportOutcome::Dismissed),
            };
            this.update(cx, |this, cx| {
                this.export_prompt = None;
                match outcome {
                    Ok(ReviewExportOutcome::Written(paths)) => {
                        if !this.export_operation.succeed(generation) {
                            return;
                        }
                        this.errors.export = None;
                        this.export_path = Some(
                            paths
                                .iter()
                                .map(|path| path.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                    }
                    Ok(ReviewExportOutcome::NothingToReview) => {
                        if !this.export_operation.succeed(generation) {
                            return;
                        }
                        this.status = Some("lance.media.nothing_to_review");
                    }
                    Ok(ReviewExportOutcome::Dismissed) => {
                        let _ = this
                            .export_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.export,
                            &mut this.export_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub(super) fn import_filter(&mut self, cx: &mut Context<Self>) {
        self.errors.filter_file = None;
        self.filter_prompt = Some(op_host::pick_file(
            cx,
            "lance.media.import_filter_prompt",
            |this, path, cx| {
                this.filter_prompt = None;
                if this.closed {
                    return;
                }
                this.read_filter_file(path, cx);
            },
        ));
    }

    fn read_filter_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.errors.filter_file = None;
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.filter_operation,
            move |cancellation| async move {
                op_host::read_bounded_text(&path, MAX_FILTER_FILE_BYTES, &cancellation).map_err(
                    |error| match error {
                        op_host::BoundedReadError::Cancelled => ManagementError::Cancelled,
                        other => ManagementError::failed(format!("{}: {other}", path.display())),
                    },
                )
            },
            |this, generation, result, cx| {
                match result {
                    Ok(json) => {
                        if !this.filter_operation.succeed(generation) {
                            return;
                        }
                        this.apply_filter_file(&json, cx);
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        if !this.filter_operation.fail(generation, kind) {
                            return;
                        }
                        this.errors.filter_file = (kind != LanceErrorKind::Cancelled)
                            .then_some(FilterFileError::Read(error));
                    }
                }
                cx.notify();
            },
        );
    }

    /// Applies a saved filter: its columns go onto the form, its filter onto
    /// the gallery, and the gallery is reloaded because the columns changed.
    pub(super) fn apply_filter_file(&mut self, json: &str, cx: &mut Context<Self>) {
        let applied = ReviewFilter::parse(json)
            .map_err(FilterFileError::Parse)
            .and_then(|filter| {
                let schema = self
                    .schema
                    .as_ref()
                    .ok_or(FilterFileError::SchemaNotLoaded)?;
                let sources = source_candidates(schema);
                if !schema.id_columns.contains(&filter.id_column)
                    || !sources.contains(&filter.source_column.as_str())
                {
                    return Err(FilterFileError::ColumnsMissing);
                }
                Ok(filter)
            });
        match applied {
            Ok(filter) => {
                let other_table = filter.table != self.table;
                filter.apply_to(&mut self.form);
                self.filter = filter.gallery_filter();
                self.controls_dirty = true;
                self.errors.filter_file = None;
                self.status = Some(if other_table {
                    "lance.media.filter_imported_other_table"
                } else {
                    "lance.media.filter_imported"
                });
                self.load_gallery(cx);
            }
            Err(error) => self.errors.filter_file = Some(error),
        }
    }
}

/// The reusable filter is saved next to the manifest it belongs to.
pub(super) fn filter_path_for(manifest: &Path) -> PathBuf {
    let stem = manifest
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("media-review");
    manifest.with_file_name(format!("{stem}-filter.json"))
}
