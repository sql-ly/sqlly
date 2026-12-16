//! Result grids for queries, rank movement, metrics and judgments.

use super::*;

pub(super) fn optional_usize(value: Option<usize>) -> CellValue {
    value.map_or(CellValue::Null, |value| CellValue::I64(value as i64))
}

pub(super) fn optional_ms(value: Option<f64>) -> CellValue {
    value.map_or(CellValue::Null, CellValue::F64)
}

pub(super) fn query_grid(rows: &[LabQueryRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    // When every run succeeded the run line above already says so; the two
    // status columns then only push the grid past the pane's width.
    let show_status = rows.iter().any(|row| {
        row.baseline_status != ExecutionStatus::Succeeded
            || row.candidate_status != ExecutionStatus::Succeeded
    });
    let mut columns = vec![column("lance.search_lab.query_column", "Utf8")];
    if show_status {
        columns.push(column("lance.search_lab.baseline_status_column", "Utf8"));
        columns.push(column("lance.search_lab.candidate_status_column", "Utf8"));
    }
    columns.extend([
        column("lance.search_lab.overlap_column", "UInt64"),
        column("lance.search_lab.baseline_exclusive_column", "UInt64"),
        column("lance.search_lab.candidate_exclusive_column", "UInt64"),
        column("lance.search_lab.baseline_latency_column", "Float64"),
        column("lance.search_lab.candidate_latency_column", "Float64"),
        column("lance.search_lab.baseline_execution_column", "Utf8"),
        column("lance.search_lab.candidate_execution_column", "Utf8"),
    ]);
    let rows = rows
        .iter()
        .map(|row| {
            let mut cells = vec![CellValue::String(
                crate::lance::retrieval_backend::query_display_name(&row.query_id),
            )];
            if show_status {
                cells.push(CellValue::String(crate::localization::text(
                    execution_status_key(row.baseline_status),
                )));
                cells.push(CellValue::String(crate::localization::text(
                    execution_status_key(row.candidate_status),
                )));
            }
            cells.extend([
                optional_usize(row.overlap),
                optional_usize(row.baseline_exclusive),
                optional_usize(row.candidate_exclusive),
                optional_ms(row.baseline_latency_ms),
                optional_ms(row.candidate_latency_ms),
                CellValue::String(crate::localization::text(execution_key(
                    row.baseline_execution,
                ))),
                CellValue::String(crate::localization::text(execution_key(
                    row.candidate_execution,
                ))),
            ]);
            cells
        })
        .collect();
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    // Latencies in milliseconds to two places, as in Index Autopsy.
    let latency = if show_status { [6, 7] } else { [4, 5] };
    crate::lance::view_support::decimal_columns(&grid, &latency, 2, cx);
    Some(grid)
}

pub(super) fn rank_grid(rows: &[RankMovementRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.search_lab.record_id_column", "Utf8"),
        column("lance.search_lab.baseline_rank_column", "UInt64"),
        column("lance.search_lab.candidate_rank_column", "UInt64"),
        column("lance.search_lab.rank_delta_column", "Utf8"),
        column("lance.search_lab.movement_column", "Utf8"),
        column("lance.search_lab.membership_column", "Utf8"),
        column("lance.search_lab.relevance_column", "Utf8"),
        column("lance.search_lab.tie_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(row.record_id.clone()),
                optional_usize(row.baseline_rank),
                optional_usize(row.candidate_rank),
                CellValue::String(rank_delta_text(row)),
                CellValue::String(crate::localization::text(rank_change_key(row.change))),
                CellValue::String(crate::localization::text(membership_key(row.membership))),
                row.relevance.map_or_else(
                    || CellValue::String(crate::localization::text("lance.search_lab.unjudged")),
                    |grade| CellValue::String(grade.to_string()),
                ),
                CellValue::String(crate::localization::text(tie_key(row.tie_sensitivity))),
            ]
        })
        .collect();
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    // A rank a lane did not return reads "not in list", not NULL.
    crate::lance::view_support::null_text_for_columns(
        &grid,
        &[1, 2],
        &crate::lance::view_support::not_in_list_text(),
        cx,
    );
    Some(grid)
}

/// The Rank delta cell: "+2" or "-3" for a hit both lanes returned, "new"
/// for one only the candidate found and "dropped" for one it lost.
pub(super) fn rank_delta_text(row: &RankMovementRow) -> String {
    match (row.rank_delta, row.baseline_rank, row.candidate_rank) {
        (Some(0), _, _) => "0".to_string(),
        (Some(delta), _, _) => format!("{delta:+}"),
        (None, None, Some(_)) => crate::localization::text("lance.search_lab.rank_delta_new"),
        (None, Some(_), None) => crate::localization::text("lance.search_lab.rank_delta_dropped"),
        (None, _, _) => String::new(),
    }
}

pub(super) fn metric_grid(rows: &[LabMetricRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.search_lab.metric_column", "Utf8"),
        column("lance.search_lab.baseline_value_column", "Utf8"),
        column("lance.search_lab.candidate_value_column", "Utf8"),
        column("lance.search_lab.delta_value_column", "Utf8"),
        column("lance.search_lab.metric_status_column", "Utf8"),
        column("lance.search_lab.metric_reason_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(metric_text(&row.name)),
                CellValue::String(metric_value(&row.name, &row.baseline)),
                CellValue::String(metric_value(&row.name, &row.candidate)),
                CellValue::String(metric_value(&row.name, &row.delta)),
                CellValue::String(crate::localization::text(metric_status_key(
                    row.delta.status,
                ))),
                CellValue::String(
                    row.delta
                        .reason
                        .as_deref()
                        .map(delta_reason_text)
                        .unwrap_or_default(),
                ),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(super) fn judgment_grid(
    draft: &SearchLabDraft,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.search_lab.query_column", "Utf8"),
        column("lance.search_lab.record_id_column", "Utf8"),
        column("lance.search_lab.judgment_grade_column", "UInt64"),
        column("lance.search_lab.judgment_source_column", "Utf8"),
    ];
    let mut rows = Vec::new();
    for query in &draft.suite.queries {
        for (record_id, judgment) in &query.judgments {
            rows.push(vec![
                CellValue::String(crate::lance::retrieval_backend::query_display_name(
                    query.id.as_str(),
                )),
                CellValue::String(record_id.as_str().to_owned()),
                CellValue::I64(judgment.grade.into()),
                CellValue::String(crate::localization::text(judgment_source_key(
                    &judgment.source,
                ))),
            ]);
        }
    }
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(super) fn judgment_row(draft: &SearchLabDraft, row: usize) -> Option<(&str, &str)> {
    let mut index = 0;
    for query in &draft.suite.queries {
        for record_id in query.judgments.keys() {
            if index == row {
                return Some((query.id.as_str(), record_id.as_str()));
            }
            index += 1;
        }
    }
    None
}

pub(super) fn metric_value(name: &str, value: &MetricValue<f64>) -> String {
    value.value.map_or_else(
        || crate::localization::text("lance.search_lab.metric_not_available"),
        |value| metric_number(name, value),
    )
}

pub(super) use crate::lance::view_support::trimmed_decimal;

/// A metric in the unit its label names: latencies are measured in
/// nanoseconds and shown in milliseconds, call counts as whole numbers,
/// costs to six places and rates/scores to four.
pub(super) fn metric_number(name: &str, value: f64) -> String {
    use sqlly_retrieval::{
        EXTERNAL_CALL_COUNT, EXTERNAL_COST_TOTAL, LATENCY_P50_NANOS, LATENCY_P95_NANOS,
    };
    match name {
        LATENCY_P50_NANOS | LATENCY_P95_NANOS => {
            crate::lance::view_support::grid_ms(value / 1_000_000.0)
        }
        EXTERNAL_CALL_COUNT => crate::lance::view_support::grid_trimmed(value, 0),
        EXTERNAL_COST_TOTAL => crate::lance::view_support::grid_trimmed(value, 6),
        _ => crate::lance::view_support::grid_trimmed(value, 4),
    }
}

/// The lab's known delta reasons in the user's language; anything else is
/// shown as reported.
pub(super) fn delta_reason_text(reason: &str) -> String {
    let key = match reason {
        "metric delta requires baseline and candidate metric values" => {
            "lance.search_lab.delta_reason_missing"
        }
        "metric delta is not finite" => "lance.search_lab.delta_reason_not_finite",
        "metric delta includes incomplete judgment coverage or execution evidence" => {
            "lance.search_lab.delta_reason_incomplete"
        }
        other => return other.to_owned(),
    };
    crate::localization::text(key)
}

pub(super) fn lane_grid(rows: &[LaneSummaryRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    // A Currency column with nothing in it is noise: it shows only when
    // some lane's cost was priced in one.
    let priced = rows.iter().any(|row| row.cost_currency.is_some());
    let mut columns = vec![
        column("lance.search_lab.lane_column", "Utf8"),
        column("lance.search_lab.lane_execution_column", "Utf8"),
        column("lance.search_lab.lane_p50_column", "Utf8"),
        column("lance.search_lab.lane_p95_column", "Utf8"),
        column("lance.search_lab.lane_quality_column", "Utf8"),
        column("lance.search_lab.lane_calls_column", "Utf8"),
        column("lance.search_lab.lane_cost_column", "Utf8"),
    ];
    if priced {
        columns.push(column("lance.search_lab.lane_currency_column", "Utf8"));
    }
    columns.extend([
        column("lance.search_lab.lane_latency_budget_column", "Utf8"),
        column("lance.search_lab.lane_cost_budget_column", "Utf8"),
    ]);
    let budget = |row: &LaneSummaryRow, kind: BudgetKind| {
        row.budgets
            .iter()
            .find(|check| check.kind == kind)
            .map_or_else(
                || crate::localization::text("lance.search_lab.budget_none"),
                budget_text,
            )
    };
    let rows = rows
        .iter()
        .map(|row| {
            let lane_name = lane_display_name(&row.lane_id);
            let mut cells = vec![
                CellValue::String(if row.is_baseline {
                    crate::localization::format(
                        "lance.search_lab.lane_baseline_value",
                        &[("lane", &lane_name)],
                    )
                } else {
                    lane_name
                }),
                CellValue::String(crate::localization::text(lane_execution_key(row.execution))),
                CellValue::String(nanos_as_ms(&row.latency_p50_nanos)),
                CellValue::String(nanos_as_ms(&row.latency_p95_nanos)),
                CellValue::String(match row.quality.value {
                    Some(quality) => crate::lance::view_support::grid_trimmed(quality, 4),
                    None => na_with_reason(&row.quality),
                }),
                CellValue::String(match row.external_calls.value {
                    Some(calls) => format!("{calls:.0}"),
                    None => na_with_reason(&row.external_calls),
                }),
                CellValue::String(cost_value(&row.external_cost)),
            ];
            if priced {
                cells.push(CellValue::String(row.cost_currency.clone().unwrap_or_else(
                    || crate::localization::text("lance.search_lab.lane_currency_none"),
                )));
            }
            cells.extend([
                CellValue::String(budget(row, BudgetKind::LatencyP95)),
                CellValue::String(budget(row, BudgetKind::ExternalCost)),
            ]);
            cells
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

/// Milliseconds with the N/A reason kept visible.
pub(super) fn nanos_as_ms(value: &MetricValue<f64>) -> String {
    match value.value {
        Some(nanos) => crate::lance::view_support::grid_ms(nanos / 1_000_000.0),
        None => na_with_reason(value),
    }
}

pub(super) fn cost_value(value: &MetricValue<f64>) -> String {
    match value.value {
        Some(cost) => crate::lance::view_support::grid_trimmed(cost, 6),
        None => na_with_reason(value),
    }
}

pub(super) fn na_with_reason(value: &MetricValue<f64>) -> String {
    match &value.reason {
        Some(reason) => crate::localization::format(
            "lance.search_lab.not_available_reason",
            &[("reason", reason)],
        ),
        None => crate::localization::text("lance.search_lab.lane_not_available"),
    }
}

pub(super) fn budget_text(check: &BudgetCheck) -> String {
    let limit = match check.kind {
        BudgetKind::LatencyP95 => format!(
            "{} ms",
            crate::lance::view_support::grid_trimmed(check.limit / 1_000_000.0, 3)
        ),
        BudgetKind::ExternalCost => crate::lance::view_support::grid_trimmed(check.limit, 6),
    };
    match check.status {
        BudgetStatus::Within => {
            crate::localization::format("lance.search_lab.budget_within", &[("limit", &limit)])
        }
        BudgetStatus::Exceeded => {
            crate::localization::format("lance.search_lab.budget_exceeded", &[("limit", &limit)])
        }
        BudgetStatus::NotApplicable => crate::localization::format(
            "lance.search_lab.budget_not_applicable",
            &[("reason", check.detail.as_deref().unwrap_or_default())],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_delta_says_new_or_dropped_instead_of_null() {
        let row = |baseline: Option<usize>, candidate: Option<usize>, delta: Option<i64>| {
            RankMovementRow {
                record_id: "r".into(),
                baseline_rank: baseline,
                candidate_rank: candidate,
                rank_delta: delta,
                change: RankChange::Moved,
                membership: HitMembership::Overlap,
                relevance: None,
                tie_sensitivity: TieSensitivity::NotApplicable,
            }
        };
        assert_eq!(rank_delta_text(&row(Some(3), Some(1), Some(2))), "+2");
        assert_eq!(rank_delta_text(&row(Some(1), Some(3), Some(-2))), "-2");
        assert_eq!(rank_delta_text(&row(Some(1), Some(1), Some(0))), "0");
        assert_eq!(
            rank_delta_text(&row(None, Some(2), None)),
            crate::localization::text("lance.search_lab.rank_delta_new")
        );
        assert_eq!(
            rank_delta_text(&row(Some(2), None, None)),
            crate::localization::text("lance.search_lab.rank_delta_dropped")
        );
    }

    #[test]
    fn metrics_read_in_their_labelled_units_without_padding() {
        use sqlly_retrieval::{
            EXTERNAL_CALL_COUNT, EXTERNAL_COST_TOTAL, LATENCY_P50_NANOS, NDCG_AT_K,
        };
        // 3,315,417 ns measured is 3.32 ms, as the Queries tab shows it.
        assert_eq!(metric_number(LATENCY_P50_NANOS, 3_315_417.0), "3.32");
        assert_eq!(metric_number(EXTERNAL_CALL_COUNT, 0.0), "0");
        assert_eq!(metric_number(EXTERNAL_COST_TOTAL, 0.0012), "0.0012");
        assert_eq!(metric_number(NDCG_AT_K, 1.0), "1");
        assert_eq!(metric_number(NDCG_AT_K, 0.63092975), "0.6309");
        assert_eq!(trimmed_decimal(-0.00001, 3), "0");
        assert_eq!(trimmed_decimal(120.0, 0), "120");
    }

    #[test]
    fn one_query_reads_singular() {
        assert_eq!(setup_scope_key(1), "lance.search_lab.setup_scope_one_query");
        assert_eq!(setup_scope_key(3), "lance.search_lab.setup_scope");
        assert!(setup_scope_text(1, 2).starts_with("1 query"));
    }

    #[test]
    fn known_delta_reasons_are_translated_and_others_kept() {
        assert_ne!(
            delta_reason_text("metric delta requires baseline and candidate metric values"),
            "metric delta requires baseline and candidate metric values"
        );
        assert_eq!(delta_reason_text("something new"), "something new");
    }
}
