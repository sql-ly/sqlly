//! Ranked statements.

use gpui::prelude::*;
use gpui::{AnyElement, Context, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Selectable as _, Sizable as _};
use sqlly_services::tool_read::ReadError;
use sqlly_services::workload::period::{Top, top};
use sqlly_services::workload::snapshot::{RankBy, Ranked, order};
use sqlly_services::workload::stats::StatsError;

use super::super::kit::{self, Load};
use super::{
    Answer, WorkloadView, grid_box, loaded, notes, number_cell, picked, row_of_buttons,
    statement_text, table, text_cell, words,
};
use crate::localization::{format, text};
use crate::theme::Theme;

impl WorkloadView {
    pub(super) fn read_top(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target() else { return };
        let (store, span) = (self.store(), self.span);
        self.top = Load::Loading;
        self.top_grid = None;
        self.top_work = Some(self.run_on(
            target,
            false,
            cx,
            move |target, cancel| async move {
                match top(&target, store.as_ref(), span, &cancel).await {
                    Err(StatsError::Read(error)) => Err(error),
                    answer => Ok(answer),
                }
            },
            |this, result: Result<Answer<Top>, ReadError>, cx| {
                this.top = match result {
                    Ok(answer) => Load::Ready(answer),
                    Err(error) => Load::Error(error),
                };
                this.rank_top(cx);
            },
        ));
    }

    /// Sort by the chosen figure and rebuild the grid.
    fn rank_top(&mut self, cx: &mut Context<Self>) {
        let by = self.by;
        if let Load::Ready(Ok(top)) = &mut self.top {
            order(&mut top.ranking.statements, by);
            let rows = top.ranking.statements.iter().map(row).collect();
            self.top_grid = kit::grid(&table(&COLUMNS, rows), cx);
        }
    }

    fn picked_top(&self, cx: &Context<Self>) -> Option<Ranked> {
        let Load::Ready(Ok(top)) = &self.top else {
            return None;
        };
        picked(self.top_grid.as_ref(), &top.ranking.statements, cx).cloned()
    }

    pub(super) fn render_top(&self, cx: &mut Context<Self>) -> AnyElement {
        let rankings = RankBy::ALL
            .into_iter()
            .enumerate()
            .map(|(index, by)| {
                Button::new(("workload-by", index))
                    .small()
                    .label(words::rank_by(by))
                    .selected(self.by == by)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.by = by;
                        this.rank_top(cx);
                        cx.notify();
                    }))
            })
            .collect::<Vec<_>>();
        let actions = row_of_buttons()
            .child(
                Button::new("workload-show-plan")
                    .small()
                    .primary()
                    .label(text("workbench.workload.show_plan"))
                    .on_click(cx.listener(|this, _, _, cx| match this.picked_top(cx) {
                        Some(statement) => this.show_plan(statement, cx),
                        None => this.ask_for_a_row(cx),
                    })),
            )
            .child(
                Button::new("workload-open-text")
                    .small()
                    .label(text("workbench.workload.open_in_editor"))
                    .on_click(cx.listener(|this, _, _, cx| match this.picked_top(cx) {
                        Some(statement) => this.open_statement(&statement, cx),
                        None => this.ask_for_a_row(cx),
                    })),
            );
        let grid = self.top_grid.clone();
        loaded(&self.top, "workbench.workload.top_hint", |top| {
            let empty = top.ranking.statements.is_empty();
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(8.0)))
                .child(words::window(&top.ranking.window))
                .child(row_of_buttons().children(rankings))
                .when(empty, |d| d.child(text("workbench.workload.top_empty")))
                .when(!empty, |d| d.child(actions).child(grid_box(grid.as_ref())))
                .child(notes(caveats(top)))
                .into_any_element()
        })
    }

    pub(super) fn ask_for_a_row(&mut self, cx: &mut Context<Self>) {
        self.notice = Some(text("workbench.workload.select_a_row"));
        cx.notify();
    }

    pub(super) fn open_statement(&mut self, statement: &Ranked, cx: &mut Context<Self>) {
        match statement_text(statement) {
            Some(sql) => self.open_text(text("workbench.workload.statement_title"), sql, cx),
            None => self.notice = Some(text("workbench.workload.plan_text_hidden")),
        }
        cx.notify();
    }
}

const COLUMNS: [(&str, &str); 10] = [
    ("workbench.workload.col_statement", "nvarchar"),
    ("workbench.workload.col_total_ms", "float"),
    ("workbench.workload.col_share", "float"),
    ("workbench.workload.col_calls", "float"),
    ("workbench.workload.col_mean_ms", "float"),
    ("workbench.workload.col_rows", "float"),
    ("workbench.workload.col_cache_hit", "float"),
    ("workbench.workload.col_database", "nvarchar"),
    ("workbench.workload.col_user", "nvarchar"),
    ("workbench.workload.col_note", "nvarchar"),
];

fn row(statement: &Ranked) -> Vec<sqlly_core::CellValue> {
    let c = &statement.counters;
    let hidden = text("workbench.workload.hidden_statement");
    let note = if statement.restarted {
        Some(text("workbench.workload.note_restarted"))
    } else if statement.maybe_earlier {
        Some(text("workbench.workload.note_maybe_earlier"))
    } else {
        None
    };
    vec![
        text_cell(Some(statement.text.as_deref().unwrap_or(&hidden))),
        number_cell(Some(c.total_ms)),
        number_cell(Some(statement.share * 100.0)),
        number_cell(Some(c.calls)),
        number_cell(c.mean_ms()),
        number_cell(c.rows),
        number_cell(c.cache_hit().map(|hit| hit * 100.0)),
        text_cell(statement.database.as_deref()),
        text_cell(statement.user.as_deref()),
        text_cell(note.as_deref()),
    ]
}

/// What the ranking leaves out, one line each.
fn caveats(top: &Top) -> Vec<String> {
    let ranking = &top.ranking;
    let mut lines = vec![format(
        "workbench.workload.source",
        &[("source", ranking.source.name())],
    )];
    if ranking.reset {
        lines.push(text("workbench.workload.caveat_reset"));
    }
    if top.short_history {
        lines.push(text("workbench.workload.caveat_short_history"));
    }
    if ranking.truncated {
        lines.push(format(
            "workbench.workload.caveat_truncated",
            &[("count", sqlly_services::workload::stats::STATEMENT_CAP)],
        ));
    }
    if ranking.hidden > 0 {
        lines.push(format(
            "workbench.workload.caveat_hidden",
            &[("count", ranking.hidden)],
        ));
    }
    if ranking.evicted.is_some() || ranking.unnamed_ms.is_some() {
        lines.push(text("workbench.workload.caveat_evicted"));
    }
    if ranking
        .statements
        .iter()
        .all(|s| s.counters.cache_hit().is_none())
        && !ranking.statements.is_empty()
    {
        lines.push(text("workbench.workload.caveat_no_cache_hit"));
    }
    if let Some(error) = &top.save_error {
        lines.push(format(
            "workbench.workload.caveat_not_saved",
            &[("reason", error)],
        ));
    }
    lines
}
