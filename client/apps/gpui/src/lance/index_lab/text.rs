//! Localized labels for Index Autopsy enums and validation errors.

use super::index_lab_model::AnnLaneParameter;
use super::*;

pub(super) fn mode_key(mode: IndexLabMode) -> &'static str {
    match mode {
        IndexLabMode::Exact => "lance.index_lab.mode_exact",
        IndexLabMode::Approximate => "lance.index_lab.mode_approximate",
    }
}

pub(super) fn outcome_key(outcome: ConfigurationOutcome) -> &'static str {
    match outcome {
        ConfigurationOutcome::Completed => "lance.index_lab.outcome_completed",
        ConfigurationOutcome::Partial => "lance.index_lab.outcome_partial",
        ConfigurationOutcome::Cancelled => "lance.index_lab.outcome_cancelled",
        ConfigurationOutcome::Censored => "lance.index_lab.outcome_censored",
        ConfigurationOutcome::SkippedUnsupported => "lance.index_lab.outcome_skipped",
    }
}

pub(super) fn query_status_key(status: QueryBenchmarkStatus) -> &'static str {
    match status {
        QueryBenchmarkStatus::Succeeded => "lance.index_lab.query_succeeded",
        QueryBenchmarkStatus::Failed => "lance.index_lab.query_failed",
        QueryBenchmarkStatus::Cancelled => "lance.index_lab.query_cancelled",
        QueryBenchmarkStatus::Censored => "lance.index_lab.query_censored",
        QueryBenchmarkStatus::SkippedUnsupported => "lance.index_lab.query_skipped",
    }
}

pub(super) fn attempt_status_key(status: sqlly_services::index_lab::AttemptStatus) -> &'static str {
    match status {
        sqlly_services::index_lab::AttemptStatus::Succeeded => "lance.index_lab.attempt_succeeded",
        sqlly_services::index_lab::AttemptStatus::Failed => "lance.index_lab.attempt_failed",
        sqlly_services::index_lab::AttemptStatus::Cancelled => "lance.index_lab.attempt_cancelled",
    }
}

pub(super) fn execution_key(execution: &'static str) -> &'static str {
    match execution {
        "exact" => "lance.index_lab.execution_exact",
        "ann" => "lance.index_lab.execution_ann",
        "full_text" => "lance.index_lab.execution_full_text",
        "hybrid_rrf" => "lance.index_lab.execution_hybrid",
        _ => "lance.index_lab.execution_unknown",
    }
}

pub(super) fn stat_source_key(source: StatSource) -> &'static str {
    match source {
        StatSource::Engine => "lance.index_lab.source_engine",
        StatSource::Environment => "lance.index_lab.source_environment",
        StatSource::Measured => "lance.index_lab.source_measured",
        StatSource::Derived => "lance.index_lab.source_derived",
        StatSource::FixtureDeclared => "lance.index_lab.source_fixture",
        StatSource::NotAvailable => "lance.index_lab.source_not_available",
    }
}

pub(super) fn warm_state_key(state: sqlly_retrieval::WarmState) -> &'static str {
    match state {
        sqlly_retrieval::WarmState::Cold => "lance.index_lab.warm_cold",
        sqlly_retrieval::WarmState::Warm => "lance.index_lab.warm_warm",
        sqlly_retrieval::WarmState::Unknown => "lance.index_lab.warm_unknown",
    }
}

pub(super) fn metric_status_key(status: MetricStatus) -> &'static str {
    match status {
        MetricStatus::Available => "lance.search_lab.metric_available",
        MetricStatus::Incomplete => "lance.search_lab.metric_incomplete",
        MetricStatus::NotApplicable => "lance.search_lab.metric_not_applicable",
    }
}

pub(super) fn issue_kind_key(kind: BenchmarkSampleIssueKind) -> &'static str {
    match kind {
        BenchmarkSampleIssueKind::NullVector => "lance.index_lab.issue_null_vector",
        BenchmarkSampleIssueKind::NullComponent => "lance.index_lab.issue_null_component",
        BenchmarkSampleIssueKind::NonFiniteComponent => "lance.index_lab.issue_non_finite",
        BenchmarkSampleIssueKind::DimensionMismatch => "lance.index_lab.issue_dimension_mismatch",
    }
}

/// A configuration's readable name: the lanes SQLLY names itself
/// (`exact`, `ann_current`, `ann_nprobes_8`, `ann_lane_3`) in words, a
/// lane the user named as typed. A candidate index prefix
/// (`candidate/ann_current`) is kept and the lane after it translated.
pub(super) fn configuration_label(id: &str) -> String {
    if let Some((candidate, lane)) = id.rsplit_once('/') {
        return format!("{candidate} / {}", configuration_label(lane));
    }
    if id == "exact" {
        return crate::localization::text("lance.index_lab.configuration_exact");
    }
    if id == "ann_current" {
        return crate::localization::text("lance.index_lab.configuration_current");
    }
    if let Some(nprobes) = id
        .strip_prefix("ann_nprobes_")
        .filter(|rest| rest.parse::<u32>().is_ok())
    {
        return crate::localization::format(
            "lance.index_lab.configuration_nprobes",
            &[("nprobes", nprobes)],
        );
    }
    if let Some(number) = id
        .strip_prefix("ann_lane_")
        .filter(|rest| rest.parse::<u32>().is_ok())
    {
        return crate::localization::format(
            "lance.index_lab.configuration_lane",
            &[("number", number)],
        );
    }
    id.to_string()
}

/// Several configurations' readable names, comma-separated.
pub(super) fn configuration_labels(ids: &[String]) -> String {
    ids.iter()
        .map(|id| configuration_label(id))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(super) fn pareto_text(row: &ConfigurationRow) -> String {
    match row.pareto {
        Some(true) => crate::localization::text("lance.index_lab.pareto_optimal").to_string(),
        Some(false) if !row.dominated_by.is_empty() => crate::localization::format(
            "lance.index_lab.pareto_dominated",
            &[("ids", &configuration_labels(&row.dominated_by))],
        )
        .to_string(),
        Some(false) => {
            crate::localization::text("lance.index_lab.pareto_dominated_unnamed").to_string()
        }
        None => match &row.exclusion {
            Some(reason) => crate::localization::format(
                "lance.index_lab.pareto_excluded",
                &[("reason", reason)],
            )
            .to_string(),
            None => crate::localization::text("lance.index_lab.pareto_not_evaluated").to_string(),
        },
    }
}

pub(super) fn validation_text(error: &IndexLabValidation) -> String {
    match error {
        IndexLabValidation::VectorColumnRequired => {
            crate::localization::text("lance.index_lab.validation_vector_column_required")
        }
        IndexLabValidation::IdColumnRequired => {
            crate::localization::text("lance.index_lab.validation_id_column_required")
        }
        IndexLabValidation::SameColumn => {
            crate::localization::text("lance.index_lab.validation_same_column")
        }
        IndexLabValidation::TopK => crate::localization::text("lance.index_lab.validation_top_k"),
        IndexLabValidation::QueryBudget => {
            crate::localization::text("lance.index_lab.validation_query_budget")
        }
        IndexLabValidation::CandidateBudget => {
            crate::localization::text("lance.index_lab.validation_candidate_budget")
        }
        IndexLabValidation::RowBudget => {
            crate::localization::text("lance.index_lab.validation_row_budget")
        }
        IndexLabValidation::BudgetOrder => {
            crate::localization::text("lance.index_lab.validation_budget_order")
        }
        IndexLabValidation::SamplingTooLarge => {
            crate::localization::text("lance.index_lab.validation_sampling_too_large")
        }
        IndexLabValidation::Seed => crate::localization::text("lance.index_lab.validation_seed"),
        IndexLabValidation::Repetitions => {
            crate::localization::text("lance.index_lab.validation_repetitions")
        }
        IndexLabValidation::LaneIdEmpty => {
            crate::localization::text("lance.index_lab.validation_lane_id_empty")
        }
        IndexLabValidation::LaneIdDuplicate(lane) => crate::localization::format(
            "lance.index_lab.validation_lane_id_duplicate",
            &[("lane", &configuration_label(lane))],
        ),
        IndexLabValidation::LaneNameReserved(lane) => crate::localization::format(
            "lance.index_lab.validation_lane_name_reserved",
            &[("lane", lane)],
        ),
        IndexLabValidation::LaneLimit => {
            crate::localization::text("lance.index_lab.validation_lane_limit")
        }
        IndexLabValidation::LaneParameter { lane, parameter } => {
            let message = crate::localization::text(match parameter {
                AnnLaneParameter::Nprobes => "lance.index_lab.validation_lane_nprobes",
                AnnLaneParameter::RefineFactor => "lance.index_lab.validation_lane_refine_factor",
                AnnLaneParameter::Ef => "lance.index_lab.validation_lane_ef",
            });
            crate::localization::format(
                "lance.index_lab.validation_lane_parameter",
                &[("lane", &configuration_label(lane)), ("message", &message)],
            )
        }
        IndexLabValidation::ConsentRequired => {
            crate::localization::text("lance.index_lab.validation_consent_required")
        }
        IndexLabValidation::NotPrepared => {
            crate::localization::text("lance.index_lab.validation_not_prepared")
        }
        IndexLabValidation::HistoricalCheckout => {
            crate::localization::text("lance.index_lab.validation_historical_checkout")
        }
    }
    .to_string()
}

pub(super) fn rehearsal_validation_text(error: RehearsalValidation) -> String {
    crate::localization::text(match error {
        RehearsalValidation::Partitions => "lance.index_lab.validation_partitions",
        RehearsalValidation::IndexName => "lance.index_lab.validation_index_name",
        RehearsalValidation::CopyLimit => "lance.index_lab.validation_copy_limit",
    })
    .to_string()
}
