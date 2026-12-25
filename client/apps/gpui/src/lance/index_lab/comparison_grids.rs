//! Grids for candidate comparison, fragment statistics and parsed plans.

use sqlly_services::index_lab::{
    CandidateIndexSpec, FragmentStatistics, ParsedPlan, PlanOperatorCategory,
};

use super::candidates_model::{OutcomeRow, fragment_rows, plan_rows, spec_text};
use super::*;

fn grid(
    columns: Vec<sqlly_core::ResultColumn>,
    rows: Vec<Vec<CellValue>>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

fn count(value: u64) -> CellValue {
    CellValue::I64(i64::try_from(value).unwrap_or(i64::MAX))
}

pub(super) fn candidate_grid(
    candidates: &[CandidateIndexSpec],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.index_lab.candidate_id_column", "Utf8"),
        column("lance.index_lab.candidate_column_column", "Utf8"),
        column("lance.index_lab.candidate_spec_column", "Utf8"),
        column("lance.index_lab.candidate_name_column", "Utf8"),
    ];
    let rows = candidates
        .iter()
        .map(|candidate| {
            vec![
                CellValue::String(candidate.id.clone()),
                CellValue::String(candidate.column.clone()),
                CellValue::String(spec_text(&candidate.spec)),
                CellValue::String(candidate.name.clone().unwrap_or_default()),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

/// One row per candidate, failed ones included with their error so the
/// count of excluded candidates is visible.
pub(super) fn outcome_grid(rows: &[OutcomeRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    // The Error column only when some candidate failed: an all-blank
    // column is noise.
    let any_error = rows.iter().any(|row| row.error.is_some());
    let mut columns = vec![
        column("lance.index_lab.candidate_id_column", "Utf8"),
        column("lance.index_lab.candidate_spec_column", "Utf8"),
        column("lance.index_lab.outcome_status_column", "Utf8"),
        column("lance.index_lab.copy_seconds_column", "Float64"),
        column("lance.index_lab.build_seconds_column", "Float64"),
        column("lance.index_lab.index_size_column", "Utf8"),
        column("lance.index_lab.outcome_configurations_column", "UInt64"),
    ];
    if any_error {
        columns.push(column("lance.index_lab.error_column", "Utf8"));
    }
    let succeeded = crate::localization::text("lance.index_lab.outcome_succeeded");
    let failed = crate::localization::text("lance.index_lab.outcome_failed");
    let rows = rows
        .iter()
        .map(|row| {
            let size_label = row
                .index_size_bytes
                .map(|bytes| {
                    if bytes >= 1024 * 1024 {
                        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
                    } else if bytes >= 1024 {
                        format!("{:.1} KiB", bytes as f64 / 1024.0)
                    } else {
                        format!("{bytes} B")
                    }
                })
                .unwrap_or_else(|| "—".to_string());
            let mut cells = vec![
                CellValue::String(row.id.clone()),
                CellValue::String(row.spec.clone()),
                CellValue::String(if row.error.is_none() {
                    succeeded.to_string()
                } else {
                    failed.to_string()
                }),
                CellValue::F64(hundredths(row.copy_seconds)),
                optional_f64(row.build_seconds.map(hundredths)),
                CellValue::String(size_label),
                CellValue::I64(row.configurations as i64),
            ];
            if any_error {
                cells.push(CellValue::String(row.error.clone().unwrap_or_default()));
            }
            cells
        })
        .collect();
    let grid = grid(columns, rows, cx)?;
    // Copy (s) and Build (s): the values are rounded to hundredths, and the
    // grid would otherwise print them with six decimals.
    crate::lance::view_support::decimal_columns(&grid, &[3, 4], 2, cx);
    Some(grid)
}

/// Seconds to two decimals: a copy or build time measured to the
/// microsecond ("0.012345") reads as noise at this scale.
fn hundredths(seconds: f64) -> f64 {
    (seconds * 100.0).round() / 100.0
}

pub(super) fn fragment_grid(
    statistics: &FragmentStatistics,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.index_lab.fragment_id_column", "UInt64"),
        column("lance.index_lab.fragment_physical_column", "UInt64"),
        column("lance.index_lab.fragment_deleted_column", "UInt64"),
        column("lance.index_lab.fragment_live_column", "UInt64"),
        column("lance.index_lab.fragment_files_column", "UInt64"),
        column("lance.index_lab.fragment_bytes_column", "UInt64"),
    ];
    let rows = fragment_rows(statistics)
        .into_iter()
        .map(|row| {
            vec![
                count(row.id),
                count(row.physical_rows),
                count(row.deleted_rows),
                count(row.live_rows),
                CellValue::I64(row.data_files as i64),
                row.bytes.map_or(CellValue::Null, count),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

fn category_key(category: PlanOperatorCategory) -> &'static str {
    match category {
        PlanOperatorCategory::VectorIndexSearch => "lance.index_lab.plan_category_ann",
        PlanOperatorCategory::FlatVectorDistance => "lance.index_lab.plan_category_flat",
        PlanOperatorCategory::ScalarIndex => "lance.index_lab.plan_category_scalar",
        PlanOperatorCategory::Scan => "lance.index_lab.plan_category_scan",
        PlanOperatorCategory::Filter => "lance.index_lab.plan_category_filter",
        PlanOperatorCategory::Sort => "lance.index_lab.plan_category_sort",
        PlanOperatorCategory::Limit => "lance.index_lab.plan_category_limit",
        PlanOperatorCategory::Projection => "lance.index_lab.plan_category_projection",
        PlanOperatorCategory::Take => "lance.index_lab.plan_category_take",
        PlanOperatorCategory::Exchange => "lance.index_lab.plan_category_exchange",
        PlanOperatorCategory::Unknown => "lance.index_lab.plan_category_unknown",
    }
}

/// The operator tree; "parsed" and "unknown" are words, not colours.
pub(super) fn plan_grid(plan: &ParsedPlan, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.index_lab.plan_operator_column", "Utf8"),
        column("lance.index_lab.plan_category_column", "Utf8"),
        column("lance.index_lab.plan_parsed_column", "Utf8"),
        column("lance.index_lab.plan_properties_column", "Utf8"),
        column("lance.index_lab.plan_metrics_column", "Utf8"),
    ];
    let parsed = crate::localization::text("lance.index_lab.plan_parsed");
    let unknown = crate::localization::text("lance.index_lab.plan_unknown");
    let rows = plan_rows(plan)
        .into_iter()
        .map(|row| {
            vec![
                CellValue::String(row.operator),
                CellValue::String(
                    crate::localization::text(category_key(row.category)).to_string(),
                ),
                CellValue::String(if row.parsed {
                    parsed.to_string()
                } else {
                    unknown.to_string()
                }),
                CellValue::String(row.properties),
                CellValue::String(row.metrics),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

#[cfg(test)]
mod tests {
    use super::hundredths;

    #[test]
    fn outcome_seconds_round_to_hundredths() {
        assert_eq!(hundredths(0.012_345), 0.01);
        assert_eq!(hundredths(1.005_9), 1.01);
        assert_eq!(hundredths(2.0), 2.0);
    }
}
