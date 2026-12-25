//! Localized labels for Search Lab statuses, metrics and validation errors.

use super::*;
use crate::lance::query_input_ui::embedder_issue_text;

/// Display label for a canonical lane ID (`"baseline"`, `"candidate-N"`,
/// or any custom lane ID from a saved preset or result).
pub(super) fn lane_display_name(lane_id: &str) -> String {
    if lane_id == "baseline" {
        return crate::localization::text("lance.search_lab.baseline_lane");
    }
    if let Some(number) = lane_id
        .strip_prefix("candidate-")
        .and_then(|rest| rest.parse::<usize>().ok())
    {
        return crate::localization::format(
            "lance.search_lab.candidate_lane_default",
            &[("number", number)],
        );
    }
    lane_id.to_owned()
}

pub(super) fn execution_status_key(status: ExecutionStatus) -> &'static str {
    match status {
        ExecutionStatus::Succeeded => "lance.search_lab.execution_succeeded",
        ExecutionStatus::Failed => "lance.search_lab.execution_failed",
        ExecutionStatus::Cancelled => "lance.search_lab.execution_cancelled",
        ExecutionStatus::Partial => "lance.search_lab.execution_partial",
        ExecutionStatus::NotRun => "lance.search_lab.execution_not_run",
    }
}

/// Exact or ANN as the engine recorded it for the run.
pub(super) fn execution_key(execution: Option<ExecutionMode>) -> &'static str {
    match execution {
        Some(ExecutionMode::Exact) => "lance.search_lab.run_execution_exact",
        Some(ExecutionMode::Approximate) => "lance.search_lab.run_execution_ann",
        None => "lance.search_lab.run_execution_unknown",
    }
}

pub(super) fn lane_execution_key(execution: LaneExecution) -> &'static str {
    match execution {
        LaneExecution::Exact => "lance.search_lab.lane_execution_exact",
        LaneExecution::Approximate => "lance.search_lab.lane_execution_ann",
        LaneExecution::Mixed => "lance.search_lab.lane_execution_mixed",
        LaneExecution::Unknown => "lance.search_lab.lane_execution_unknown",
    }
}

pub(super) fn rank_change_key(change: RankChange) -> &'static str {
    match change {
        RankChange::Added => "lance.search_lab.rank_added",
        RankChange::Removed => "lance.search_lab.rank_removed",
        RankChange::Moved => "lance.search_lab.rank_moved",
        RankChange::Unchanged => "lance.search_lab.rank_unchanged",
    }
}

pub(super) fn membership_key(membership: HitMembership) -> &'static str {
    match membership {
        HitMembership::Overlap => "lance.search_lab.membership_overlap",
        HitMembership::BaselineExclusive => "lance.search_lab.membership_baseline_exclusive",
        HitMembership::CandidateExclusive => "lance.search_lab.membership_candidate_exclusive",
    }
}

pub(super) fn tie_key(tie: TieSensitivity) -> &'static str {
    match tie {
        TieSensitivity::NotApplicable => "lance.search_lab.tie_not_applicable",
        TieSensitivity::NotSensitive => "lance.search_lab.tie_not_sensitive",
        TieSensitivity::Sensitive => "lance.search_lab.tie_sensitive",
        TieSensitivity::Unknown => "lance.search_lab.tie_unknown",
    }
}

pub(super) fn metric_status_key(status: MetricStatus) -> &'static str {
    match status {
        MetricStatus::Available => "lance.search_lab.metric_available",
        MetricStatus::Incomplete => "lance.search_lab.metric_incomplete",
        MetricStatus::NotApplicable => "lance.search_lab.metric_not_applicable",
    }
}

/// "1 query · 2 lanes" / "3 queries · 2 lanes". A lab always has a baseline
/// and at least one candidate, so only the query count needs a singular.
pub(super) fn setup_scope_key(queries: usize) -> &'static str {
    if queries == 1 {
        "lance.search_lab.setup_scope_one_query"
    } else {
        "lance.search_lab.setup_scope"
    }
}

pub(super) fn setup_scope_text(queries: usize, lanes: usize) -> String {
    crate::localization::format(
        setup_scope_key(queries),
        &[
            ("queries", &crate::localization::count(queries)),
            ("lanes", &crate::localization::count(lanes)),
        ],
    )
}

pub(super) fn metric_text(name: &str) -> String {
    let key = metric_key(name);
    if key == "lance.search_lab.metric_unknown" {
        name.to_owned()
    } else {
        crate::localization::text(key)
    }
}

pub(super) fn metric_key(name: &str) -> &'static str {
    use sqlly_retrieval::{
        HIT_AT_K, JUDGMENT_COVERAGE, LATENCY_P50_NANOS, LATENCY_P95_NANOS, MRR_AT_K, NDCG_AT_K,
        NO_RESULT_RATE, PRECISION_AT_K, RECALL_AT_K,
    };
    match name {
        HIT_AT_K => "lance.search_lab.metric_hit_at_k",
        PRECISION_AT_K => "lance.search_lab.metric_precision_at_k",
        RECALL_AT_K => "lance.search_lab.metric_recall_at_k",
        MRR_AT_K => "lance.search_lab.metric_mrr_at_k",
        NDCG_AT_K => "lance.search_lab.metric_ndcg_at_k",
        NO_RESULT_RATE => "lance.search_lab.metric_no_result_rate",
        JUDGMENT_COVERAGE => "lance.search_lab.metric_judgment_coverage",
        LATENCY_P50_NANOS => "lance.search_lab.metric_latency_p50",
        LATENCY_P95_NANOS => "lance.search_lab.metric_latency_p95",
        sqlly_retrieval::EXTERNAL_COST_TOTAL => "lance.search_lab.metric_external_cost",
        sqlly_retrieval::EXTERNAL_CALL_COUNT => "lance.search_lab.metric_external_calls",
        _ => "lance.search_lab.metric_unknown",
    }
}

pub(super) fn judgment_source_key(source: &JudgmentSource) -> &'static str {
    match source {
        JudgmentSource::Human => "lance.search_lab.judgment_human",
        JudgmentSource::Imported => "lance.search_lab.judgment_imported",
        JudgmentSource::Llm { .. } => "lance.search_lab.judgment_llm",
        JudgmentSource::FixtureDeclared => "lance.search_lab.judgment_fixture",
    }
}

pub(super) fn lab_validation_text(error: &LabValidation) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(Theme::error())
        .text_size(px(Theme::font_size_ratio(0.85)))
        .child(lab_validation_message(error))
        .into_any_element()
}

pub(crate) fn lab_validation_message(error: &LabValidation) -> String {
    match error {
        LabValidation::QueryBounds { max } => crate::localization::format(
            "lance.search_lab.invalid_query_bounds",
            &[("max", &max.to_string())],
        ),
        LabValidation::LaneBounds { max } => crate::localization::format(
            "lance.search_lab.invalid_lane_bounds",
            &[("max", &max.to_string())],
        ),
        LabValidation::LaneRemoval => {
            crate::localization::text("lance.search_lab.lane_removal_invalid")
        }
        LabValidation::UnknownLane => crate::localization::text("lance.search_lab.unknown_lane"),
        LabValidation::UnknownQuery => crate::localization::text("lance.search_lab.unknown_query"),
        LabValidation::TopK { max } => crate::localization::format(
            "lance.search_lab.invalid_top_k",
            &[("max", &max.to_string())],
        ),
        LabValidation::EvaluationK { required } => crate::localization::format(
            "lance.search_lab.evaluation_k_required",
            &[("required", &crate::localization::count(required))],
        ),
        LabValidation::RecordId => crate::localization::text("lance.search_lab.invalid_record_id"),
        LabValidation::Grade => crate::localization::text("lance.search_lab.invalid_grade"),
        LabValidation::ProtectedJudgment => {
            crate::localization::text("lance.search_lab.protected_judgment")
        }
        LabValidation::ResultRequired => {
            crate::localization::text("lance.search_lab.result_required")
        }
        LabValidation::Spec(error) => {
            crate::localization::format("lance.search_lab.invalid_spec", &[("error", error)])
        }
        LabValidation::ExecutionUnavailable => {
            crate::localization::text("lance.search_lab.execution_unavailable")
        }
        LabValidation::MetricUnavailable => {
            crate::localization::text("lance.search_lab.metric_unavailable")
        }
        LabValidation::QueryText { max } => crate::localization::format(
            "lance.search_lab.invalid_query_text",
            &[("max", &max.to_string())],
        ),
        LabValidation::DuplicateQuery => {
            crate::localization::text("lance.search_lab.duplicate_query")
        }
        LabValidation::QueryRemoval => {
            crate::localization::text("lance.search_lab.query_removal_invalid")
        }
        LabValidation::ModeUnavailable => {
            crate::localization::text("lance.search_lab.query_mode_unavailable")
        }
        LabValidation::Embedder(issue) => embedder_issue_text(issue),
        LabValidation::LatencyBudget => {
            crate::localization::text("lance.search_lab.invalid_latency_budget")
        }
        LabValidation::CostBudget => {
            crate::localization::text("lance.search_lab.invalid_cost_budget")
        }
        LabValidation::CostRate(error) => crate::localization::format(
            "lance.search_lab.invalid_cost_rate",
            &[("error", &crate::localization::message(error))],
        ),
        LabValidation::FullTextUnavailable => {
            crate::localization::text("lance.search_lab.full_text_unavailable")
        }
        LabValidation::FtsField => crate::localization::text("lance.search_lab.fts_field_required"),
        LabValidation::HybridVector { dimensions } => crate::localization::format(
            "lance.search_lab.invalid_hybrid_vector",
            &[("dimensions", &dimensions.to_string())],
        ),
        LabValidation::RankConstant => {
            crate::localization::text("lance.search_lab.invalid_rank_constant")
        }
        LabValidation::LinearWeight => {
            crate::localization::text("lance.search_lab.invalid_linear_weight")
        }
        LabValidation::Reranker(message) => message.clone(),
        LabValidation::HybridUnavailable => {
            crate::localization::text("lance.search_lab.hybrid_unavailable")
        }
        LabValidation::QueryId { max } => crate::localization::format(
            "lance.search_lab.invalid_query_id",
            &[("max", &max.to_string())],
        ),
        LabValidation::DuplicateQueryId => {
            crate::localization::text("lance.search_lab.duplicate_query_id")
        }
        LabValidation::QueryVector { dimensions } => crate::localization::format(
            "lance.search_lab.invalid_query_vector",
            &[("dimensions", &dimensions.to_string())],
        ),
        LabValidation::UnknownVersion { version } => crate::localization::format(
            "lance.search_lab.unknown_lane_version",
            &[("version", &version.to_string())],
        ),
        LabValidation::QueryFilter { max } => crate::localization::format(
            "lance.search_lab.invalid_query_filter",
            &[("max", &max.to_string())],
        ),
    }
}

fn format_hybrid_components(components: &[lab_inputs_model::HybridComponentRanks]) -> String {
    let rank = |rank: Option<u64>| rank.map_or_else(|| "—".to_owned(), |r| r.to_string());
    if components.is_empty() {
        crate::localization::text("lance.search_lab.score_note_components_not_measured")
    } else {
        components
            .iter()
            .map(|hit| {
                crate::localization::format(
                    "lance.search_lab.score_note_component_hit",
                    &[
                        ("fused_rank", &hit.fused_rank.to_string()),
                        ("record_id", &hit.record_id),
                        ("vector_rank", &rank(hit.vector_rank)),
                        ("full_text_rank", &rank(hit.full_text_rank)),
                    ],
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn append_reranker_suffix(
    base: String,
    reranker: Option<&sqlly_retrieval::RerankerMetadata>,
) -> String {
    let Some(meta) = reranker else {
        return base;
    };
    let suffix = crate::localization::format(
        "lance.search_lab.score_note_reranker",
        &[
            ("provider", meta.provider.as_str()),
            ("model", meta.model.as_str()),
        ],
    );
    format!("{base} · {suffix}")
}

pub(super) fn lane_score_note_text(lane: &str, note: &lab_inputs_model::LaneScoreNote) -> String {
    match note {
        lab_inputs_model::LaneScoreNote::FullTextBm25 { field } => crate::localization::format(
            "lance.search_lab.score_note_full_text",
            &[("lane", lane), ("field", field)],
        ),
        lab_inputs_model::LaneScoreNote::HybridRrf {
            rank_constant,
            field,
            reranker,
            components,
        } => {
            let measured = format_hybrid_components(components);
            let base = crate::localization::format(
                "lance.search_lab.score_note_hybrid",
                &[
                    ("lane", lane),
                    ("rank_constant", &rank_constant.to_string()),
                    ("field", field),
                    ("components", &measured),
                ],
            );
            append_reranker_suffix(base, reranker.as_ref())
        }
        lab_inputs_model::LaneScoreNote::HybridLinear {
            vector_weight,
            field,
            reranker,
            components,
        } => {
            let measured = format_hybrid_components(components);
            let vector_pct = (vector_weight * 100.0).round() as u32;
            let fts_pct = 100u32.saturating_sub(vector_pct);
            let base = crate::localization::format(
                "lance.search_lab.score_note_hybrid_linear",
                &[
                    ("lane", lane),
                    ("vector_pct", &vector_pct.to_string()),
                    ("fts_pct", &fts_pct.to_string()),
                    ("field", field),
                    ("components", &measured),
                ],
            );
            append_reranker_suffix(base, reranker.as_ref())
        }
    }
}

pub(super) fn lab_code_filename(language: RetrievalCodeLanguage) -> &'static str {
    match language {
        RetrievalCodeLanguage::Python => "sqlly-search-lab.py",
        RetrievalCodeLanguage::Rust => "sqlly-search-lab.rs",
        RetrievalCodeLanguage::TypeScript => "sqlly-search-lab.ts",
    }
}

#[cfg(test)]
mod tests {
    use super::lane_display_name;

    #[test]
    fn lane_display_name_localizes_canonical_ids_and_preserves_custom_names() {
        assert_eq!(
            lane_display_name("baseline"),
            crate::localization::text("lance.search_lab.baseline_lane")
        );
        assert_eq!(
            lane_display_name("candidate-1"),
            crate::localization::format(
                "lance.search_lab.candidate_lane_default",
                &[("number", 1)]
            )
        );
        assert_eq!(
            lane_display_name("candidate-12"),
            crate::localization::format(
                "lance.search_lab.candidate_lane_default",
                &[("number", 12)]
            )
        );
        assert_eq!(lane_display_name("my-custom-lane"), "my-custom-lane");
        assert_eq!(lane_display_name("candidate-abc"), "candidate-abc");
    }
}
