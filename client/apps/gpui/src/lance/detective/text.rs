//! Localized labels for checks, statuses, operations and validation errors.

use super::*;

pub(super) fn code_filename(language: RetrievalCodeLanguage) -> &'static str {
    match language {
        RetrievalCodeLanguage::Python => "sqlly-detective.py",
        RetrievalCodeLanguage::Rust => "sqlly-detective.rs",
        RetrievalCodeLanguage::TypeScript => "sqlly-detective.ts",
    }
}

/// A measured search latency in milliseconds with its unit, or the
/// localized "unavailable" when nothing was measured.
pub(super) fn latency_text(measured_nanos: Option<u64>) -> String {
    match measured_nanos {
        Some(nanos) => crate::localization::format(
            "lance.detective.latency_value",
            &[(
                "value",
                &crate::lance::view_support::ms_text(nanos as f64 / 1_000_000.0),
            )],
        ),
        None => crate::localization::text("lance.detective.latency_unavailable").to_string(),
    }
}

pub(super) fn unavailable_text(unavailable: &EvidenceUnavailable) -> String {
    match unavailable {
        EvidenceUnavailable::MissingCapability { capability } => crate::localization::format(
            "lance.detective.unavailable_capability",
            &[("capability", capability)],
        ),
        EvidenceUnavailable::CheckFailed { message } => crate::localization::format(
            "lance.detective.unavailable_check_failed",
            &[("error", message)],
        ),
        EvidenceUnavailable::PermissionDenied { permission } => crate::localization::format(
            "lance.detective.unavailable_permission",
            &[("permission", permission)],
        ),
        EvidenceUnavailable::Unknown { reason } => {
            crate::localization::format("lance.detective.unavailable_reason", &[("reason", reason)])
        }
    }
}

/// An evidence caveat in the active language. The detective stores fixed
/// English sentences; a recognized one is worded from the catalog, any
/// other text (an engine or schema message) is shown as stored.
pub(super) fn caveat_text(caveat: &str) -> String {
    use sqlly_services::retrieval_lab::detective::DetectiveCaveat;
    let Some(kind) = DetectiveCaveat::from_english(caveat) else {
        return caveat.to_owned();
    };
    crate::localization::text(match kind {
        DetectiveCaveat::TargetMissingAtVersion => {
            "lance.detective.caveat_kind.target_missing_at_version"
        }
        DetectiveCaveat::StableIdUnmapped => "lance.detective.caveat_kind.stable_id_unmapped",
        DetectiveCaveat::StableIdAmbiguous => "lance.detective.caveat_kind.stable_id_ambiguous",
        DetectiveCaveat::TargetTextEmpty => "lance.detective.caveat_kind.target_text_empty",
        DetectiveCaveat::TargetVectorInvalid => "lance.detective.caveat_kind.target_vector_invalid",
        DetectiveCaveat::FilterRejectsTarget => "lance.detective.caveat_kind.filter_rejects_target",
        DetectiveCaveat::ExactRankBeyondCutoff => {
            "lance.detective.caveat_kind.exact_rank_beyond_cutoff"
        }
        DetectiveCaveat::UnfilteredContainsTarget => {
            "lance.detective.caveat_kind.unfiltered_contains_target"
        }
        DetectiveCaveat::NoExactRank => "lance.detective.caveat_kind.no_exact_rank",
        DetectiveCaveat::DedupMovesInsideCutoff => {
            "lance.detective.caveat_kind.dedup_moves_inside_cutoff"
        }
        DetectiveCaveat::DedupDropsCopies => "lance.detective.caveat_kind.dedup_drops_copies",
        DetectiveCaveat::FilterPlacementChangesOutcome => {
            "lance.detective.caveat_kind.filter_placement_changes_outcome"
        }
        DetectiveCaveat::IndexCoverageGap => "lance.detective.caveat_kind.index_coverage_gap",
        DetectiveCaveat::NoVectorIndex => "lance.detective.caveat_kind.no_vector_index",
        DetectiveCaveat::AnnMiss => "lance.detective.caveat_kind.ann_miss",
        DetectiveCaveat::AnnRanAsExact => "lance.detective.caveat_kind.ann_ran_as_exact",
        DetectiveCaveat::AnnReexecutionReturnsTarget => {
            "lance.detective.caveat_kind.ann_reexecution_returns_target"
        }
        DetectiveCaveat::OutsideExactTopK => "lance.detective.caveat_kind.outside_exact_top_k",
        DetectiveCaveat::RerankerDemotion => "lance.detective.caveat_kind.reranker_demotion",
        DetectiveCaveat::RerankerKeptTarget => "lance.detective.caveat_kind.reranker_kept_target",
        DetectiveCaveat::RerankerNotTheBlocker => {
            "lance.detective.caveat_kind.reranker_not_the_blocker"
        }
    })
}

pub(super) fn validation_text(error: &DetectiveValidation) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(Theme::error())
        .text_size(px(Theme::font_size_ratio(0.85)))
        .child(validation_message(error))
        .into_any_element()
}

/// The sentence for a validation error, also used as a disabled reason.
pub(super) fn validation_message(error: &DetectiveValidation) -> String {
    match error {
        DetectiveValidation::TopK { max } => crate::localization::format(
            "lance.detective.invalid_top_k",
            &[("max", &max.to_string())],
        ),
        DetectiveValidation::Vector(VectorInputError::DimensionMismatch { expected, actual }) => {
            crate::localization::format(
                "lance.detective.dimension_mismatch",
                &[
                    ("expected", &expected.to_string()),
                    ("actual", &actual.to_string()),
                ],
            )
        }
        DetectiveValidation::Vector(_) => {
            crate::localization::text("lance.detective.invalid_vector")
        }
        DetectiveValidation::VectorBounds { max } => crate::localization::format(
            "lance.detective.vector_bounds",
            &[("max", &max.to_string())],
        ),
        DetectiveValidation::ExpectedId => {
            crate::localization::text("lance.detective.expected_id_required")
        }
        DetectiveValidation::IdColumn => {
            crate::localization::text("lance.detective.id_column_required")
        }
        DetectiveValidation::Case(error) => {
            crate::localization::format("lance.detective.invalid_case", &[("error", error)])
        }
        DetectiveValidation::MissingOriginalRun => {
            crate::localization::text("lance.detective.original_run_required")
        }
        DetectiveValidation::FilterStageUnavailable => {
            crate::localization::text("lance.detective.filter_stage_unavailable")
        }
        DetectiveValidation::FilterValue(error) => filter_edit_error_text(*error),
        DetectiveValidation::QueryText { max } => crate::localization::format(
            "lance.detective.invalid_query_text",
            &[("max", &max.to_string())],
        ),
        DetectiveValidation::SourceRecordId => {
            crate::localization::text("lance.detective.source_record_required")
        }
        DetectiveValidation::Embedder(issue) => {
            crate::lance::query_input_ui::embedder_issue_text(issue)
        }
    }
}

fn filter_edit_error_text(error: filter_edit::FilterEditError) -> String {
    use filter_edit::FilterEditError;
    match error {
        FilterEditError::NoSingleFilter => {
            crate::localization::text("lance.detective.filter_value_no_single_filter")
        }
        FilterEditError::UnsupportedPredicate => {
            crate::localization::text("lance.detective.filter_value_unsupported")
        }
        FilterEditError::InvalidValues => {
            crate::localization::text("lance.detective.filter_value_invalid")
        }
        FilterEditError::TooManyValues => crate::localization::format(
            "lance.detective.filter_value_too_many",
            &[("max", &filter_edit::MAX_FILTER_VALUES.to_string())],
        ),
        FilterEditError::Unchanged => {
            crate::localization::text("lance.detective.filter_value_unchanged")
        }
    }
}

pub(super) fn replay_error_text(error: &ReplayLoadError) -> String {
    match error {
        ReplayLoadError::Read(error) => {
            crate::localization::format("lance.detective.replay_read_failed", &[("error", error)])
        }
        ReplayLoadError::TooLarge { max_bytes } => crate::localization::format(
            "lance.detective.replay_too_large",
            &[("max_mb", &(max_bytes / (1024 * 1024)).to_string())],
        ),
        ReplayLoadError::Malformed(error) => {
            crate::localization::format("lance.detective.replay_malformed", &[("error", error)])
        }
        ReplayLoadError::OtherDataset { expected, actual } => crate::localization::format(
            "lance.detective.replay_other_dataset",
            &[("expected", expected), ("actual", actual)],
        ),
        ReplayLoadError::NotRawVector => {
            crate::localization::text("lance.detective.replay_not_raw_vector")
        }
    }
}

/// What checking the expected record against the original and the edited
/// filter showed, as one whole sentence.
pub(super) fn filter_acceptance_text(
    record_id: &str,
    outcome: &FilterAcceptanceOutcome,
) -> (String, EvidenceStatus) {
    let acceptance = match outcome {
        None => {
            return (
                crate::localization::text("lance.detective.filter_check_needs_expected"),
                EvidenceStatus::NotRun,
            );
        }
        Some(Err(error)) => {
            return (
                crate::localization::format(
                    "lance.detective.filter_check_failed",
                    &[("error", &error.message)],
                ),
                EvidenceStatus::NotAvailable,
            );
        }
        Some(Ok(acceptance)) => acceptance,
    };
    let version = acceptance.dataset_version.to_string();
    let arguments = [("record_id", record_id), ("version", version.as_str())];
    if !acceptance.target_exists() {
        return (
            crate::localization::format("lance.detective.filter_target_missing", &arguments),
            EvidenceStatus::NotAvailable,
        );
    }
    let [original, edited] = acceptance.filters.as_slice() else {
        return (
            crate::localization::format(
                "lance.detective.filter_check_failed",
                &[("error", "unexpected filter count")],
            ),
            EvidenceStatus::NotAvailable,
        );
    };
    if !original.complete || !edited.complete {
        return (
            crate::localization::format("lance.detective.filter_incomplete", &arguments),
            EvidenceStatus::NotAvailable,
        );
    }
    let key = match (original.accepted, edited.accepted) {
        (true, true) => "lance.detective.filter_pass_both",
        (false, true) => "lance.detective.filter_excluded_then_passes",
        (true, false) => "lance.detective.filter_passes_then_excluded",
        (false, false) => "lance.detective.filter_excluded_both",
    };
    (
        crate::localization::format(key, &arguments),
        EvidenceStatus::Verified,
    )
}

pub(super) fn status_key(status: EvidenceStatus) -> &'static str {
    match status {
        EvidenceStatus::Verified => "lance.detective.status_verified",
        EvidenceStatus::Suspected => "lance.detective.status_suspected",
        EvidenceStatus::NotAvailable => "lance.detective.status_not_available",
        EvidenceStatus::NotRun => "lance.detective.status_not_run",
    }
}

pub(super) fn status_color(status: EvidenceStatus) -> gpui::Hsla {
    match status {
        EvidenceStatus::Verified => Theme::success(),
        EvidenceStatus::Suspected => Theme::warning(),
        EvidenceStatus::NotAvailable => Theme::error(),
        EvidenceStatus::NotRun => Theme::text_dim(),
    }
}

pub(super) fn source_key(source: EvidenceSource) -> &'static str {
    match source {
        EvidenceSource::Engine => "lance.detective.source_engine",
        EvidenceSource::Measured => "lance.detective.source_measured",
        EvidenceSource::Counterfactual => "lance.detective.source_counterfactual",
        EvidenceSource::Inferred => "lance.detective.source_inferred",
        EvidenceSource::FixtureDeclared => "lance.detective.source_fixture",
    }
}

pub(super) fn stage_key(stage: DetectiveStage) -> &'static str {
    match stage {
        DetectiveStage::OriginalResults => "lance.detective.stage_original_results",
        DetectiveStage::Target => "lance.detective.stage_target",
        DetectiveStage::Filters => "lance.detective.stage_filters",
        DetectiveStage::Ranking => "lance.detective.stage_ranking",
        DetectiveStage::Ann => "lance.detective.stage_ann",
        DetectiveStage::FullText => "lance.detective.stage_full_text",
        DetectiveStage::Reranker => "lance.detective.stage_reranker",
        DetectiveStage::Other => "lance.detective.stage_other",
    }
}

/// A shape per status so the tree never relies on color alone.
pub(super) fn status_icon(status: EvidenceStatus) -> IconName {
    match status {
        EvidenceStatus::Verified => IconName::CircleCheck,
        EvidenceStatus::Suspected => IconName::TriangleAlert,
        EvidenceStatus::NotAvailable => IconName::Ban,
        EvidenceStatus::NotRun => IconName::Minus,
    }
}

pub(super) fn counterfactual_kind_key(kind: CounterfactualQueryKind) -> &'static str {
    match kind {
        CounterfactualQueryKind::TargetLookup => {
            "lance.detective.counterfactual_kind_target_lookup"
        }
        CounterfactualQueryKind::MetadataFilterAcceptance => {
            "lance.detective.counterfactual_kind_filter_acceptance"
        }
        CounterfactualQueryKind::ExactRank => "lance.detective.counterfactual_kind_exact_rank",
        CounterfactualQueryKind::FilterStageEffect => {
            "lance.detective.counterfactual_kind_filter_stage"
        }
        CounterfactualQueryKind::DuplicateCrowding => {
            "lance.detective.counterfactual_kind_duplicate_crowding"
        }
        CounterfactualQueryKind::AnnRankComparison => {
            "lance.detective.counterfactual_kind_ann_rank_comparison"
        }
        CounterfactualQueryKind::RerankerRemoved => {
            "lance.detective.counterfactual_kind_reranker_removed"
        }
    }
}

pub(super) fn outcome_change_text(change: OutcomeChange) -> String {
    match change {
        OutcomeChange::Recovered { rank } => crate::localization::format(
            "lance.detective.outcome_recovered",
            &[("rank", &rank.to_string())],
        ),
        OutcomeChange::Lost { rank } => crate::localization::format(
            "lance.detective.outcome_lost",
            &[("rank", &rank.to_string())],
        ),
        OutcomeChange::Moved { from, to } => crate::localization::format(
            "lance.detective.outcome_moved",
            &[("from", &from.to_string()), ("to", &to.to_string())],
        ),
        OutcomeChange::Unchanged { rank } => crate::localization::format(
            "lance.detective.outcome_unchanged",
            &[("rank", &rank.to_string())],
        ),
        OutcomeChange::AbsentInBoth => {
            crate::localization::text("lance.detective.outcome_absent_in_both")
        }
    }
}

pub(super) fn check_key(check_id: &str) -> &'static str {
    use sqlly_retrieval::detective::*;
    match check_id {
        CHECK_ORIGINAL_RESULTS => "lance.detective.check_original_results",
        CHECK_TARGET_EXISTS => "lance.detective.check_target_exists",
        CHECK_STABLE_ID => "lance.detective.check_stable_id",
        CHECK_TARGET_TEXT => "lance.detective.check_target_text",
        CHECK_TARGET_VECTOR => "lance.detective.check_target_vector",
        CHECK_METADATA_FILTERS => "lance.detective.check_metadata_filters",
        CHECK_EXACT_RANK => "lance.detective.check_exact_rank",
        CHECK_FILTER_STAGE_EFFECT => "lance.detective.check_filter_stage",
        CHECK_DUPLICATE_CROWDING => "lance.detective.check_duplicate_crowding",
        CHECK_ANN_CANDIDATES => "lance.detective.check_ann_candidates",
        CHECK_ANN_INDEX_COVERAGE => "lance.detective.check_ann_index_coverage",
        CHECK_RERANKER => "lance.detective.check_reranker",
        CHECK_FTS => "lance.detective.check_fts",
        CHECK_ANN_EXACT_VS_ANN => "lance.detective.check_ann_exact_vs_ann",
        CHECK_RERANKER_DEMOTION => "lance.detective.check_reranker_demotion",
        _ => "lance.detective.check_unknown",
    }
}

pub(super) fn loading_key(operation: DetectiveOperation) -> &'static str {
    match operation {
        DetectiveOperation::Search => "lance.detective.search_loading",
        DetectiveOperation::Diagnosis => "lance.detective.diagnosis_loading",
        DetectiveOperation::Counterfactual => "lance.detective.counterfactual_loading",
    }
}

pub(super) fn cancelled_key(operation: DetectiveOperation) -> &'static str {
    match operation {
        DetectiveOperation::Search => "lance.detective.search_cancelled",
        DetectiveOperation::Diagnosis => "lance.detective.diagnosis_cancelled",
        DetectiveOperation::Counterfactual => "lance.detective.counterfactual_cancelled",
    }
}

pub(super) fn operation_index(operation: DetectiveOperation) -> usize {
    match operation {
        DetectiveOperation::Search => 0,
        DetectiveOperation::Diagnosis => 1,
        DetectiveOperation::Counterfactual => 2,
    }
}

#[cfg(test)]
mod caveat_tests {
    use super::caveat_text;
    use sqlly_services::retrieval_lab::detective::DetectiveCaveat;

    #[test]
    fn known_caveats_are_worded_from_the_catalog() {
        let _german = crate::localization::test_language(sqlly_i18n::Language::German);
        for kind in DetectiveCaveat::ALL {
            let text = caveat_text(kind.english());
            assert!(
                !text.starts_with("lance.") && text != kind.english(),
                "{text}"
            );
        }
        assert_eq!(caveat_text("engine said no"), "engine said no");
    }
}
