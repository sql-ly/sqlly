//! Retained-version cleanup: plan a dry run, show what it would remove and
//! what stays protected, then run it as a job once the table name is typed.

use crate::lance::view_support::beside_inputs;
use crate::lance::view_support::{DisabledWhy as _, reason, writes_off_key};
use sqlly_lance::history::{CleanupPlan, HistoryLossNotice};
use sqlly_lance::jobs::{JobReceipt, JobStatus, MaintenanceJob, MaintenanceOperation};

use super::cleanup_model::retention_value;
use super::render::section_title;
use super::*;
use sqlly_lance::history::CleanupRetention;

const SELECTED_VERSIONS_SHOWN: usize = 40;
const LISTED_REFS: usize = 20;

impl LanceMaintenanceView {
    pub(super) fn drop_cleanup_review(&mut self) {
        self.cleanup_validation = None;
        if self.cleanup_review.take().is_some() {
            self.controls_dirty = true;
        }
    }

    fn plan_cleanup(&mut self, cx: &mut Context<Self>) {
        let retention = match self
            .cleanup_form
            .retention(self.can_write, self.historical())
        {
            Ok(retention) => retention,
            Err(validation) => {
                self.cleanup_validation = Some(validation);
                cx.notify();
                return;
            }
        };
        self.drop_cleanup_review();
        let backend = self.backend.clone();
        let request = sqlly_lance::history::CleanupRequest::new(self.table.clone(), retention);
        self.spawn_operation(
            |this| &mut this.operations.cleanup_plan,
            move |cancellation| async move { backend.plan_cleanup(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(plan) => {
                        if !this.operations.cleanup_plan.succeed(generation) {
                            return;
                        }
                        this.errors.cleanup_plan = None;
                        this.head = Some(plan.observed_head_version);
                        this.cleanup_review = Some(CleanupReview::new(plan));
                        this.controls_dirty = true;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.cleanup_plan,
                            &mut this.operations.cleanup_plan,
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

    pub(super) fn execute_cleanup(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.operations.writing() {
            return;
        }
        let Some(review) = self.cleanup_review.clone() else {
            self.cleanup_validation = Some(CleanupValidation::PlanRequired);
            cx.notify();
            return;
        };
        let confirmation = match review.confirmation(self.can_write, self.historical(), self.head) {
            Ok(confirmation) => confirmation,
            Err(validation) => {
                self.cleanup_validation = Some(validation);
                cx.notify();
                return;
            }
        };
        self.cleanup_validation = None;
        let job = self.backend.enqueue(
            &self.table,
            MaintenanceOperation::VersionCleanup {
                retention: review.plan.retention.clone(),
            },
        );
        self.refresh_jobs(cx);
        let backend = self.backend.clone();
        self.spawn_operation(
            |this| &mut this.operations.cleanup_run,
            move |cancellation| async move {
                backend
                    .run_cleanup_job(job.id, confirmation, cancellation)
                    .await
            },
            |this, generation, result, cx| {
                this.refresh_jobs(cx);
                match result {
                    Ok(job) => {
                        if this.operations.cleanup_run.succeed(generation) {
                            // A plan runs at most once.
                            this.drop_cleanup_review();
                            this.apply_cleanup_job(job, cx);
                        }
                    }
                    Err(error) => {
                        if Self::fail(
                            &mut this.errors.cleanup_run,
                            &mut this.operations.cleanup_run,
                            generation,
                            error,
                        ) {
                            this.drop_cleanup_review();
                            cx.notify();
                        }
                    }
                }
            },
            cx,
        );
    }

    fn apply_cleanup_job(&mut self, job: MaintenanceJob, cx: &mut Context<Self>) {
        match (job.status, job.receipt) {
            (JobStatus::Succeeded, Some(JobReceipt::Cleanup(receipt))) => {
                self.errors.cleanup_run = None;
                self.status = Some("lance.maintenance.cleanup_done");
                cx.emit(MaintenanceEvent::VersionsCleaned(receipt));
            }
            (JobStatus::Unknown, _) => {
                self.status = Some("lance.maintenance.job_outcome_unknown");
            }
            _ => {
                self.errors.cleanup_run = job.error.map(ManagementError::failed);
            }
        }
    }

    pub(super) fn render_cleanup(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let card = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(12.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(6.0)))
            .child(section_title("lance.maintenance.cleanup_title"));
        if let Some(notice) = self.support.version_cleanup.notice() {
            return card
                .child(note_text(notice.key()))
                .children(self.support.version_cleanup.reason.clone().map(note))
                .into_any_element();
        }
        let busy = self.operations.cleanup_plan.is_active() || self.operations.writing();
        let mut card = card
            .child(note_text("lance.maintenance.cleanup_intro"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(12.0)))
                    .child(field(
                        "lance.maintenance.cleanup_mode_label",
                        // Wide enough for the longest mode in the current language.
                        Select::new(&self.controls.cleanup_mode_select)
                            .w(crate::lance::view_support::select_width(
                                super::cleanup_model::RetentionMode::ALL
                                    .map(|mode| crate::localization::text(mode.key())),
                                170.0,
                                420.0,
                            ))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        self.cleanup_form.mode.value_label_key(),
                        // Sized for a number, not the one-word label above it.
                        Input::new(&self.controls.cleanup_value_input)
                            .w(px(Theme::scaled(96.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("maintenance-cleanup-plan")
                            .primary()
                            .disabled_why(
                                reason(busy, "lance.disabled_reason.busy")
                                    .or_else(|| reason(!self.can_write, writes_off_key(self.cloud)))
                                    .or_else(|| {
                                        reason(
                                            self.historical(),
                                            "lance.disabled_reason.historical",
                                        )
                                    }),
                            )
                            .label(crate::localization::text(
                                "lance.maintenance.cleanup_plan_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.plan_cleanup(cx))),
                    )),
            );
        if self.operations.cleanup_plan.is_active() {
            card = card.child(note_text("lance.maintenance.cleanup_planning"));
        }
        if let Some(review) = self.cleanup_review.as_ref() {
            card = card.child(self.render_cleanup_plan(review, cx));
        }
        if let Some(validation) = self.cleanup_validation {
            card = card.child(warning_text(cleanup_validation_text(validation)));
        }
        for (error, key) in [
            (
                &self.errors.cleanup_plan,
                "lance.maintenance.cleanup_plan_failed",
            ),
            (
                &self.errors.cleanup_run,
                "lance.maintenance.cleanup_run_failed",
            ),
        ] {
            if let Some(error) = error {
                card = card.child(error_text(format!(
                    "{} {}",
                    crate::localization::text(key),
                    management_error_message(error)
                )));
            }
        }
        card.into_any_element()
    }

    fn render_cleanup_plan(&self, review: &CleanupReview, cx: &mut Context<Self>) -> AnyElement {
        let plan = &review.plan;
        let running = self.operations.cleanup_run.is_active();
        let can_execute = review
            .confirmation(self.can_write, self.historical(), self.head)
            .is_ok()
            && !running;
        let value = retention_value(&plan.retention);
        let retention = match plan.retention {
            CleanupRetention::OlderThan(_) => crate::localization::format(
                "lance.maintenance.cleanup_retention_older_than",
                &[("value", &value)],
            ),
            CleanupRetention::KeepLatest(_) => crate::localization::format(
                "lance.maintenance.cleanup_retention_keep_latest",
                &[("value", &value)],
            ),
            CleanupRetention::BeforeVersion(_) => crate::localization::format(
                "lance.maintenance.cleanup_retention_before_version",
                &[("value", &value)],
            ),
        };
        let (selected, more) = review.selected_versions_label(SELECTED_VERSIONS_SHOWN);
        let mut rows: Vec<AnyElement> = vec![
            section_title("lance.maintenance.cleanup_plan_label"),
            note(retention),
            note(crate::localization::format(
                "lance.maintenance.cleanup_head",
                &[("version", &plan.observed_head_version.to_string())],
            )),
            note(if plan.versions_selected_by_policy.is_empty() {
                crate::localization::text("lance.maintenance.cleanup_selected_none")
            } else {
                crate::localization::format(
                    "lance.maintenance.cleanup_selected",
                    &[
                        (
                            "count",
                            &crate::localization::count(plan.versions_selected_by_policy.len()),
                        ),
                        ("versions", &selected),
                    ],
                )
            }),
            note_text("lance.maintenance.cleanup_selected_caveat"),
            note(dry_run_text(plan)),
        ];
        if more > 0 {
            rows.insert(
                4,
                note(crate::localization::format(
                    "lance.maintenance.cleanup_selected_more",
                    &[("more", &crate::localization::count(more))],
                )),
            );
        }
        rows.push(note(if plan.protected_tags.is_empty() {
            crate::localization::text("lance.maintenance.cleanup_tags_none")
        } else {
            let tags = plan
                .protected_tags
                .iter()
                .take(LISTED_REFS)
                .map(|tag| format!("{} → {}", tag.name, tag.version))
                .collect::<Vec<_>>()
                .join(", ");
            crate::localization::format("lance.maintenance.cleanup_tags", &[("tags", &tags)])
        }));
        if !plan.branch_references.is_empty() {
            let branches = plan
                .branch_references
                .iter()
                .take(LISTED_REFS)
                .map(|branch| format!("{} → {}", branch.branch, branch.referenced_version))
                .collect::<Vec<_>>()
                .join(", ");
            rows.push(note(crate::localization::format(
                "lance.maintenance.cleanup_branches",
                &[("branches", &branches)],
            )));
        }
        if plan.candidates_truncated {
            rows.push(note_text("lance.maintenance.cleanup_candidates_truncated"));
        }
        for warning in &plan.engine_warnings {
            rows.push(warning_text(crate::localization::format(
                "lance.maintenance.cleanup_engine_warning",
                &[("warning", warning)],
            )));
        }
        rows.push(warning_text(crate::localization::text(history_loss_key(
            plan.history_loss,
        ))));
        rows.push(field(
            "lance.maintenance.cleanup_confirm_label",
            Input::new(&self.controls.cleanup_name_input)
                .disabled(running)
                .into_any_element(),
        ));
        rows.push(note(crate::localization::format(
            "lance.maintenance.cleanup_confirm_hint",
            &[("table", &plan.table)],
        )));
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(danger_style(
                    Button::new("maintenance-cleanup-run")
                        .label(crate::localization::text(
                            "lance.maintenance.cleanup_run_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.execute_cleanup(cx))),
                    can_execute,
                ))
                .child(
                    Button::new("maintenance-cleanup-discard")
                        .disabled_why(reason(running, "lance.disabled_reason.busy"))
                        .label(crate::localization::text(
                            "lance.maintenance.cleanup_discard_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drop_cleanup_review();
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
        if running {
            rows.push(note_text("lance.maintenance.cleanup_running"));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .pt(px(Theme::scaled(8.0)))
            .border_t_1()
            .border_color(Theme::border())
            .children(rows)
            .into_any_element()
    }
}

fn history_loss_key(notice: HistoryLossNotice) -> &'static str {
    match notice {
        HistoryLossNotice::RemovedVersionsCannotBeCheckedOutOrRestored => {
            "lance.maintenance.cleanup_history_loss"
        }
    }
}

fn dry_run_text(plan: &CleanupPlan) -> String {
    let counts = &plan.dry_run;
    crate::localization::format(
        "lance.maintenance.cleanup_dry_run",
        &[
            ("versions", &crate::localization::count(counts.versions)),
            ("bytes", &crate::lance::view_support::bytes(counts.bytes)),
            ("data_files", &crate::localization::count(counts.data_files)),
            (
                "index_files",
                &crate::localization::count(counts.index_files),
            ),
            (
                "other_files",
                &(counts.transaction_files + counts.deletion_files).to_string(),
            ),
        ],
    )
}

fn cleanup_validation_text(validation: CleanupValidation) -> String {
    if let CleanupValidation::StaleHead { planned, current } = validation {
        return crate::localization::format(
            "lance.maintenance.cleanup_validation_stale_head",
            &[
                ("planned", &crate::localization::count(planned)),
                ("current", &current.to_string()),
            ],
        );
    }
    validation
        .key()
        .map(crate::localization::text)
        .unwrap_or_default()
}
