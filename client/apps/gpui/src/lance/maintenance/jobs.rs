//! The maintenance job list: every commit and cleanup this panel started,
//! with a text status, a cancel request while it is live, and what closing
//! SQLLY means for it.

use std::time::Duration;

use sqlly_lance::jobs::MaintenanceJob;

use super::jobs_model::{self, JobOutcome, StatusTone};
use super::render::section_title;
use super::*;
use crate::lance::view_support::WholePointSize as _;

const POLL_INTERVAL: Duration = Duration::from_millis(400);

impl LanceMaintenanceView {
    /// Re-reads the job list and keeps polling while any job is live, so
    /// running and cancel-requested states show up as they happen.
    pub(super) fn refresh_jobs(&mut self, cx: &mut Context<Self>) {
        self.jobs = self.backend.jobs();
        cx.notify();
        if self.closed || self.job_poll.is_some() || !jobs_model::any_live(&self.jobs) {
            return;
        }
        self.job_poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let keep_polling = this
                    .update(cx, |this, cx| {
                        let jobs = this.backend.jobs();
                        if jobs != this.jobs {
                            this.jobs = jobs;
                            cx.notify();
                        }
                        let live = !this.closed && jobs_model::any_live(&this.jobs);
                        if !live {
                            this.job_poll = None;
                        }
                        live
                    })
                    .unwrap_or(false);
                if !keep_polling {
                    break;
                }
            }
        }));
    }

    fn cancel_job(&mut self, job_id: u64, cx: &mut Context<Self>) {
        match self.backend.request_cancel(job_id) {
            Ok(_) => self.errors.job_cancel = None,
            Err(error) => self.errors.job_cancel = Some(error),
        }
        self.refresh_jobs(cx);
    }

    pub(super) fn render_jobs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .p(px(Theme::scaled(12.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(6.0)))
            .child(section_title("lance.maintenance.jobs_title"));
        if self.jobs.is_empty() {
            return card
                .child(note_text("lance.maintenance.jobs_empty"))
                .into_any_element();
        }
        if jobs_model::remote_jobs_outlive_panel(&self.jobs) {
            card = card.child(warning_text(crate::localization::text(
                "lance.maintenance.jobs_remote_note",
            )));
        }
        let rows = self
            .jobs
            .iter()
            .map(|job| self.render_job(job, cx))
            .collect::<Vec<_>>();
        card = card.children(rows);
        if let Some(error) = &self.errors.job_cancel {
            card = card.child(error_text(management_error_message(error)));
        }
        card.into_any_element()
    }

    fn render_job(&self, job: &MaintenanceJob, cx: &mut Context<Self>) -> AnyElement {
        let status = crate::localization::text(jobs_model::status_key(job.status));
        let color = match jobs_model::status_tone(job.status) {
            StatusTone::Neutral => Theme::text_dim(),
            StatusTone::Active => Theme::info(),
            StatusTone::Success => Theme::success(),
            StatusTone::Warning => Theme::warning(),
            StatusTone::Error => Theme::error(),
        };
        let summary = crate::localization::format(
            "lance.maintenance.job_summary",
            &[
                ("id", &job.id.to_string()),
                (
                    "operation",
                    &crate::localization::text(jobs_model::operation_key(&job.operation)),
                ),
                ("table", &job.target.table),
                (
                    "queued",
                    &job.created_at
                        .with_timezone(&chrono::Local)
                        .format("%H:%M:%S")
                        .to_string(),
                ),
            ],
        );
        let job_id = job.id;
        let header = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(
                div()
                    .text_color(color)
                    .font_weight(gpui::FontWeight::BOLD)
                    .child(status),
            )
            .child(div().flex_1().min_w_0().child(summary))
            .children(jobs_model::can_request_cancel(job).then(|| {
                Button::new(("maintenance-job-cancel", job_id))
                    .small_whole()
                    .label(crate::localization::text(
                        "lance.maintenance.job_cancel_button",
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| this.cancel_job(job_id, cx)))
            }));
        let detail = match jobs_model::outcome(job) {
            JobOutcome::CatalogVersion { previous, new } => {
                let version = |value: Option<u64>| {
                    value.map_or_else(|| "—".to_owned(), |version| version.to_string())
                };
                Some(note(crate::localization::format(
                    "lance.maintenance.job_outcome_catalog",
                    &[("previous", &version(previous)), ("new", &version(new))],
                )))
            }
            JobOutcome::Cleanup {
                removed_versions,
                removed_bytes,
                planned_versions,
            } => Some(note(crate::localization::format(
                "lance.maintenance.job_outcome_cleanup",
                &[
                    ("removed", &crate::localization::count(removed_versions)),
                    ("bytes", &crate::lance::view_support::bytes(removed_bytes)),
                    ("planned", &crate::localization::count(planned_versions)),
                ],
            ))),
            JobOutcome::Error(error) => Some(error_text(error)),
            JobOutcome::None => None,
        };
        let live_note =
            (!job.status.is_finished()).then(|| note_text(jobs_model::cancel_note_key(job.cancel)));
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .py(px(Theme::scaled(4.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(header)
            .children(detail)
            .children(live_note)
            .into_any_element()
    }
}
