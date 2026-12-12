//! The Extent X-ray extent grid: its columns, number formats and rows.

use super::*;

/// Widths fit the headers and a full "2026-12-07 09:05 UTC" timestamp, so
/// neither the size headers nor the time zone get cut; Tags stays narrow
/// when no extent has any.
pub(super) fn grid_columns(any_tags: bool) -> Vec<Column> {
    let col = |name: String, kind: ColumnKind, width: f32| Column { name, kind, width };
    vec![
        col(
            localization::text("extent_xray.grid.extent_id_column"),
            ColumnKind::Text,
            280.0,
        ),
        col(
            localization::text("extent_xray.grid.rows_column"),
            ColumnKind::Integer,
            100.0,
        ),
        col(
            localization::text("extent_xray.grid.original_size_column"),
            ColumnKind::Integer,
            130.0,
        ),
        col(
            localization::text("extent_xray.grid.compressed_size_column"),
            ColumnKind::Integer,
            150.0,
        ),
        col(
            localization::text("extent_xray.grid.ratio_column"),
            ColumnKind::Decimal,
            110.0,
        ),
        col(
            localization::text("extent_xray.grid.min_created_column"),
            ColumnKind::Text,
            180.0,
        ),
        col(
            localization::text("extent_xray.grid.max_created_column"),
            ColumnKind::Text,
            180.0,
        ),
        col(
            localization::text("extent_xray.grid.tags_column"),
            ColumnKind::Text,
            if any_tags { 200.0 } else { 80.0 },
        ),
    ]
}

/// Counts with thousands separators; sizes stay exact bytes for sorting
/// but read as KB / MB / GB; ratios to one decimal.
pub(super) fn grid_config() -> sqlly_datatable::GridConfig {
    use sqlly_datatable::{ColumnOverride, MetricLabel, MetricReduction, NumberFormat};
    let count = NumberFormat {
        decimals: 0,
        thousands_separator: true,
        ..NumberFormat::default()
    };
    let bytes = NumberFormat {
        metric: Some(MetricReduction {
            decimals: 1,
            // The same unit names and decimal base as every other size on
            // the tab ([`crate::number_format`]).
            labels: [1, 2, 3, 4, 5]
                .map(|i| MetricLabel::new(&format!(" {}", crate::number_format::BYTE_UNITS[i]))),
            ..MetricReduction::default()
        }),
        ..count
    };
    let ratio = NumberFormat {
        decimals: 1,
        ..NumberFormat::default()
    };
    let number = |n: NumberFormat| ColumnOverride {
        number: Some(n),
        ..ColumnOverride::default()
    };
    sqlly_datatable::GridConfig {
        default_number: count,
        column_overrides: vec![
            ColumnOverride::default(),
            number(count),
            number(bytes),
            number(bytes),
            number(ratio),
        ],
        ..sqlly_datatable::GridConfig::default()
    }
}

pub(super) fn grid_row(e: &Extent) -> Vec<GridCell> {
    let text = |v: Option<String>| v.map(GridCell::Text).unwrap_or(GridCell::None);
    let int = |v: Option<u64>| {
        v.map(|n| GridCell::Integer(n.min(i64::MAX as u64) as i64))
            .unwrap_or(GridCell::None)
    };
    vec![
        text(e.id.clone()),
        int(e.rows),
        int(e.original_bytes),
        int(e.compressed_bytes),
        e.compression_ratio()
            .map(|r| GridCell::Decimal((r * 10.0).round() / 10.0))
            .unwrap_or(GridCell::None),
        text(e.min_created.map(format_dt)),
        text(e.max_created.map(format_dt)),
        GridCell::Text(e.tags.clone().unwrap_or_default()),
    ]
}
