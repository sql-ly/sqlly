//! The rows of a preview or an opened request, as a grid.

use sqlly_core::{CellValue, DatabaseType, ResultColumn};
use sqlly_services::data_change::{
    Cell, Effect, EffectKind, EffectRow, ValueClass, Warning, display_cell,
};
use sqlly_services::masking::same_name;

use super::DataChangeView;
use super::text::one_line;
use crate::localization::{format, text};
use crate::tool_dialog::{MASKED_CELL, ToolQuerySet};

/// More than this is not read row by row; the counts always cover every row.
pub(super) const GRID_ROWS: usize = 1000;

enum Side {
    Key(usize),
    Before(usize),
    After(usize),
}

struct Column {
    heading: String,
    side: Side,
    class: ValueClass,
    masked: bool,
    decided_at_run: bool,
}

pub(super) fn rows_set(
    effect: &Effect,
    rows: &[EffectRow],
    class_of: impl Fn(&str) -> ValueClass,
    masked: impl Fn(&str) -> bool,
    show_all: bool,
) -> ToolQuerySet {
    let column = |heading: String, name: &str, side: Side| Column {
        heading,
        class: class_of(name),
        masked: masked(name),
        decided_at_run: matches!(side, Side::After(_))
            && effect
                .warnings
                .iter()
                .any(|w| matches!(w, Warning::DecidedAtRun { column } if column == name)),
        side,
    };
    let mut columns = Vec::new();
    for (i, name) in effect.key_columns.iter().enumerate() {
        let heading = format("data_change.grid.key", &[("column", &one_line(name))]);
        columns.push(column(heading, name, Side::Key(i)));
    }
    for (i, name) in effect.columns.iter().enumerate() {
        if effect.key_columns.contains(name) {
            continue;
        }
        let shown = one_line(name);
        match effect.kind {
            EffectKind::Update if effect.changed.contains(name) => {
                let before = format("data_change.grid.before", &[("column", &shown)]);
                let after = format("data_change.grid.after", &[("column", &shown)]);
                columns.push(column(before, name, Side::Before(i)));
                columns.push(column(after, name, Side::After(i)));
            }
            EffectKind::Update if !show_all => {}
            EffectKind::Update | EffectKind::Delete => {
                columns.push(column(shown, name, Side::Before(i)));
            }
            EffectKind::Insert => columns.push(column(shown, name, Side::After(i))),
        }
    }
    let rows = rows
        .iter()
        .take(GRID_ROWS)
        .map(|row| columns.iter().map(|column| cell(column, row)).collect())
        .collect();
    ToolQuerySet {
        columns: columns
            .into_iter()
            .map(|column| ResultColumn {
                name: column.heading,
                data_type: "text".into(),
                nullable: true,
            })
            .collect(),
        rows,
    }
}

fn cell(column: &Column, row: &EffectRow) -> CellValue {
    if column.masked {
        return CellValue::String(MASKED_CELL.to_string());
    }
    if column.decided_at_run {
        return CellValue::String(text("data_change.grid.decided_at_run"));
    }
    let found: Option<&Cell> = match column.side {
        Side::Key(i) => row.key.get(i),
        Side::Before(i) => row.before.as_ref().and_then(|cells| cells.get(i)),
        Side::After(i) => row.after.as_ref().and_then(|cells| cells.get(i)),
    };
    match found {
        Some(cell @ Some(_)) => CellValue::String(one_line(&display_cell(column.class, cell))),
        _ => CellValue::Null,
    }
}

impl DataChangeView {
    pub(super) fn grid_rows(&self) -> Option<ToolQuerySet> {
        let masked = |hidden: &[String], name: &str| hidden.iter().any(|h| same_name(h, name));
        if let Some(body) = &self.shown_body() {
            // The file holds no types; only SQLite spells values as SQL.
            let class = if body.target.engine == DatabaseType::Sqlite {
                ValueClass::Dynamic
            } else {
                ValueClass::Text
            };
            return Some(rows_set(
                &body.effect,
                &body.effect.rows,
                |_| class,
                |name| masked(&body.effect.hidden, name),
                self.show_all,
            ));
        }
        let preview = &self.draft.as_ref()?.preview;
        let masks = self.masks();
        let hidden = masks.hidden_names(&preview.change, &preview.target, &preview.effect);
        Some(rows_set(
            &preview.effect,
            &preview.rows,
            |name| {
                preview
                    .columns
                    .iter()
                    .find(|c| c.name == name)
                    .map_or(ValueClass::Text, |c| c.class)
            },
            |name| masked(&hidden, name),
            self.show_all,
        ))
    }

    /// Rows shown and rows there are, when the grid leaves some out.
    pub(super) fn rows_left_out(&self) -> Option<(usize, u64)> {
        let (held, total) = match (&self.opened, &self.draft) {
            (Some(opened), _) => {
                let effect = &opened.request.body.effect;
                (effect.rows.len(), effect.row_count)
            }
            (None, Some(draft)) => (draft.preview.rows.len(), draft.preview.effect.row_count),
            (None, None) => return None,
        };
        let shown = held.min(GRID_ROWS);
        (shown as u64 != total).then_some((shown, total))
    }
}
