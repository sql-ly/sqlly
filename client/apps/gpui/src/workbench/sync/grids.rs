//! The figures of a dry run and of a receipt, as grids.

use gpui::App;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_services::sync_job::receipt::Receipt;
use sqlly_services::sync_job::run::{Action, Preview};
use sqlly_services::tool_read::ToolTable;

use super::Grid;
use crate::localization::{self, message, text};
use crate::workbench::kit;

fn columns(keys: &[&str]) -> Vec<ResultColumn> {
    let named = |key: &&str| ResultColumn {
        name: text(key),
        data_type: "text".into(),
        nullable: true,
    };
    keys.iter().map(named).collect()
}

fn word(text: impl Into<String>) -> CellValue {
    CellValue::String(text.into())
}

fn number(value: u64) -> CellValue {
    CellValue::I64(i64::try_from(value).unwrap_or(i64::MAX))
}

fn action_text(action: Action) -> String {
    match action {
        Action::Add => text("workbench.sync.action_add"),
        Action::Change => text("workbench.sync.action_change"),
        Action::Remove => text("workbench.sync.action_remove"),
    }
}

/// The figures of the dry run, then some rows of each table.
pub(super) fn preview_grids(seen: &Preview, cx: &mut App) -> Vec<(String, Grid)> {
    let counts = ToolTable {
        columns: columns(&[
            "workbench.sync.table_column",
            "workbench.sync.action_add",
            "workbench.sync.action_change",
            "workbench.sync.action_remove",
            "workbench.sync.unchanged_column",
            "workbench.sync.kept_column",
        ]),
        rows: seen
            .tables
            .iter()
            .map(|t| {
                let c = &t.counts;
                let numbers = [c.added, c.changed, c.removed, c.unchanged, c.kept];
                let mut row = vec![word(&t.target)];
                row.extend(numbers.map(number));
                row
            })
            .collect(),
        truncated: false,
    };
    let mut out = Vec::new();
    out.extend(kit::grid(&counts, cx).map(|grid| (text("workbench.sync.preview_title"), grid)));
    for table in seen.tables.iter().filter(|t| !t.samples.is_empty()) {
        let mut rows = Vec::new();
        // Removals first: they are what has to be agreed to.
        let (first, rest): (Vec<_>, Vec<_>) = table
            .samples
            .iter()
            .partition(|sample| sample.action == Action::Remove);
        for sample in first.into_iter().chain(rest) {
            let cells: Vec<String> = sample
                .cells
                .iter()
                .map(|cell| match (&cell.before, &cell.after) {
                    (Some(before), Some(after)) => {
                        format!("{}: {before} → {after}", cell.column)
                    }
                    (Some(only), None) | (None, Some(only)) => {
                        format!("{}: {only}", cell.column)
                    }
                    (None, None) => cell.column.clone(),
                })
                .collect();
            rows.push(vec![
                word(action_text(sample.action)),
                word(sample.key.join(", ")),
                word(cells.join("; ")),
            ]);
        }
        let shown = ToolTable {
            columns: columns(&[
                "workbench.sync.action_column",
                "workbench.sync.key_column",
                "workbench.sync.values_column",
            ]),
            rows,
            truncated: false,
        };
        let title = localization::format(
            "workbench.sync.samples_title",
            &[
                ("table_name", table.target.clone()),
                ("row_count", localization::count(table.samples.len())),
            ],
        );
        out.extend(kit::grid(&shown, cx).map(|grid| (title, grid)));
    }
    out
}

pub(super) fn receipt_table(receipt: &Receipt) -> ToolTable {
    let rows = receipt
        .plan
        .tables
        .iter()
        .map(|table| {
            let name = table.target.to_string();
            let mut row = vec![word(&name)];
            match receipt.tables.iter().find(|w| w.target == name) {
                Some(w) => {
                    row.extend([w.read, w.added, w.changed, w.removed, w.kept].map(number));
                    row.push(word(text(if w.saved {
                        "workbench.sync.yes"
                    } else {
                        "workbench.sync.no"
                    })));
                }
                // Never reached: no figure, rather than a zero.
                None => {
                    row.extend(std::iter::repeat_n(CellValue::Null, 5));
                    row.push(word(text("workbench.sync.no")));
                }
            }
            row.push(word(if receipt.is_compared() {
                message(receipt.judge_table(table).message())
            } else {
                text("workbench.sync.not_compared")
            }));
            row
        })
        .collect();
    ToolTable {
        columns: columns(&[
            "workbench.sync.table_column",
            "workbench.sync.read_column",
            "workbench.sync.action_add",
            "workbench.sync.action_change",
            "workbench.sync.action_remove",
            "workbench.sync.kept_column",
            "workbench.sync.saved_column",
            "workbench.sync.result_column",
        ]),
        rows,
        truncated: false,
    }
}
