//! Catalog actions: preview, approve and commit as a maintenance job, plus
//! the measured index build estimate.

use sqlly_lance::ddl::ApprovedCatalogAction;
use sqlly_lance::jobs::{JobReceipt, JobStatus, MaintenanceJob, MaintenanceOperation};

use super::super::management_backend::DetectedClass;
use super::*;

impl LanceMaintenanceView {
    /// Any edit to the form invalidates the preview and estimate built from
    /// it.
    pub(super) fn drop_review(&mut self) {
        self.estimate = None;
        self.validation = None;
        if self.review.take().is_some() {
            self.controls_dirty = true;
        }
    }

    /// Escape closes an open review when nothing is running.
    pub(super) fn dismiss_review(&mut self, cx: &mut Context<Self>) -> bool {
        if self.operations.writing() {
            return false;
        }
        if self.review.is_some() {
            self.cancel_review(cx);
            return true;
        }
        if self.cleanup_review.is_some() {
            self.drop_cleanup_review();
            cx.notify();
            return true;
        }
        false
    }

    pub(super) fn preview(&mut self, cx: &mut Context<Self>) {
        let intent =
            match self
                .form
                .intent(&self.table, self.schema.as_ref(), self.intent_context())
            {
                Ok(intent) => intent,
                Err(validation) => {
                    self.validation = Some(validation);
                    cx.notify();
                    return;
                }
            };
        self.validation = None;
        self.receipt = None;
        self.review = None;
        let backend = self.backend.clone();
        self.spawn_operation(
            |this| &mut this.operations.preview,
            move |cancellation| async move { backend.preview(intent, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(preview) => {
                        if !this.operations.preview.succeed(generation) {
                            return;
                        }
                        this.errors.preview = None;
                        this.status = Some("lance.maintenance.preview_ready");
                        this.review = Some(ApplyReview::new(preview));
                        this.controls_dirty = true;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.preview,
                            &mut this.operations.preview,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn cancel_review(&mut self, cx: &mut Context<Self>) {
        self.review = None;
        self.controls_dirty = true;
        cx.notify();
    }

    pub(super) fn set_approval(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Some(review) = self.review.as_mut() {
            review.one_time_approval = enabled;
        }
        cx.notify();
    }

    /// Queues the approved action as a job and runs it. The review is
    /// consumed either way: the engine accepts an approval only once.
    pub(super) fn commit(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.operations.writing() {
            return;
        }
        let Some(review) = self.review.clone() else {
            return;
        };
        if !review.can_commit() || !self.can_write || self.historical() {
            return;
        }
        let approval = ApprovedCatalogAction {
            preview_id: review.preview.preview_id,
            operation_hash: review.preview.operation_hash.clone(),
        };
        let job = self.backend.enqueue(
            &self.table,
            MaintenanceOperation::Catalog(review.preview.intent.clone()),
        );
        self.refresh_jobs(cx);
        let backend = self.backend.clone();
        self.spawn_operation(
            |this| &mut this.operations.commit,
            move |cancellation| async move {
                backend
                    .run_catalog_job(job.id, approval, cancellation)
                    .await
            },
            |this, generation, result, cx| {
                this.refresh_jobs(cx);
                match result {
                    Ok(job) => {
                        if !this.operations.commit.succeed(generation) {
                            return;
                        }
                        this.review = None;
                        this.controls_dirty = true;
                        this.apply_catalog_job(job, cx);
                    }
                    Err(error) => {
                        if Self::fail(
                            &mut this.errors.commit,
                            &mut this.operations.commit,
                            generation,
                            error,
                        ) {
                            this.review = None;
                            this.controls_dirty = true;
                            cx.notify();
                        }
                    }
                }
            },
            cx,
        );
    }

    fn apply_catalog_job(&mut self, job: MaintenanceJob, cx: &mut Context<Self>) {
        match (job.status, job.receipt) {
            (JobStatus::Succeeded, Some(JobReceipt::Catalog(receipt))) => {
                self.errors.commit = None;
                self.status = Some("lance.maintenance.committed");
                self.receipt = Some(receipt.clone());
                self.version = None;
                cx.emit(MaintenanceEvent::Committed(receipt));
            }
            (JobStatus::Unknown, _) => {
                // The engine may have committed; only a reload can tell.
                self.status = Some("lance.maintenance.job_outcome_unknown");
            }
            _ => {
                self.errors.commit = Some(job.error.map_or_else(
                    || {
                        ManagementError::detected(
                            DetectedClass::Failed,
                            "lance.maintenance.job_failed_without_detail",
                        )
                    },
                    ManagementError::failed,
                ));
            }
        }
        self.load(cx);
    }

    /// Times a real sample build of the index the form describes.
    pub(super) fn estimate(&mut self, cx: &mut Context<Self>) {
        if self.historical() {
            self.validation = Some(MaintenanceValidation::HistoricalCheckout);
            cx.notify();
            return;
        }
        let (column, spec) = match self.form.estimate_target(self.schema.as_ref()) {
            Ok(target) => target,
            Err(validation) => {
                self.validation = Some(validation);
                cx.notify();
                return;
            }
        };
        self.validation = None;
        self.estimate = None;
        let backend = self.backend.clone();
        let table = self.table.clone();
        self.spawn_operation(
            |this| &mut this.operations.estimate,
            move |cancellation| async move {
                backend
                    .estimate_index_build(&table, &column, spec, cancellation)
                    .await
            },
            |this, generation, result, cx| {
                match result {
                    Ok(estimate) => {
                        if !this.operations.estimate.succeed(generation) {
                            return;
                        }
                        this.errors.estimate = None;
                        this.estimate = Some(estimate);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.estimate,
                            &mut this.operations.estimate,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }
}
