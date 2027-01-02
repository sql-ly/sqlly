//! One statement's plan, in the app's own plan pane, with its history.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_services::tool_read::ReadError;
use sqlly_services::workload::capture::{
    CaptureError, Captured, Origin, capture, measurable, measure,
};
use sqlly_services::workload::snapshot::Ranked;
use sqlly_services::workload::store::{PlanRecord, remember};

use super::super::kit::{self, CancelOnDrop, Load};
use super::{Page, WorkloadView, hint, notes, row_of_buttons, words};
use crate::execution_plan_view::{ExecutionPlanView, ExecutionPlanViewEvent, PlanKind};
use crate::localization::{format, text};
use crate::theme::Theme;

#[derive(Default)]
pub(super) struct PlanState {
    pub statement: Option<Ranked>,
    load: Load<Result<Shown, CaptureError>>,
    /// Text waiting for the user's word before it is run.
    ask_measure: Option<String>,
    /// Dropping it stops the capture.
    _work: Option<CancelOnDrop>,
}

struct Shown {
    pane: Entity<ExecutionPlanView>,
    origin: Origin,
    /// Distinct plans known for the statement.
    known: usize,
    save_error: Option<String>,
}

/// What a capture brings back to the UI thread.
type Found = (String, Vec<PlanRecord>, Option<String>);

impl WorkloadView {
    pub(super) fn show_plan(&mut self, statement: Ranked, cx: &mut Context<Self>) {
        self.fetch_plan(statement, None, cx);
    }

    /// Get the plan; with `run`, by running that text once.
    fn fetch_plan(&mut self, statement: Ranked, run: Option<String>, cx: &mut Context<Self>) {
        let Some(target) = self.target() else { return };
        let store = self.store();
        self.page = Page::Plan;
        self.notice = None;
        let wanted = statement.clone();
        let work = self.run_on(
            target,
            false,
            cx,
            move |target, cancel| async move {
                let captured = match &run {
                    Some(sql) => measure(&target, &wanted, sql, &cancel).await,
                    None => capture(&target, &wanted, &cancel).await,
                };
                match captured {
                    Err(CaptureError::Read(ReadError::Cancelled)) => Err(ReadError::Cancelled),
                    Err(error) => Ok(Err(error)),
                    Ok(captured) => Ok(Ok(keep(store.as_ref(), &wanted, captured))),
                }
            },
            |this, result: Result<Result<Found, CaptureError>, ReadError>, cx| {
                this.plan.load = match result {
                    Err(error) => Load::Error(error),
                    Ok(Err(error)) => Load::Ready(Err(error)),
                    Ok(Ok(found)) => Load::Ready(Ok(this.install(found, cx))),
                };
            },
        );
        self.plan = PlanState {
            statement: Some(statement),
            load: Load::Loading,
            ask_measure: None,
            _work: Some(work),
        };
        cx.notify();
    }

    fn install(&mut self, found: Found, cx: &mut Context<Self>) -> Shown {
        let (sql, records, save_error) = found;
        let pane = cx.new(ExecutionPlanView::embedded);
        cx.subscribe(&pane, |this, _, event, cx| match event {
            ExecutionPlanViewEvent::OpenSqlInNewTab(sql) => {
                this.open_text(text("workbench.workload.statement_title"), sql.clone(), cx);
            }
            ExecutionPlanViewEvent::CaptureRequested(PlanKind::Actual) => this.offer_measure(cx),
            ExecutionPlanViewEvent::CaptureRequested(PlanKind::Estimated) => this.refresh(cx),
            // An embedded pane has no controls that send these.
            ExecutionPlanViewEvent::OpenPlanRequested
            | ExecutionPlanViewEvent::PastePlanRequested
            | ExecutionPlanViewEvent::GraphIndexAdvice(_)
            | ExecutionPlanViewEvent::AnalysisFinished { .. } => {}
        })
        .detach();
        let known = records.len();
        // The pane shows what it got last and compares it with the one
        // before.
        let recent = records.iter().take(8).rev().cloned().collect::<Vec<_>>();
        pane.update(cx, |pane, cx| {
            for record in recent {
                let kind = if record.origin == Origin::Measured {
                    PlanKind::Actual
                } else {
                    PlanKind::Estimated
                };
                pane.set_plans_with_schema(kind, sql.clone(), record.plans, None, cx);
            }
        });
        Shown {
            pane,
            origin: records.first().map_or(Origin::Estimated, |r| r.origin),
            known,
            save_error,
        }
    }

    fn offer_measure(&mut self, cx: &mut Context<Self>) {
        let (Some(target), Some(statement)) = (self.target(), &self.plan.statement) else {
            return;
        };
        match measurable(target.engine, target.profile.database_type, statement) {
            Ok(sql) => self.plan.ask_measure = Some(sql),
            Err(error) => self.notice = Some(words::capture_error(&error)),
        }
        cx.notify();
    }

    pub(super) fn render_plan(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let Some(statement) = &self.plan.statement else {
            return hint("workbench.workload.plan_hint");
        };
        let shown_text = statement
            .text
            .clone()
            .unwrap_or_else(|| text("workbench.workload.hidden_statement"));
        // A whole report's SQL would push the plan off the screen.
        let mut short: String = shown_text.chars().take(400).collect();
        if short.len() < shown_text.len() {
            short.push_str(" …");
        }
        let actions = row_of_buttons()
            .child(
                Button::new("workload-measure")
                    .small()
                    .label(text("workbench.workload.measure"))
                    .on_click(cx.listener(|this, _, _, cx| this.offer_measure(cx))),
            )
            .child(
                Button::new("workload-plan-open-text")
                    .small()
                    .label(text("workbench.workload.open_in_editor"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(statement) = this.plan.statement.clone() {
                            this.open_statement(&statement, cx);
                        }
                    })),
            );
        let body = match &self.plan.load {
            Load::Idle | Load::Loading => kit::loading(),
            Load::Error(error) => kit::error_block(error),
            Load::Ready(Err(CaptureError::Read(error))) => kit::error_block(error),
            Load::Ready(Err(error)) => div()
                .whitespace_normal()
                .text_color(Theme::warning())
                .child(words::capture_error(error))
                .into_any_element(),
            Load::Ready(Ok(shown)) => {
                let mut lines = vec![words::origin(shown.origin)];
                if shown.known > 1 {
                    lines.push(format(
                        "workbench.workload.plans_known",
                        &[("count", shown.known)],
                    ));
                }
                if let Some(error) = &shown.save_error {
                    lines.push(format(
                        "workbench.workload.caveat_not_saved",
                        &[("reason", error)],
                    ));
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .child(notes(lines))
                    .child(
                        div()
                            .w_full()
                            .h(px(s(640.0)))
                            .flex_shrink_0()
                            .border_1()
                            .border_color(Theme::border())
                            .child(shown.pane.clone()),
                    )
                    .into_any_element()
            }
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                div()
                    .w_full()
                    .whitespace_normal()
                    .font_family(Theme::editor_font_family())
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .child(short.split_whitespace().collect::<Vec<_>>().join(" ")),
            )
            .child(actions)
            .children(self.plan.ask_measure.is_some().then(|| self.render_ask(cx)))
            .child(body)
            .into_any_element()
    }

    fn render_ask(&self, cx: &mut Context<Self>) -> AnyElement {
        let connection = self
            .profile
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let question = format(
            "workbench.workload.measure_question",
            &[("connection", connection)],
        );
        let buttons = row_of_buttons()
            .child(
                Button::new("workload-measure-run")
                    .small()
                    .primary()
                    .label(text("workbench.workload.measure_run"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let sql = this.plan.ask_measure.take();
                        let statement = this.plan.statement.clone();
                        if let (Some(sql), Some(statement)) = (sql, statement) {
                            this.fetch_plan(statement, Some(sql), cx);
                        }
                    })),
            )
            .child(
                Button::new("workload-measure-cancel")
                    .small()
                    .label(text("workbench.workload.cancel"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.plan.ask_measure = None;
                        cx.notify();
                    })),
            );
        super::locks::question(question, buttons)
    }
}

/// Save the plans next to the ones already known, off the UI thread.
fn keep(
    store: Option<&sqlly_services::workload::store::Store>,
    statement: &Ranked,
    captured: Captured,
) -> Found {
    let (records, error) = remember(
        store,
        &statement.id,
        &captured,
        statement.counters.mean_ms(),
        chrono::Utc::now(),
    );
    (captured.sql, records, error)
}
