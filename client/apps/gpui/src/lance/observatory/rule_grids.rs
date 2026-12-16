//! Grids for validation rules, drift flags, sampled component and density
//! statistics, and the batch-repair review queue.

use sqlly_services::embedding_lab::{
    BatchRepairPlan, ComponentDistributions, NeighborDensity, RuleDetail, RuleResult,
    ValidationRule,
};

use super::rules_model::{
    RuleKind, anomaly_class_name, check_parameters, evidence_key, interval_method_key,
    interval_parts,
};
use super::*;
use crate::lance::view_support::optional_f64;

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

pub(super) fn rule_kind_key(kind: RuleKind) -> &'static str {
    match kind {
        RuleKind::MaxAnomalyFraction => "lance.observatory.rule_kind_anomaly_fraction",
        RuleKind::NormMeanRange => "lance.observatory.rule_kind_norm_mean_range",
        RuleKind::ExpectedDimensions => "lance.observatory.rule_kind_dimensions",
        RuleKind::RequireModelProvenance => "lance.observatory.rule_kind_provenance",
        RuleKind::MaxLabelShare => "lance.observatory.rule_kind_max_label_share",
        RuleKind::MinLabelShare => "lance.observatory.rule_kind_min_label_share",
        RuleKind::MaxAbsMeanNormShift => "lance.observatory.rule_kind_norm_shift",
        RuleKind::MinMeanCosineToBaseline => "lance.observatory.rule_kind_cosine",
        RuleKind::MinNeighborhoodAgreement => "lance.observatory.rule_kind_neighborhood",
        RuleKind::MaxChangedFraction => "lance.observatory.rule_kind_changed_fraction",
        RuleKind::MaxLabelShareShift => "lance.observatory.rule_kind_label_shift",
    }
}

/// "0.1000 to 0.2000 (95%, Wilson, n = 512)", or "not bounded" when the
/// sample was too small.
pub(super) fn interval_text(result: &RuleResult) -> String {
    let Some(uncertainty) = &result.uncertainty else {
        return String::new();
    };
    match interval_parts(uncertainty) {
        Some((lower, upper, confidence, sample)) => crate::localization::format(
            "lance.observatory.interval_text",
            &[
                ("lower", &lower),
                ("upper", &upper),
                ("confidence", &confidence),
                (
                    "method",
                    &crate::localization::text(interval_method_key(uncertainty.method)),
                ),
                ("sample", &sample),
            ],
        ),
        None => crate::localization::format(
            "lance.observatory.interval_unbounded",
            &[(
                "sample",
                &crate::lance::view_support::grid_count(uncertainty.sample_size),
            )],
        ),
    }
}

pub(super) fn rule_list_grid(
    rules: &[ValidationRule],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.observatory.rule_id_column", "Utf8"),
        column("lance.observatory.rule_kind_column", "Utf8"),
        column("lance.observatory.rule_parameters_column", "Utf8"),
        column("lance.observatory.rule_description_column", "Utf8"),
    ];
    let rows = rules
        .iter()
        .map(|rule| {
            vec![
                CellValue::String(rule.id.clone()),
                CellValue::String(
                    crate::localization::text(rule_kind_key(RuleKind::of(&rule.check))).to_string(),
                ),
                CellValue::String(check_parameters(&rule.check)),
                CellValue::String(rule.description.clone()),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

/// A rule result's detail in the active language, from the backend's
/// structured detail; older reports without one keep their stored text.
pub(super) fn rule_detail_text(result: &RuleResult) -> String {
    // A grid cell: its numbers use the results grid's marks.
    use crate::lance::view_support::{grid_count as count, grid_decimal as decimal};
    use crate::localization::{format, text};
    let Some(detail) = &result.detail_kind else {
        return result.detail.clone();
    };
    match detail {
        RuleDetail::NoValidVectors => text("lance.observatory.rule_detail.no_valid_vectors"),
        RuleDetail::MeanNorm { mean } => format(
            "lance.observatory.rule_detail.mean_norm",
            &[(
                "mean",
                decimal(*mean, crate::lance::view_support::SCORE_DECIMALS),
            )],
        ),
        RuleDetail::Dimensions { actual, expected } => format(
            "lance.observatory.rule_detail.dimensions",
            &[("actual", count(actual)), ("expected", count(expected))],
        ),
        RuleDetail::NoModelProvenance => text("lance.observatory.rule_detail.no_model_provenance"),
        RuleDetail::ModelProvenance { model } => format(
            "lance.observatory.rule_detail.model_provenance",
            &[("model", model.as_str())],
        ),
        RuleDetail::NoLabelColumn => text("lance.observatory.rule_detail.no_label_column"),
        RuleDetail::LargestLabel { label } => format(
            "lance.observatory.rule_detail.largest_label",
            &[("label", label.as_str())],
        ),
        RuleDetail::NoComparisonVersion => {
            text("lance.observatory.rule_detail.no_comparison_version")
        }
        RuleDetail::NoValidVectorsInVersion => {
            text("lance.observatory.rule_detail.no_valid_vectors_in_version")
        }
        RuleDetail::MeanNormShift { delta } => {
            let value = decimal(*delta, crate::lance::view_support::SCORE_DECIMALS);
            let signed = if *delta > 0.0 {
                std::format!("+{value}")
            } else {
                value
            };
            format(
                "lance.observatory.rule_detail.mean_norm_shift",
                &[("delta", signed)],
            )
        }
        RuleDetail::LabelShareShift { label } => format(
            "lance.observatory.rule_detail.label_share_shift",
            &[("label", label.as_str())],
        ),
        RuleDetail::NotEnoughMatchedIds => {
            text("lance.observatory.rule_detail.not_enough_matched_ids")
        }
        RuleDetail::NoRowsProfiled => text("lance.observatory.rule_detail.no_rows_profiled"),
        RuleDetail::ProfiledRows { count: part, total } => format(
            "lance.observatory.rule_detail.profiled_rows",
            &[("count", count(part)), ("total", count(total))],
        ),
    }
}

/// Rule results with their interval and evidence scope. Status is a word,
/// never only a colour.
pub(super) fn rule_result_grid(
    results: &[RuleResult],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.observatory.rule_column", "Utf8"),
        column("lance.observatory.status_column", "Utf8"),
        column("lance.observatory.observed_column", "Float64"),
        column("lance.observatory.interval_column", "Utf8"),
        column("lance.observatory.evidence_column", "Utf8"),
        column("lance.observatory.detail_column", "Utf8"),
    ];
    let rows = results
        .iter()
        .map(|result| {
            let rule = if result.description.is_empty() {
                result.rule_id.clone()
            } else {
                format!("{} · {}", result.rule_id, result.description)
            };
            vec![
                CellValue::String(rule),
                CellValue::String(
                    crate::localization::text(rule_status_key(result.status)).to_string(),
                ),
                optional_f64(result.observed),
                CellValue::String(interval_text(result)),
                CellValue::String(
                    crate::localization::text(evidence_key(result.evidence)).to_string(),
                ),
                CellValue::String(rule_detail_text(result)),
            ]
        })
        .collect();
    let grid = grid(columns, rows, cx)?;
    // The measured value at the precision of its interval, not the grid's
    // six-decimal default.
    crate::lance::view_support::score_columns(&grid, &[2], cx);
    Some(grid)
}

pub(super) fn component_grid(
    components: &ComponentDistributions,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.observatory.component_index_column", "UInt64"),
        column("lance.observatory.component_mean_column", "Float64"),
        column("lance.observatory.component_std_column", "Float64"),
        column("lance.observatory.component_min_column", "Float64"),
        column("lance.observatory.component_p05_column", "Float64"),
        column("lance.observatory.component_p50_column", "Float64"),
        column("lance.observatory.component_p95_column", "Float64"),
        column("lance.observatory.component_max_column", "Float64"),
        column("lance.observatory.component_zero_column", "Float64"),
    ];
    let rows = components
        .components
        .iter()
        .map(|component| {
            vec![
                CellValue::I64(component.index as i64),
                CellValue::F64(component.mean),
                CellValue::F64(component.std_dev),
                CellValue::F64(component.min),
                CellValue::F64(component.p05),
                CellValue::F64(component.p50),
                CellValue::F64(component.p95),
                CellValue::F64(component.max),
                CellValue::F64(component.zero_fraction),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

/// Densest and sparsest sampled points, tagged so the list reads without
/// colour.
pub(super) fn density_grid(
    density: &NeighborDensity,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.observatory.density_group_column", "Utf8"),
        column("lance.observatory.id_column", "Utf8"),
        column("lance.observatory.density_nearest_column", "Float64"),
        column("lance.observatory.density_mean_k_column", "Float64"),
    ];
    let dense = crate::localization::text("lance.observatory.density_dense");
    let sparse = crate::localization::text("lance.observatory.density_sparse");
    let rows = density
        .densest
        .iter()
        .map(|point| (dense.to_string(), point))
        .chain(
            density
                .sparsest
                .iter()
                .map(|point| (sparse.to_string(), point)),
        )
        .map(|(group, point)| {
            vec![
                CellValue::String(group),
                CellValue::String(point.id.clone()),
                CellValue::F64(point.nearest),
                CellValue::F64(point.mean_k),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}

pub(super) fn review_queue_grid(
    plan: &BatchRepairPlan,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let columns = vec![
        column("lance.observatory.id_column", "Utf8"),
        column("lance.observatory.repair_classes_column", "Utf8"),
    ];
    let rows = plan
        .review_queue
        .iter()
        .map(|entry| {
            vec![
                CellValue::String(entry.id.clone()),
                CellValue::String(
                    entry
                        .classes
                        .iter()
                        .map(|class| anomaly_class_name(*class))
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            ]
        })
        .collect();
    grid(columns, rows, cx)
}
