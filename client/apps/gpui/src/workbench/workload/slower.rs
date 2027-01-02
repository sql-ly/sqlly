//! Statements that take longer than they did.

use gpui::prelude::*;
use gpui::{AnyElement, Context, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_services::tool_read::ReadError;
use sqlly_services::workload::period::{Comparison, compare};
use sqlly_services::workload::regression::Slower;
use sqlly_services::workload::snapshot::Ranked;
use sqlly_services::workload::stats::StatsError;

use super::super::kit::{self, Load};
use super::{
    Answer, WorkloadView, grid_box, loaded, notes, number_cell, picked, row_of_buttons, table,
    text_cell, words,
};
use crate::localization::{format, text};
use crate::theme::Theme;

const COLUMNS: [(&str, &str); 9] = [
    ("workbench.workload.col_statement", "nvarchar"),
    ("workbench.workload.col_mean_before", "float"),
    ("workbench.workload.col_mean_now", "float"),
    ("workbench.workload.col_times_slower", "float"),
    ("workbench.workload.col_rows_before", "float"),
    ("workbench.workload.col_rows_now", "float"),
    ("workbench.workload.col_calls", "float"),
    ("workbench.workload.col_extra_ms", "float"),
    ("workbench.workload.col_plan", "nvarchar"),
];

impl WorkloadView {
    pub(super) fn read_slower(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target() else { return };
        let (store, span) = (self.store(), self.span);
        self.slower = Load::Loading;
        self.slower_grid = None;
        self.slower_work = Some(self.run_on(
            target,
            false,
            cx,
            move |target, cancel| async move {
                match compare(&target, store.as_ref(), span, &cancel).await {
                    Err(StatsError::Read(error)) => Err(error),
                    answer => Ok(answer),
                }
            },
            |this, result: Result<Answer<Comparison>, ReadError>, cx| {
                if let Ok(Ok(Comparison::Ready { slower, .. })) = &result {
                    let rows = slower.iter().map(row).collect();
                    this.slower_grid = kit::grid(&table(&COLUMNS, rows), cx);
                }
                this.slower = match result {
                    Ok(answer) => Load::Ready(answer),
                    Err(error) => Load::Error(error),
                };
            },
        ));
    }

    fn picked_slower(&self, cx: &Context<Self>) -> Option<Ranked> {
        let Load::Ready(Ok(Comparison::Ready { slower, .. })) = &self.slower else {
            return None;
        };
        picked(self.slower_grid.as_ref(), slower, cx).map(|s| s.now.clone())
    }

    pub(super) fn render_slower(&self, cx: &mut Context<Self>) -> AnyElement {
        let show_plan = Button::new("workload-slower-plan")
            .small()
            .primary()
            .label(text("workbench.workload.show_plan"))
            .on_click(cx.listener(|this, _, _, cx| match this.picked_slower(cx) {
                Some(statement) => this.show_plan(statement, cx),
                None => this.ask_for_a_row(cx),
            }));
        let grid = self.slower_grid.clone();
        loaded(
            &self.slower,
            "workbench.workload.slower_hint",
            |comparison| match comparison {
                Comparison::NeedsHistory(count) => notes(vec![format(
                    "workbench.workload.slower_needs_history",
                    &[("count", count)],
                )]),
                Comparison::Ready {
                    before,
                    after,
                    slower,
                    reset,
                } => {
                    let mut lines = vec![
                        format(
                            "workbench.workload.slower_now",
                            &[("window", words::window(after))],
                        ),
                        format(
                            "workbench.workload.slower_before",
                            &[("window", words::window(before))],
                        ),
                    ];
                    if *reset {
                        lines.push(text("workbench.workload.caveat_reset"));
                    }
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(8.0)))
                        .child(notes(lines))
                        .when(slower.is_empty(), |d| {
                            d.child(text("workbench.workload.slower_none"))
                        })
                        .when(!slower.is_empty(), |d| {
                            d.child(row_of_buttons().child(show_plan))
                                .child(grid_box(grid.as_ref()))
                                .child(notes(vec![text("workbench.workload.slower_not_cause")]))
                        })
                        .into_any_element()
                }
            },
        )
    }
}

fn row(slower: &Slower) -> Vec<sqlly_core::CellValue> {
    let hidden = text("workbench.workload.hidden_statement");
    vec![
        text_cell(Some(slower.now.text.as_deref().unwrap_or(&hidden))),
        number_cell(slower.before.mean_ms()),
        number_cell(slower.now.counters.mean_ms()),
        number_cell(Some(slower.ratio)),
        number_cell(slower.before.rows_per_call()),
        number_cell(slower.now.counters.rows_per_call()),
        number_cell(Some(slower.now.counters.calls)),
        number_cell(Some(slower.extra_ms)),
        text_cell(Some(&words::plan_knowledge(slower.plan))),
    ]
}
