//! Localized text for Time Machine validation, changes, gates and errors.

use super::*;

pub(super) fn time_validation_text(validation: &TimeValidation) -> String {
    match validation {
        TimeValidation::Compare(CompareGate::VersionsRequired) => {
            crate::localization::text("lance.time_machine.versions_required")
        }
        TimeValidation::Compare(CompareGate::SameVersion) => {
            crate::localization::text("lance.time_machine.same_version_error")
        }
        TimeValidation::Compare(CompareGate::KeyRequired) => {
            crate::localization::text("lance.time_machine.key_required")
        }
        TimeValidation::Restore(RestoreGate::ComparisonRequired) => {
            crate::localization::text("lance.time_machine.restore_comparison_required")
        }
        TimeValidation::Restore(RestoreGate::HeadChanged { expected, actual }) => {
            crate::localization::format(
                "lance.time_machine.restore_head_changed",
                &[
                    ("expected_version", &expected.to_string()),
                    ("actual_version", &actual.to_string()),
                ],
            )
        }
        TimeValidation::Restore(RestoreGate::CompleteComparisonRequired) => {
            crate::localization::text("lance.time_machine.complete_comparison_required")
        }
        TimeValidation::Restore(RestoreGate::Permission(gate)) => time_preview_gate_text(*gate),
        TimeValidation::Commit(error) => time_commit_rejection_text(error),
        TimeValidation::SchemaRequired => {
            crate::localization::text("lance.time_machine.schema_required")
        }
    }
}

pub(super) fn schema_change_text(kind: SchemaChangeKind) -> String {
    crate::localization::text(match kind {
        SchemaChangeKind::Added => "lance.time_machine.schema_added",
        SchemaChangeKind::Removed => "lance.time_machine.schema_removed",
        SchemaChangeKind::Changed => "lance.time_machine.schema_changed",
        SchemaChangeKind::Unchanged => "lance.time_machine.schema_unchanged_row",
    })
}

pub(super) fn row_change_text(kind: RowChangeKind) -> String {
    crate::localization::text(match kind {
        RowChangeKind::Added => "lance.time_machine.row_added",
        RowChangeKind::Removed => "lance.time_machine.row_removed",
        RowChangeKind::Changed => "lance.time_machine.row_changed",
        RowChangeKind::Unchanged => "lance.time_machine.row_unchanged",
    })
}

pub(super) fn time_preview_gate_text(gate: PreviewGate) -> String {
    match gate {
        PreviewGate::ProfileReadOnly => {
            crate::localization::text("lance.time_machine.gate_profile_read_only")
        }
        PreviewGate::RuntimeReadOnly => {
            crate::localization::text("lance.time_machine.gate_runtime_read_only")
        }
        PreviewGate::HistoricalCheckout(version) => crate::localization::format(
            "lance.time_machine.gate_historical_checkout",
            &[("version", &version.to_string())],
        ),
        PreviewGate::PanelWriteLocked => {
            crate::localization::text("lance.time_machine.gate_panel_locked")
        }
    }
}

pub(super) fn time_commit_rejection_text(error: &CommitRejection) -> String {
    match error {
        CommitRejection::Permission(gate) => time_preview_gate_text(*gate),
        CommitRejection::PreviewRequired => {
            crate::localization::text("lance.time_machine.commit_preview_required")
        }
        CommitRejection::StalePreview => {
            crate::localization::text("lance.time_machine.commit_stale_preview")
        }
        CommitRejection::CommitAlreadyRunning => {
            crate::localization::text("lance.time_machine.commit_already_running")
        }
        CommitRejection::ConfirmationHashRequired => {
            crate::localization::text("lance.time_machine.commit_hash_required")
        }
        CommitRejection::ConfirmationHashMismatch => {
            crate::localization::text("lance.time_machine.commit_hash_mismatch")
        }
        CommitRejection::OneTimeApprovalRequired => {
            crate::localization::text("lance.time_machine.commit_approval_required")
        }
    }
}

pub(super) fn time_review_status_text(status: ReviewStatus) -> String {
    crate::localization::text(match status {
        ReviewStatus::Fresh => "lance.time_machine.review_fresh",
        ReviewStatus::CommitInFlight => "lance.time_machine.review_commit_running",
        ReviewStatus::Stale => "lance.time_machine.review_stale",
        ReviewStatus::Consumed => "lance.time_machine.review_consumed",
        ReviewStatus::OutcomeUnknown => "lance.time_machine.review_outcome_unknown",
    })
}

pub(super) fn time_machine_error_message(error: &ManagementError) -> String {
    match error {
        ManagementError::Cancelled => {
            crate::localization::text("lance.time_machine.error_cancelled")
        }
        ManagementError::PermissionDenied(error) => {
            crate::localization::format("lance.time_machine.error_permission", &[("error", error)])
        }
        ManagementError::InvalidInput(error) => crate::localization::format(
            "lance.time_machine.error_invalid_input",
            &[("error", error)],
        ),
        ManagementError::StaleHead { expected, actual } => crate::localization::format(
            "lance.time_machine.error_stale_head",
            &[
                ("expected_version", &expected.to_string()),
                ("actual_version", &actual.to_string()),
            ],
        ),
        ManagementError::ExpectedRowCount { expected, actual } => crate::localization::format(
            "lance.time_machine.error_expected_count",
            &[
                ("expected_count", &crate::localization::count(expected)),
                ("actual_count", &crate::localization::count(actual)),
            ],
        ),
        ManagementError::ApprovalExpired(error) => crate::localization::format(
            "lance.time_machine.error_approval_expired",
            &[("error", error)],
        ),
        ManagementError::InvalidApproval(error) => crate::localization::format(
            "lance.time_machine.error_invalid_approval",
            &[("error", error)],
        ),
        ManagementError::OutcomeUnknown {
            operation_hash,
            old_version,
            new_version,
            reason,
        } => crate::localization::format(
            "lance.time_machine.error_outcome_unknown",
            &[
                ("operation_hash", operation_hash),
                ("old_version", &old_version.to_string()),
                (
                    "new_version",
                    &new_version.map_or_else(|| "?".into(), |version| version.to_string()),
                ),
                ("error", &crate::localization::message(reason.as_ref())),
            ],
        ),
        ManagementError::Unsupported(error) => {
            crate::localization::format("lance.time_machine.error_unsupported", &[("error", error)])
        }
        ManagementError::Failed(error) => {
            crate::localization::format("lance.time_machine.error_failed", &[("error", error)])
        }
        ManagementError::Detected { class, message } => crate::localization::format(
            match class {
                DetectedClass::PermissionDenied => "lance.time_machine.error_permission",
                DetectedClass::InvalidInput => "lance.time_machine.error_invalid_input",
                DetectedClass::InvalidApproval => "lance.time_machine.error_invalid_approval",
                DetectedClass::Unsupported => "lance.time_machine.error_unsupported",
                DetectedClass::Failed => "lance.time_machine.error_failed",
            },
            &[("error", &crate::localization::message(message.as_ref()))],
        ),
    }
}
