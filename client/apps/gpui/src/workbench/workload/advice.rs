//! Index advice for the ranked statements together.

use std::collections::BTreeMap;

use gpui::prelude::*;
use gpui::{AnyElement, Context, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_core::CellValue;
use sqlly_services::tool_read::ReadError;
use sqlly_services::workload::advisor::{Advice, Basis, Candidate, Overlap, advise};
use sqlly_services::workload::period::top;
use sqlly_services::workload::stats::StatsError;

use super::super::kit::{self, Load};
use super::{
    Answer, WorkloadView, grid_box, hint, loaded, notes, number_cell, picked, row_of_buttons,
    table, text_cell, words,
};
use crate::localization::{format, text};
use crate::theme::Theme;

const COLUMNS: [(&str, &str); 9] = [
    ("workbench.workload.col_table", "nvarchar"),
    ("workbench.workload.col_key", "nvarchar"),
    ("workbench.workload.col_include", "nvarchar"),
    ("workbench.workload.col_basis", "nvarchar"),
    ("workbench.workload.col_statements", "int"),
    ("workbench.workload.col_time_touched", "float"),
    ("workbench.workload.col_writes", "float"),
    ("workbench.workload.col_indexes_now", "int"),
    ("workbench.workload.col_overlap", "nvarchar"),
];

impl WorkloadView {
    pub(super) fn read_advice(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target() else { return };
        if !target.engine.has_indexes_and_locks() {
            return;
        }
        let (store, span) = (self.store(), self.span);
        self.advice = Load::Loading;
        self.advice_grid = None;
        self.advice_work = Some(self.run_on(
            target,
            false,
            cx,
            move |target, cancel| async move {
                let top = match top(&target, store.as_ref(), span, &cancel).await {
                    Ok(top) => top,
                    Err(StatsError::Read(error)) => return Err(error),
                    Err(missing) => return Ok(Err(missing)),
                };
                advise(&target, &top.ranking, &cancel).await.map(Ok)
            },
            |this, result: Result<Answer<Advice>, ReadError>, cx| {
                if let Ok(Ok(advice)) = &result {
                    let rows = advice.candidates.iter().map(row).collect();
                    this.advice_grid = kit::grid(&table(&COLUMNS, rows), cx);
                }
                this.advice = match result {
                    Ok(answer) => Load::Ready(answer),
                    Err(error) => Load::Error(error),
                };
            },
        ));
    }

    fn picked_script(&self, cx: &Context<Self>) -> Option<String> {
        let Load::Ready(Ok(advice)) = &self.advice else {
            return None;
        };
        picked(self.advice_grid.as_ref(), &advice.candidates, cx).map(|c| c.script.clone())
    }

    pub(super) fn render_advice(&self, cx: &mut Context<Self>) -> AnyElement {
        if self
            .target()
            .is_some_and(|target| !target.engine.has_indexes_and_locks())
        {
            return hint("workbench.workload.advice_unsupported");
        }
        let open = Button::new("workload-index-script")
            .small()
            .primary()
            .label(text("workbench.workload.open_script"))
            .on_click(cx.listener(|this, _, _, cx| match this.picked_script(cx) {
                Some(script) => {
                    this.open_text(text("workbench.workload.index_title"), script, cx);
                }
                None => this.ask_for_a_row(cx),
            }));
        let grid = self.advice_grid.clone();
        loaded(&self.advice, "workbench.workload.advice_hint", |advice| {
            let none = advice.candidates.is_empty();
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(8.0)))
                .child(format(
                    "workbench.workload.advice_covered",
                    &[
                        ("count", advice.planned.to_string()),
                        ("percent", format!("{:.0}", advice.covered * 100.0)),
                    ],
                ))
                .when(none, |d| d.child(text("workbench.workload.advice_none")))
                .when(!none, |d| {
                    d.child(row_of_buttons().child(open))
                        .child(grid_box(grid.as_ref()))
                })
                .child(notes(caveats(advice)))
                .into_any_element()
        })
    }
}

fn row(candidate: &Candidate) -> Vec<CellValue> {
    let key: Vec<String> = candidate
        .key
        .iter()
        .map(|name| {
            if candidate.descending.contains(name) {
                format!("{name} DESC")
            } else {
                name.clone()
            }
        })
        .collect();
    let overlaps: Vec<String> = candidate
        .overlaps
        .iter()
        .map(|overlap| match overlap {
            Overlap::Replaces(name) => {
                format("workbench.workload.overlap_replaces", &[("index", name)])
            }
            Overlap::SharesFirstColumn(name) => {
                format("workbench.workload.overlap_shares", &[("index", name)])
            }
        })
        .collect();
    vec![
        text_cell(Some(&format!("{}.{}", candidate.schema, candidate.table))),
        text_cell(Some(&key.join(", "))),
        text_cell(Some(&candidate.include.join(", "))),
        text_cell(Some(&basis(&candidate.basis))),
        CellValue::I64(candidate.statements.len() as i64),
        number_cell(Some(candidate.time_ms)),
        number_cell(candidate.writes),
        CellValue::I64(candidate.existing as i64),
        text_cell(Some(&overlaps.join("; "))),
    ]
}

fn basis(basis: &Basis) -> String {
    match basis {
        Basis::Candidate => text("workbench.workload.basis_candidate"),
        // Within a percent the planner has no use for it.
        Basis::Planner { before, after } if *after >= before * 0.99 => {
            text("workbench.workload.basis_planner_no_use")
        }
        Basis::Planner { before, after } => format(
            "workbench.workload.basis_planner",
            &[("percent", format!("{:.0}", (1.0 - after / before) * 100.0))],
        ),
        Basis::Server {
            impact_percent,
            uses,
        } => format(
            "workbench.workload.basis_server",
            &[
                ("percent", format!("{impact_percent:.0}")),
                ("count", format!("{uses:.0}")),
            ],
        ),
    }
}

fn caveats(advice: &Advice) -> Vec<String> {
    let mut lines = vec![
        text("workbench.workload.advice_not_a_promise"),
        text("workbench.workload.advice_write_cost"),
    ];
    // One line per reason, not one per statement.
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    for (_, error) in &advice.skipped {
        *reasons.entry(words::capture_error(error)).or_default() += 1;
    }
    for (reason, count) in reasons {
        lines.push(format(
            "workbench.workload.advice_skipped",
            &[("count", count.to_string()), ("reason", reason)],
        ));
    }
    if advice.catalog_truncated {
        lines.push(text("workbench.workload.advice_catalog_cut"));
    }
    if advice.hypopg_missing {
        lines.push(text("workbench.workload.advice_no_hypopg"));
    }
    if let Some(error) = &advice.costing_error {
        lines.push(format(
            "workbench.workload.advice_costing_failed",
            &[("reason", error)],
        ));
    }
    if let Some(error) = &advice.records_error {
        lines.push(format(
            "workbench.workload.advice_records_failed",
            &[("reason", error)],
        ));
    }
    lines
}
