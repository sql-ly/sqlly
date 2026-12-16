//! Localized text for rule outcomes and validation errors.

use super::*;

pub(super) fn rule_status_key(status: RuleStatus) -> &'static str {
    match status {
        RuleStatus::Pass => "lance.observatory.rule_status_pass",
        RuleStatus::Fail => "lance.observatory.rule_status_fail",
        RuleStatus::Inconclusive => "lance.observatory.rule_status_inconclusive",
        RuleStatus::NotEvaluable => "lance.observatory.rule_status_not_evaluated",
    }
}

pub(super) fn validation_text(error: ObservatoryValidation) -> String {
    let key = match error {
        ObservatoryValidation::VectorColumnRequired => {
            "lance.observatory.validation_vector_column_required"
        }
        ObservatoryValidation::IdColumnRequired => {
            "lance.observatory.validation_id_column_required"
        }
        ObservatoryValidation::SameColumn => "lance.observatory.validation_same_column",
        ObservatoryValidation::LabelColumnReserved => "lance.observatory.validation_label_reserved",
        ObservatoryValidation::RowBudget => "lance.observatory.validation_row_budget",
        ObservatoryValidation::SampleBudget => "lance.observatory.validation_sample_budget",
        ObservatoryValidation::SameVersion => "lance.observatory.validation_same_version",
        ObservatoryValidation::ExpectedDimensions => {
            "lance.observatory.validation_expected_dimensions"
        }
    };
    crate::localization::text(key).to_string()
}

pub(super) fn drift_validation_text(error: DriftValidation) -> String {
    let key = match error {
        DriftValidation::ProfileColumns => "lance.observatory.signal_validation_columns",
        DriftValidation::CandidateColumn => "lance.observatory.signal_validation_candidate",
        DriftValidation::K => "lance.observatory.signal_validation_k",
        DriftValidation::Anchors => "lance.observatory.signal_validation_anchors",
        DriftValidation::Seed => "lance.observatory.signal_validation_seed",
        DriftValidation::SameSide => "lance.observatory.signal_validation_same_side",
    };
    crate::localization::text(key).to_string()
}

pub(super) fn rules_error_text(error: &RulesError) -> String {
    match error {
        RulesError::Unreadable(message) => crate::localization::format(
            "lance.observatory.rules_error_unreadable",
            &[("message", message)],
        ),
        RulesError::Invalid(message) => crate::localization::format(
            "lance.observatory.rules_error_json",
            &[("message", message)],
        ),
    }
}
