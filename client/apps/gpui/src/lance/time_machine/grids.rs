//! Comparison grids and completeness notes.

use super::*;
use crate::lance::time_machine_model::{VersionRowDiff, shown_schema_rows};

/// Tallest a comparison grid gets (about eight rows) before it scrolls; a
/// one-row change set stays one row tall (see `sized_grid_pane`).
pub(super) const COMPARISON_GRID_MAX: f32 = 230.0;

pub(super) fn completeness_element(comparison: &VersionComparison) -> AnyElement {
    match &comparison.completeness {
        ComparisonCompleteness::Complete => note_text("lance.time_machine.comparison_complete"),
        ComparisonCompleteness::Partial {
            scanned_rows,
            reason,
        } => warning_text(crate::localization::format(
            "lance.time_machine.comparison_partial",
            &[
                ("scanned_count", &crate::localization::count(scanned_rows)),
                ("reason", &super::scope::partial_reason_text(reason)),
            ],
        )),
    }
}

/// The schema differences; unchanged columns only when `show_unchanged`.
pub(super) fn comparison_schema_grid(
    comparison: &VersionComparison,
    show_unchanged: bool,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let shown = shown_schema_rows(&comparison.schema, show_unchanged);
    if shown.is_empty() {
        return None;
    }
    let columns = vec![
        text_column(
            &crate::localization::text("lance.time_machine.schema_column_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.schema_change_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.schema_base_type_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.schema_target_type_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.schema_base_nullable_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.schema_target_nullable_column"),
            "Utf8",
        ),
    ];
    let rows = shown
        .into_iter()
        .map(|row| {
            vec![
                CellValue::String(row.column.clone()),
                CellValue::String(schema_change_text(row.kind)),
                optional_text(row.base_type.as_deref()),
                optional_text(row.target_type.as_deref()),
                optional_bool(row.base_nullable),
                optional_bool(row.target_nullable),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn comparison_layout_is_valid(comparison: &VersionComparison) -> bool {
    comparison.rows.iter().all(|row| {
        row.before
            .as_ref()
            .is_none_or(|values| values.len() == comparison.columns.len())
            && row
                .after
                .as_ref()
                .is_none_or(|values| values.len() == comparison.columns.len())
            && row
                .changed_columns
                .iter()
                .all(|index| *index < comparison.columns.len())
    })
}

/// `restore` names the value columns after the restore's direction
/// ("Now (version 23)", "After restore (version 22)") instead of
/// Before/After, which read backwards when the target is older.
pub(super) fn comparison_row_grid(
    comparison: &VersionComparison,
    restore: bool,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if comparison.rows.is_empty() {
        return None;
    }
    let (before, after) = if restore {
        (
            crate::localization::format(
                "lance.time_machine.restore_current_column",
                &[("version", comparison.base_version.to_string())],
            ),
            crate::localization::format(
                "lance.time_machine.restore_restored_column",
                &[("version", comparison.target_version.to_string())],
            ),
        )
    } else {
        (
            crate::localization::text("lance.time_machine.row_before_column"),
            crate::localization::text("lance.time_machine.row_after_column"),
        )
    };
    let columns = vec![
        text_column(
            &crate::localization::text("lance.time_machine.row_key_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.time_machine.row_change_column"),
            "Utf8",
        ),
        text_column(&before, "Utf8"),
        text_column(&after, "Utf8"),
        text_column(
            &crate::localization::text("lance.time_machine.row_changed_columns_column"),
            "Utf8",
        ),
    ];
    let rows = comparison
        .rows
        .iter()
        .take(DIFF_DISPLAY_ROW_LIMIT)
        .map(|row| {
            let changed = row
                .changed_columns
                .iter()
                .map(|index| comparison.columns[*index].clone())
                .collect::<Vec<_>>()
                .join(", ");
            let shown = shown_columns(row, comparison.columns.len());
            vec![
                CellValue::String(row.key.clone()),
                CellValue::String(row_change_text(row.kind)),
                row_values_cell(row.before.as_deref(), &comparison.columns, &shown),
                row_values_cell(row.after.as_deref(), &comparison.columns, &shown),
                CellValue::String(crate::localization::format(
                    "lance.time_machine.changed_columns_value",
                    &[("columns", &changed)],
                )),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

/// The columns a row's before/after cells show. A changed row shows only the
/// columns that changed, so the old and new values lead the cell instead of
/// hiding behind the key and every unchanged column; added and removed rows
/// show the whole row.
pub(super) fn shown_columns(row: &VersionRowDiff, width: usize) -> Vec<usize> {
    if row.kind == RowChangeKind::Changed && !row.changed_columns.is_empty() {
        row.changed_columns
            .iter()
            .copied()
            .filter(|index| *index < width)
            .collect()
    } else {
        (0..width).collect()
    }
}

pub(super) fn row_values_cell(
    values: Option<&[Option<CellValue>]>,
    columns: &[String],
    shown: &[usize],
) -> CellValue {
    let Some(values) = values else {
        return CellValue::String(crate::localization::text("lance.time_machine.row_absent"));
    };
    let values = shown
        .iter()
        .filter_map(|index| Some((values.get(*index)?, columns.get(*index)?)))
        .map(|(value, column)| {
            if let Some(value) = value {
                crate::localization::format(
                    "lance.time_machine.row_named_value",
                    &[
                        ("column_name", column),
                        ("value", &crate::result_export::cell_display(value)),
                    ],
                )
            } else {
                crate::localization::format(
                    "lance.time_machine.row_named_absent",
                    &[("column_name", column)],
                )
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    CellValue::String(crate::localization::format(
        "lance.time_machine.row_values",
        &[("values", &values)],
    ))
}

pub(super) fn optional_text(value: Option<&str>) -> CellValue {
    value.map_or_else(
        || {
            CellValue::String(crate::localization::text(
                "lance.time_machine.column_absent",
            ))
        },
        |value| CellValue::String(value.to_string()),
    )
}

pub(super) fn optional_bool(value: Option<bool>) -> CellValue {
    value.map_or_else(
        || {
            CellValue::String(crate::localization::text(
                "lance.time_machine.column_absent",
            ))
        },
        |value| {
            CellValue::String(crate::localization::text(if value {
                "lance.time_machine.nullable_yes"
            } else {
                "lance.time_machine.nullable_no"
            }))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(kind: RowChangeKind, changed_columns: Vec<usize>) -> VersionRowDiff {
        VersionRowDiff {
            key: "chunk-00042".into(),
            kind,
            before: None,
            after: None,
            changed_columns,
        }
    }

    #[test]
    fn changed_rows_show_only_the_changed_columns() {
        assert_eq!(
            shown_columns(&diff(RowChangeKind::Changed, vec![4]), 9),
            vec![4]
        );
        // An index past the row width is dropped rather than shown.
        assert_eq!(
            shown_columns(&diff(RowChangeKind::Changed, vec![2, 12]), 9),
            vec![2]
        );
    }

    #[test]
    fn added_and_removed_rows_show_every_column() {
        for kind in [RowChangeKind::Added, RowChangeKind::Removed] {
            assert_eq!(shown_columns(&diff(kind, Vec::new()), 3), vec![0, 1, 2]);
        }
    }
}
