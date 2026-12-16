//! Preview, schema and import-review grids.

use super::*;

pub(crate) fn batches_grid(
    batches: &[RecordBatch],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let first = batches.first()?;
    let columns = first
        .schema()
        .fields()
        .iter()
        .map(|field| sqlly_engines::lance::arrow::result_column(field))
        .collect::<Vec<_>>();
    let mut rows = Vec::new();
    for batch in batches {
        for row in 0..batch.num_rows() {
            rows.push(sqlly_engines::lance::arrow::row_values(batch, row));
        }
    }
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(crate) use crate::lance::view_support::metadata_grid;

pub(super) fn schema_grid(schema: &[ResultColumn], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        ResultColumn {
            name: crate::localization::text("lance.import.column_name_column"),
            data_type: "Utf8".into(),
            nullable: false,
        },
        ResultColumn {
            name: crate::localization::text("lance.import.column_type_column"),
            data_type: "Utf8".into(),
            nullable: false,
        },
        ResultColumn {
            name: crate::localization::text("lance.import.column_nullable_column"),
            data_type: "Boolean".into(),
            nullable: false,
        },
    ];
    let rows = schema
        .iter()
        .map(|column| {
            vec![
                CellValue::String(column.name.clone()),
                CellValue::String(crate::lance::view_support::arrow_type_label(
                    &column.data_type,
                )),
                CellValue::Bool(column.nullable),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn import_mapping_grid(
    review: &ImportReview,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        text_column(
            &crate::localization::text("lance.import.mapping_source_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.import.mapping_target_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.import.mapping_source_type_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.import.mapping_target_type_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.import.mapping_status_column"),
            "Utf8",
        ),
    ];
    let rows = review
        .mapping
        .iter()
        .map(|mapping| {
            vec![
                CellValue::String(mapping.source.clone()),
                optional_cell(mapping.target.clone()),
                optional_cell(
                    mapping
                        .source_type
                        .as_deref()
                        .map(crate::lance::view_support::arrow_type_label),
                ),
                optional_cell(
                    mapping
                        .target_type
                        .as_deref()
                        .map(crate::lance::view_support::arrow_type_label),
                ),
                CellValue::String(mapping_status_text(mapping)),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn import_reject_grid(
    review: &ImportReview,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if review.rejects.is_empty() {
        return None;
    }
    let columns = vec![
        text_column(
            &crate::localization::text("lance.import.reject_row_column"),
            "UInt64",
        ),
        text_column(
            &crate::localization::text("lance.import.reject_column_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.import.reject_value_column"),
            "Utf8",
        ),
        text_column(
            &crate::localization::text("lance.import.reject_reason_column"),
            "Utf8",
        ),
    ];
    let rows = review
        .rejects
        .iter()
        .map(|reject| {
            vec![
                reject
                    .row_number
                    .map(unsigned_cell)
                    .unwrap_or(CellValue::Null),
                optional_cell(reject.column.clone()),
                optional_cell(reject.value.clone()),
                CellValue::String(crate::localization::format(
                    "lance.import.reject_reason_value",
                    &[("reason", &reject.reason)],
                )),
            ]
        })
        .collect();
    metadata_grid(columns, rows, cx)
}

pub(super) fn optional_cell(value: Option<String>) -> CellValue {
    value.map(CellValue::String).unwrap_or(CellValue::Null)
}

pub(super) fn unsigned_cell(value: u64) -> CellValue {
    i64::try_from(value)
        .map(CellValue::I64)
        .unwrap_or_else(|_| CellValue::String(value.to_string()))
}
