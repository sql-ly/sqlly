//! Result grids for the Index Autopsy.

use super::*;
use sqlly_core::ResultColumn;

/// Unscaled height of the chart pane. Rows holding it use it as their
/// minimum height so a short window can't squeeze the row under the chart.
pub(super) const CHART_PANE_HEIGHT: f32 = 240.0;

/// Digits after the point for recall in every Index Autopsy grid and
/// caption: four, the precision every other Lance score grid uses.
pub(super) const RECALL_DECIMALS: usize = 4;

/// Digits after the point for latencies in milliseconds.
pub(super) const MILLISECOND_DECIMALS: usize = 2;

/// The recall/latency chart, or, when every configuration shares one
/// recall (two dots on a line, usually at 1.000), only its caption: the
/// Configurations grid under it already lists the latencies.
pub(super) fn chart_pane(points: Arc<[ChartPoint]>) -> AnyElement {
    if let Some(shared) = RecallScale::uniform(&points) {
        return note(crate::localization::format(
            "lance.index_lab.chart_flat_recall",
            &[(
                "recall",
                crate::localization::decimal(shared, RECALL_DECIMALS),
            )],
        ));
    }
    let height = CHART_PANE_HEIGHT;
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(Theme::scaled(260.0)))
        .h(px(Theme::scaled(height)))
        .child(section_label("lance.index_lab.chart_label"))
        .child(
            // The canvas fills what is left under the label; sized to the
            // whole pane it overflowed onto the heading below.
            div().flex_1().min_h_0().child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| paint_chart(bounds, &points, window, cx),
                )
                .size_full(),
            ),
        )
        .into_any_element()
}

pub(super) fn configuration_grid(
    rows: &[ConfigurationRow],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    // The measured metrics come right after the name, where they are read
    // first.
    let columns = vec![
        column("lance.index_lab.config_id_column", "Utf8"),
        column("lance.index_lab.recall_column", "Float64"),
        column("lance.index_lab.p50_column", "Float64"),
        column("lance.index_lab.p95_column", "Float64"),
        column("lance.index_lab.outcome_column", "Utf8"),
        column("lance.index_lab.mode_column", "Utf8"),
        column("lance.index_lab.tuning_column", "Utf8"),
        column("lance.index_lab.samples_column", "UInt64"),
        column("lance.index_lab.succeeded_column", "UInt64"),
        column("lance.index_lab.failed_column", "UInt64"),
        column("lance.index_lab.cancelled_column", "UInt64"),
        column("lance.index_lab.censored_column", "UInt64"),
        column("lance.index_lab.skipped_column", "UInt64"),
        // Frontier names the dominating configurations or the exclusion
        // reason, so they get no columns of their own.
        column("lance.index_lab.pareto_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(configuration_label(&row.id)),
                optional_f64(row.recall),
                optional_f64(row.p50_ms),
                optional_f64(row.p95_ms),
                CellValue::String(crate::localization::text(outcome_key(row.outcome)).to_string()),
                CellValue::String(crate::localization::text(mode_key(row.mode)).to_string()),
                CellValue::String(row.tuning.clone()),
                CellValue::I64(row.measured_samples as i64),
                CellValue::I64(row.counts.succeeded as i64),
                CellValue::I64(row.counts.failed as i64),
                CellValue::I64(row.counts.cancelled as i64),
                CellValue::I64(row.counts.censored as i64),
                CellValue::I64(row.counts.skipped_unsupported as i64),
                CellValue::String(pareto_text(row)),
            ]
        })
        .collect();
    let (columns, rows) = without_idle_columns(columns, rows, &ALWAYS_SHOWN_CONFIGURATION_COLUMNS);
    // What is left can still scroll sideways; the configuration name stays
    // put so every row remains identifiable.
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    crate::lance::view_support::freeze_leading_columns(&grid, 1, cx);
    crate::lance::view_support::decimal_columns(&grid, &[1], RECALL_DECIMALS, cx);
    crate::lance::view_support::decimal_columns(&grid, &[2, 3], MILLISECOND_DECIMALS, cx);
    cap_frontier_width(&grid, cx);
    Some(grid)
}

/// Widest the Frontier column starts, in unscaled points.
const FRONTIER_START_WIDTH: f32 = 160.0;

/// Starts the Frontier column (always last) narrow: grown to its longest
/// "Dominated by …" it pushed the grid a little past a 1920-point window
/// into a near-full sideways scroll. The pane widens it again into
/// whatever room the other columns leave (see `filling_grid`).
fn cap_frontier_width(grid: &Entity<SqllyDataTable>, cx: &mut App) {
    let state = grid.read(cx).state.clone();
    state.update(cx, |state, cx| {
        let cap = Theme::scaled(FRONTIER_START_WIDTH);
        if let Some(last) = state.data.columns.last_mut()
            && last.width > cap
        {
            last.width = cap;
            state.recompute();
            cx.notify();
        }
    });
}

/// Columns that say nothing for any configuration: no settings, no
/// failed, cancelled, censored or skipped runs.
/// Dropping them lets the measured columns fit the panel without a
/// sideways scroll. The name, metrics, outcome, mode, sample and success
/// counts and the Pareto column always stay.
const ALWAYS_SHOWN_CONFIGURATION_COLUMNS: [usize; 9] = [0, 1, 2, 3, 4, 5, 7, 8, 13];

/// The query, its status, recall and recall status always stay in the
/// Queries grid; Missed IDs and Detail drop when no query has any (a run
/// where every query found all its neighbours).
const ALWAYS_SHOWN_QUERY_COLUMNS: [usize; 4] = [0, 1, 2, 3];

/// Drops every column outside `always_shown` that is empty, zero or NULL
/// in every row.
pub(super) fn without_idle_columns(
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<CellValue>>,
    always_shown: &[usize],
) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let idle = |index: usize| {
        !always_shown.contains(&index)
            && rows.iter().all(|row| match row.get(index) {
                Some(CellValue::String(text)) => text.trim().is_empty(),
                Some(CellValue::I64(0)) | Some(CellValue::Null) | None => true,
                Some(_) => false,
            })
    };
    let keep: Vec<usize> = (0..columns.len()).filter(|&index| !idle(index)).collect();
    let columns = keep.iter().map(|&index| columns[index].clone()).collect();
    let rows = rows
        .into_iter()
        .map(|row| keep.iter().map(|&index| row[index].clone()).collect())
        .collect();
    (columns, rows)
}

pub(super) fn query_grid(rows: &[QueryRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.index_lab.query_column", "Utf8"),
        column("lance.index_lab.status_column", "Utf8"),
        column("lance.index_lab.recall_column", "Float64"),
        column("lance.index_lab.recall_status_column", "Utf8"),
        column("lance.index_lab.missed_column", "Utf8"),
        column("lance.index_lab.detail_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::String(row.query_id.clone()),
                CellValue::String(
                    crate::localization::text(query_status_key(row.status)).to_string(),
                ),
                optional_f64(row.recall),
                CellValue::String(
                    crate::localization::text(metric_status_key(row.recall_status)).to_string(),
                ),
                CellValue::String(row.missed_ids.join(", ")),
                CellValue::String(row.detail.clone().unwrap_or_default()),
            ]
        })
        .collect();
    let (columns, rows) = without_idle_columns(columns, rows, &ALWAYS_SHOWN_QUERY_COLUMNS);
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    crate::lance::view_support::decimal_columns(&grid, &[2], RECALL_DECIMALS, cx);
    Some(grid)
}

pub(super) fn attempt_grid(rows: &[AttemptRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.index_lab.repetition_column", "UInt64"),
        column("lance.index_lab.status_column", "Utf8"),
        column("lance.index_lab.latency_ms_column", "Float64"),
        column("lance.index_lab.execution_column", "Utf8"),
        column("lance.index_lab.engine_source_column", "Utf8"),
        column("lance.index_lab.plan_column", "Utf8"),
        column("lance.index_lab.error_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                // Counted from 1, like the Repetitions setting.
                CellValue::I64(row.repetition as i64 + 1),
                CellValue::String(
                    crate::localization::text(attempt_status_key(row.status)).to_string(),
                ),
                optional_f64(row.latency_ms),
                CellValue::String(
                    row.execution
                        .map(|execution| {
                            crate::localization::text(execution_key(execution)).to_string()
                        })
                        .unwrap_or_default(),
                ),
                CellValue::String(
                    crate::localization::text(stat_source_key(row.engine_source)).to_string(),
                ),
                CellValue::String(row.raw_plan.clone().unwrap_or_default()),
                CellValue::String(row.error.clone().unwrap_or_default()),
            ]
        })
        .collect();
    // Error is the only column that drops, and only when no attempt failed.
    let (columns, rows) = without_idle_columns(columns, rows, &[0, 1, 2, 3, 4, 5]);
    let grid = build_result_grid(&ToolQuerySet { columns, rows }, cx)?;
    crate::lance::view_support::decimal_columns(&grid, &[2], MILLISECOND_DECIMALS, cx);
    Some(grid)
}

pub(super) fn issue_grid(rows: &[SampleIssueRow], cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.index_lab.row_offset_column", "UInt64"),
        column("lance.index_lab.stable_id_column", "Utf8"),
        column("lance.index_lab.issue_kind_column", "Utf8"),
    ];
    let rows = rows
        .iter()
        .map(|row| {
            vec![
                CellValue::I64(row.row_offset as i64),
                CellValue::String(row.stable_id.clone()),
                CellValue::String(crate::localization::text(issue_kind_key(row.kind)).to_string()),
            ]
        })
        .collect();
    build_result_grid(&ToolQuerySet { columns, rows }, cx)
}

pub(super) fn context_grid(
    report: &IndexLabReport,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let context = &report.context;
    let value = |key: &'static str, value: String| {
        vec![
            CellValue::String(crate::localization::text(key).to_string()),
            CellValue::String(value),
        ]
    };
    let rows = vec![
        value(
            "lance.index_lab.context_backend",
            context_backend_text(context.backend),
        ),
        value(
            "lance.index_lab.context_sdk",
            context_sdk_text(&context.sdk),
        ),
        value(
            "lance.index_lab.context_engine_source",
            crate::localization::text(stat_source_key(context.engine_source)).to_string(),
        ),
        value(
            "lance.index_lab.context_captured_at",
            crate::localization::format(
                "lance.index_lab.context_captured_at_value",
                &[
                    ("timestamp", context.captured_at.to_rfc3339()),
                    (
                        "source",
                        crate::localization::text(stat_source_key(context.captured_at_source)),
                    ),
                ],
            ),
        ),
        value(
            "lance.index_lab.context_warm_state",
            crate::localization::text(warm_state_key(context.warm_state)).to_string(),
        ),
        value(
            "lance.index_lab.context_cache_state",
            sourced_string(&context.cache_state),
        ),
        value(
            "lance.index_lab.context_cpu",
            format!(
                "{} / {} / {}",
                sourced_string(&context.hardware.operating_system),
                sourced_string(&context.hardware.architecture),
                sourced_string(&context.hardware.logical_cpu_count)
            ),
        ),
        value(
            "lance.index_lab.context_cpu_model",
            sourced_string(&context.hardware.cpu_model),
        ),
        value(
            "lance.index_lab.context_memory",
            sourced_string(&context.hardware.memory_bytes),
        ),
        value(
            "lance.index_lab.context_exact_budget",
            format!(
                "{} / {}",
                report.exact_budget.scans_used, report.exact_budget.max_scans
            ),
        ),
        value(
            "lance.index_lab.context_query_set",
            context_query_set_text(report.query_set.queries.len(), report.query_set.seed),
        ),
    ];
    metadata_grid(
        vec![
            text_column(
                &crate::localization::text("lance.index_lab.context_property_column"),
                "Utf8",
            ),
            text_column(
                &crate::localization::text("lance.index_lab.context_value_column"),
                "Utf8",
            ),
        ],
        rows,
        cx,
    )
}

pub(super) fn context_backend_text(backend: sqlly_lance::BackendKind) -> String {
    crate::localization::text(match backend {
        sqlly_lance::BackendKind::RawLance => "lance.index_lab.context_backend_raw",
        sqlly_lance::BackendKind::EmbeddedLanceDb => "lance.index_lab.context_backend_embedded",
    })
}

pub(super) fn context_sdk_text(sdk: &sqlly_lance::SdkVersions) -> String {
    let lancedb = sdk
        .lancedb
        .as_deref()
        .map(str::to_owned)
        .unwrap_or_else(|| crate::localization::text("lance.index_lab.context_sdk_not_built"));
    crate::localization::format(
        "lance.index_lab.context_sdk_value",
        &[
            ("arrow", sdk.arrow.as_str()),
            ("datafusion", sdk.datafusion.as_str()),
            ("lance", sdk.lance.as_str()),
            ("lancedb", lancedb.as_str()),
        ],
    )
}

pub(super) fn context_query_set_text(count: usize, seed: u64) -> String {
    crate::localization::format(
        "lance.index_lab.context_query_set_value",
        &[
            ("count", &crate::localization::count(count)),
            ("seed", &seed.to_string()),
        ],
    )
}

pub(super) fn sourced_string(metric: &sqlly_services::index_lab::SourcedMetric<String>) -> String {
    metric
        .value
        .clone()
        .or_else(|| metric.reason.clone())
        .unwrap_or_else(|| {
            crate::localization::text("lance.search_lab.metric_not_available").to_string()
        })
}

#[cfg(test)]
mod idle_column_tests {
    use super::*;

    fn named(name: &str) -> ResultColumn {
        ResultColumn {
            name: name.to_string(),
            data_type: "Utf8".to_string(),
            nullable: true,
        }
    }

    #[test]
    fn empty_and_zero_columns_drop_but_the_measured_ones_stay() {
        let columns: Vec<ResultColumn> = (0..14).map(|index| named(&index.to_string())).collect();
        let row = |failed: i64, settings: &str| {
            let mut row: Vec<CellValue> =
                (0..14).map(|_| CellValue::String(String::new())).collect();
            row[6] = CellValue::String(settings.to_string());
            row[7] = CellValue::I64(0);
            row[8] = CellValue::I64(0);
            row[9] = CellValue::I64(failed);
            row[10] = CellValue::I64(0);
            row
        };
        let (columns, rows) = without_idle_columns(
            columns,
            vec![row(0, ""), row(2, "nprobes=20")],
            &ALWAYS_SHOWN_CONFIGURATION_COLUMNS,
        );
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(
            names,
            ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "13"]
        );
        assert!(rows.iter().all(|row| row.len() == names.len()));
        assert_eq!(rows[1][9], CellValue::I64(2));
    }

    #[test]
    fn query_grid_drops_missed_ids_and_detail_when_no_query_has_any() {
        let columns: Vec<ResultColumn> = (0..6).map(|index| named(&index.to_string())).collect();
        let row = |missed: &str| {
            vec![
                CellValue::String("q1".to_string()),
                CellValue::String("Succeeded".to_string()),
                CellValue::Null,
                CellValue::String(String::new()),
                CellValue::String(missed.to_string()),
                CellValue::String(String::new()),
            ]
        };
        let (columns, _) = without_idle_columns(
            columns.clone(),
            vec![row(""), row("")],
            &ALWAYS_SHOWN_QUERY_COLUMNS,
        );
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, ["0", "1", "2", "3"]);
        let all: Vec<ResultColumn> = (0..6).map(|index| named(&index.to_string())).collect();
        let (columns, rows) =
            without_idle_columns(all, vec![row(""), row("7, 9")], &ALWAYS_SHOWN_QUERY_COLUMNS);
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, ["0", "1", "2", "3", "4"]);
        assert_eq!(rows[1][4], CellValue::String("7, 9".to_string()));
    }

    #[test]
    fn context_grid_helpers_use_localized_strings() {
        assert_eq!(
            context_backend_text(sqlly_lance::BackendKind::RawLance),
            crate::localization::text("lance.index_lab.context_backend_raw")
        );
        assert_eq!(
            context_backend_text(sqlly_lance::BackendKind::EmbeddedLanceDb),
            crate::localization::text("lance.index_lab.context_backend_embedded")
        );
        let sdk = sqlly_lance::SdkVersions {
            arrow: "54".into(),
            datafusion: "45".into(),
            lance: "0.24".into(),
            lancedb: None,
        };
        assert!(context_sdk_text(&sdk).contains(&crate::localization::text(
            "lance.index_lab.context_sdk_not_built"
        )));
        assert_eq!(
            context_query_set_text(25, 42),
            crate::localization::format(
                "lance.index_lab.context_query_set_value",
                &[
                    ("count", &crate::localization::count(25)),
                    ("seed", &"42".to_string()),
                ],
            )
        );
    }
}
