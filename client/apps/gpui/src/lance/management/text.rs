//! Localized text for Management errors, gates and review states.

use sqlly_lance::mutation::MutationWarning;

use super::*;

pub(crate) fn lance_error_kind(error: &ManagementError) -> LanceErrorKind {
    match error {
        ManagementError::Cancelled => LanceErrorKind::Cancelled,
        ManagementError::PermissionDenied(_)
        | ManagementError::Detected {
            class: DetectedClass::PermissionDenied,
            ..
        } => LanceErrorKind::PermissionDenied,
        ManagementError::Unsupported(_)
        | ManagementError::Detected {
            class: DetectedClass::Unsupported,
            ..
        } => LanceErrorKind::Unsupported,
        _ => LanceErrorKind::Failed,
    }
}

pub(crate) fn management_error_message(error: &ManagementError) -> String {
    match error {
        ManagementError::Cancelled => crate::localization::text("lance.management.error_cancelled"),
        ManagementError::PermissionDenied(error) => {
            crate::localization::format("lance.management.error_permission", &[("error", error)])
        }
        ManagementError::InvalidInput(error) => {
            crate::localization::format("lance.management.error_invalid_input", &[("error", error)])
        }
        ManagementError::StaleHead { expected, actual } => crate::localization::format(
            "lance.management.error_stale_head",
            &[
                ("expected_version", &expected.to_string()),
                ("actual_version", &actual.to_string()),
            ],
        ),
        ManagementError::ExpectedRowCount { expected, actual } => crate::localization::format(
            "lance.management.error_expected_count",
            &[
                ("expected_count", &crate::localization::count(expected)),
                ("actual_count", &crate::localization::count(actual)),
            ],
        ),
        ManagementError::ApprovalExpired(error) => crate::localization::format(
            "lance.management.error_approval_expired",
            &[("error", error)],
        ),
        ManagementError::InvalidApproval(error) => crate::localization::format(
            "lance.management.error_invalid_approval",
            &[("error", error)],
        ),
        ManagementError::OutcomeUnknown {
            operation_hash,
            old_version,
            new_version,
            reason,
        } => crate::localization::format(
            "lance.management.error_outcome_unknown",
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
            crate::localization::format("lance.management.error_unsupported", &[("error", error)])
        }
        ManagementError::Failed(error) => csv_value_error_text(error).unwrap_or_else(|| {
            crate::localization::format("lance.management.error_failed", &[("error", error)])
        }),
        ManagementError::Detected { class, message } => crate::localization::format(
            match class {
                DetectedClass::PermissionDenied => "lance.management.error_permission",
                DetectedClass::InvalidInput => "lance.management.error_invalid_input",
                DetectedClass::InvalidApproval => "lance.management.error_invalid_approval",
                DetectedClass::Unsupported => "lance.management.error_unsupported",
                DetectedClass::Failed => "lance.management.error_failed",
            },
            &[("error", &crate::localization::message(message.as_ref()))],
        ),
    }
}

/// The CSV reader's "Error while parsing value 'rev-a' as type 'Int32' for
/// column 4 at line 1" in words: which row and column, the value and the
/// type the table column needs. `None` for any other failure.
pub(super) fn csv_value_error_text(error: &str) -> Option<String> {
    let rest = error.split("Error while parsing value '").nth(1)?;
    let (value, rest) = rest.split_once("' as type '")?;
    let (data_type, rest) = rest.split_once("' for column ")?;
    let (column, rest) = rest.split_once(" at line ")?;
    let column: usize = column.trim().parse().ok()?;
    let line: usize = rest
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()?;
    Some(crate::localization::format(
        "lance.management.error_csv_value",
        &[
            ("row", &line.to_string()),
            // The reader counts columns from 0.
            ("column", &(column + 1).to_string()),
            ("value", &value.to_string()),
            ("type", &data_type.to_string()),
        ],
    ))
}

pub(super) fn management_error_next_step(error: &ManagementError) -> String {
    crate::localization::text(match error {
        ManagementError::Cancelled => "lance.management.next_cancelled",
        ManagementError::PermissionDenied(_) => "lance.management.next_permission",
        ManagementError::InvalidInput(_) => "lance.management.next_invalid_input",
        ManagementError::StaleHead { .. } => "lance.management.next_stale_head",
        ManagementError::ExpectedRowCount { .. } => "lance.management.next_expected_count",
        ManagementError::ApprovalExpired(_) | ManagementError::InvalidApproval(_) => {
            "lance.management.next_approval"
        }
        ManagementError::OutcomeUnknown { .. } => "lance.management.next_outcome_unknown",
        ManagementError::Unsupported(_) => "lance.management.next_unsupported",
        ManagementError::Failed(_) => "lance.management.next_failed",
        ManagementError::Detected { class, .. } => match class {
            DetectedClass::PermissionDenied => "lance.management.next_permission",
            DetectedClass::InvalidInput => "lance.management.next_invalid_input",
            DetectedClass::InvalidApproval => "lance.management.next_approval",
            DetectedClass::Unsupported => "lance.management.next_unsupported",
            DetectedClass::Failed => "lance.management.next_failed",
        },
    })
}

pub(super) fn validation_text(validation: &PanelValidation) -> String {
    match validation {
        PanelValidation::Form(error) => mutation_form_error_text(error),
        PanelValidation::Gate(gate) => preview_gate_text(*gate),
        PanelValidation::Commit(error) => commit_rejection_text(error),
        PanelValidation::ImportSourceRequired => {
            crate::localization::text("lance.import.source_required")
        }
        PanelValidation::ImportReviewRequired => {
            crate::localization::text("lance.import.review_required")
        }
        PanelValidation::ImportMappingBlocked => {
            crate::localization::text("lance.import.mapping_blocked")
        }
        PanelValidation::ImportLossyAcknowledgmentRequired => {
            crate::localization::text("lance.import.lossy_acknowledgment_required")
        }
        PanelValidation::ImportRejectAcknowledgmentRequired => {
            crate::localization::text("lance.import.reject_acknowledgment_required")
        }
        PanelValidation::ImportEmpty => crate::localization::text("lance.import.empty_error"),
        PanelValidation::ExportDestinationRequired => {
            crate::localization::text("lance.export.destination_required")
        }
        PanelValidation::ExportScope(error) => crate::localization::text(match error {
            transfer_model::ExportScopeError::FilterRequired => "lance.export.filter_required",
            transfer_model::ExportScopeError::QueryRequired => "lance.export.query_required",
            transfer_model::ExportScopeError::SelectionRequired => {
                "lance.export.selected_rows_missing_error"
            }
        }),
        PanelValidation::ImportQueryConnectionRequired => {
            crate::localization::text("lance.import.query_connection_required")
        }
        PanelValidation::ImportQueryRequired => {
            crate::localization::text("lance.import.query_required")
        }
        PanelValidation::MappingSourceRequired { line } => crate::localization::format(
            "lance.import.mapping_source_required",
            &[("line_number", &line.to_string())],
        ),
        PanelValidation::MappingTargetRequired { line } => crate::localization::format(
            "lance.import.mapping_target_required",
            &[("line_number", &line.to_string())],
        ),
        PanelValidation::MappingDuplicateTarget { target } => crate::localization::format(
            "lance.import.mapping_duplicate_target",
            &[("target_name", target)],
        ),
    }
}

pub(super) fn mutation_form_error_text(error: &MutationFormError) -> String {
    match error {
        MutationFormError::AppendBatchRequired => {
            crate::localization::text("lance.management.append_import_required")
        }
        MutationFormError::PredicateRequired => {
            crate::localization::text("lance.management.predicate_required")
        }
        MutationFormError::ExpectedCountRequired => {
            crate::localization::text("lance.management.expected_count_required")
        }
        MutationFormError::ExpectedCountInvalid => {
            crate::localization::text("lance.management.expected_count_invalid")
        }
        MutationFormError::AssignmentsRequired => {
            crate::localization::text("lance.management.assignments_required")
        }
        MutationFormError::AssignmentColumnRequired { line } => crate::localization::format(
            "lance.management.assignment_column_required",
            &[("line_number", &line.to_string())],
        ),
        MutationFormError::AssignmentExpressionRequired { line } => crate::localization::format(
            "lance.management.assignment_expression_required",
            &[("line_number", &line.to_string())],
        ),
        MutationFormError::DuplicateAssignment { column } => crate::localization::format(
            "lance.management.assignment_duplicate",
            &[("column_name", column)],
        ),
        MutationFormError::MergeBatchRequired => {
            crate::localization::text("lance.management.merge_import_required")
        }
        MutationFormError::MergeKeyRequired => {
            crate::localization::text("lance.management.merge_key_required")
        }
        MutationFormError::MergeKeyDuplicate { column } => crate::localization::format(
            "lance.management.merge_key_duplicate",
            &[("column_name", column)],
        ),
        MutationFormError::MergeTooManyKeys => crate::localization::format(
            "lance.management.merge_too_many_keys",
            &[(
                "max_count",
                &sqlly_lance::mutation::MAX_MERGE_KEY_COLUMNS.to_string(),
            )],
        ),
        MutationFormError::MergeChangesNothing => {
            crate::localization::text("lance.management.merge_changes_nothing")
        }
        MutationFormError::SchemaChangesRequired => {
            crate::localization::text("lance.management.schema_changes_required")
        }
        MutationFormError::TooManySchemaChanges => crate::localization::format(
            "lance.management.schema_too_many_changes",
            &[(
                "max_count",
                &sqlly_lance::mutation::MAX_SCHEMA_CHANGES.to_string(),
            )],
        ),
        MutationFormError::ColumnNameRequired { line } => crate::localization::format(
            "lance.management.schema_column_name_required",
            &[("line_number", &line.to_string())],
        ),
        MutationFormError::DuplicateColumn { column } => crate::localization::format(
            "lance.management.schema_duplicate_column",
            &[("column_name", column)],
        ),
        MutationFormError::UnknownType { line, type_name } => crate::localization::format(
            "lance.management.schema_unknown_type",
            &[("line_number", &line.to_string()), ("type_name", type_name)],
        ),
        MutationFormError::ColumnDefinitionInvalid { line } => crate::localization::format(
            "lance.management.schema_column_definition_invalid",
            &[("line_number", &line.to_string())],
        ),
        MutationFormError::ExpressionRequired { line } => crate::localization::format(
            "lance.management.schema_expression_required",
            &[("line_number", &line.to_string())],
        ),
        MutationFormError::MixedNewColumnKinds => {
            crate::localization::text("lance.management.schema_mixed_new_columns")
        }
        MutationFormError::AlterChangeRequired { line } => crate::localization::format(
            "lance.management.schema_alter_change_required",
            &[("line_number", &line.to_string())],
        ),
        MutationFormError::AlterSyntax { line, word } => crate::localization::format(
            "lance.management.schema_alter_syntax",
            &[("line_number", &line.to_string()), ("word", word)],
        ),
        MutationFormError::NewTableNameRequired => {
            crate::localization::text("lance.management.rename_new_name_required")
        }
        MutationFormError::RenameIsCatalogAction => {
            crate::localization::text("lance.management.rename_is_catalog_action")
        }
        MutationFormError::TableNameConfirmationRequired => {
            crate::localization::text("lance.management.table_name_confirmation_required")
        }
        MutationFormError::TableNameConfirmationMismatch => {
            crate::localization::text("lance.management.table_name_confirmation_mismatch")
        }
    }
}

pub(crate) fn preview_gate_text(gate: PreviewGate) -> String {
    match gate {
        PreviewGate::ProfileReadOnly => {
            crate::localization::text("lance.management.gate_profile_read_only")
        }
        PreviewGate::RuntimeReadOnly => {
            crate::localization::text("lance.management.gate_runtime_read_only")
        }
        PreviewGate::HistoricalCheckout(version) => crate::localization::format(
            "lance.management.gate_historical_checkout",
            &[("version", &version.to_string())],
        ),
        PreviewGate::PanelWriteLocked => {
            crate::localization::text("lance.management.gate_panel_locked")
        }
    }
}

pub(crate) fn commit_rejection_text(error: &CommitRejection) -> String {
    match error {
        CommitRejection::Permission(gate) => preview_gate_text(*gate),
        CommitRejection::PreviewRequired => {
            crate::localization::text("lance.management.commit_preview_required")
        }
        CommitRejection::StalePreview => {
            crate::localization::text("lance.management.commit_stale_preview")
        }
        CommitRejection::CommitAlreadyRunning => {
            crate::localization::text("lance.management.commit_already_running")
        }
        CommitRejection::ConfirmationHashRequired => {
            crate::localization::text("lance.management.commit_hash_required")
        }
        CommitRejection::ConfirmationHashMismatch => {
            crate::localization::text("lance.management.commit_hash_mismatch")
        }
        CommitRejection::OneTimeApprovalRequired => {
            crate::localization::text("lance.management.commit_approval_required")
        }
    }
}

pub(crate) fn review_status_text(status: ReviewStatus) -> String {
    crate::localization::text(match status {
        ReviewStatus::Fresh => "lance.management.review_fresh",
        ReviewStatus::CommitInFlight => "lance.management.review_commit_running",
        ReviewStatus::Stale => "lance.management.review_stale",
        ReviewStatus::Consumed => "lance.management.review_consumed",
        ReviewStatus::OutcomeUnknown => "lance.management.review_outcome_unknown",
    })
}

/// What the review says about its reject list: that it is cut short, that
/// nothing was rejected (rather than pointing at an empty list), or that
/// every rejected row is listed.
pub(super) fn reject_report_key(truncated: bool, any_rejected: bool) -> &'static str {
    if truncated {
        "lance.import.reject_report_truncated"
    } else if !any_rejected {
        "lance.import.reject_report_none"
    } else {
        "lance.import.reject_report_complete"
    }
}

pub(super) fn import_review_summary(review: &ImportReview) -> AnyElement {
    let count = |value: Option<u64>| {
        value.map_or_else(
            || crate::localization::text("lance.import.count_unavailable"),
            |value| value.to_string(),
        )
    };
    let completeness = crate::localization::text(reject_report_key(
        review.rejects_truncated,
        !review.rejects.is_empty(),
    ));
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(3.0)))
        .child(crate::localization::format(
            "lance.import.review_summary",
            &[
                ("total_count", &count(review.total_rows)),
                ("accepted_count", &count(review.accepted_rows)),
                ("rejected_count", &count(review.rejected_rows)),
            ],
        ))
        .child(div().text_color(Theme::text_dim()).child(completeness))
        // Query rows crossed JSON, so their Arrow types were inferred from
        // values rather than the source columns.
        .children(
            matches!(
                review.request.source,
                super::super::management_backend::ImportSource::Query(_)
            )
            .then(|| {
                warning_text(crate::localization::text(
                    "lance.import.query_types_inferred_warning",
                ))
                .into_any_element()
            }),
        )
        .children(review.warnings.iter().map(|warning| {
            let text = crate::localization::message(warning);
            warning_text(crate::localization::format(
                "lance.import.backend_warning",
                &[("warning", &text)],
            ))
            .into_any_element()
        }))
        .into_any_element()
}

/// The mapping's status in words. A type mismatch names both types and
/// says whether the table column is too narrow for the source values.
pub(super) fn mapping_status_text(mapping: &ReviewedColumnMapping) -> String {
    if mapping.status == MappingStatus::TypeMismatch
        && let (Some(source), Some(target)) = (&mapping.source_type, &mapping.target_type)
    {
        let key = if narrows(source, target) {
            "lance.import.mapping_type_narrowing"
        } else {
            "lance.import.mapping_type_incompatible"
        };
        return crate::localization::format(key, &[("source", source), ("target", target)]);
    }
    crate::localization::text(match mapping.status {
        MappingStatus::Mapped => "lance.import.mapping_mapped",
        MappingStatus::Skipped => "lance.import.mapping_skipped",
        MappingStatus::MissingSource => "lance.import.mapping_missing_source",
        MappingStatus::MissingTarget => "lance.import.mapping_missing_target",
        MappingStatus::TypeMismatch => "lance.import.mapping_type_mismatch",
        MappingStatus::Lossy => "lance.import.mapping_lossy",
    })
}

/// A number type's family and width: `Int64` is (signed, 64).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumberFamily {
    Signed,
    Unsigned,
    Float,
}

fn number_type(raw: &str) -> Option<(NumberFamily, u32)> {
    let raw = raw.trim();
    let (family, bits) = if let Some(bits) = raw.strip_prefix("UInt") {
        (NumberFamily::Unsigned, bits)
    } else if let Some(bits) = raw.strip_prefix("Int") {
        (NumberFamily::Signed, bits)
    } else {
        (NumberFamily::Float, raw.strip_prefix("Float")?)
    };
    bits.parse().ok().map(|bits| (family, bits))
}

/// Whether some values of number type `source` cannot be stored in number
/// type `target` (Int64 into Int32, a negative into UInt, 2.5 into Int).
pub(super) fn narrows(source: &str, target: &str) -> bool {
    let (Some((from, from_bits)), Some((to, to_bits))) = (number_type(source), number_type(target))
    else {
        return false;
    };
    match (from, to) {
        (NumberFamily::Float, NumberFamily::Float) => to_bits < from_bits,
        (NumberFamily::Float, _) | (NumberFamily::Signed, NumberFamily::Unsigned) => true,
        (NumberFamily::Unsigned, NumberFamily::Signed) => to_bits <= from_bits,
        // Float32 holds integers exactly to 24 bits, Float64 to 53.
        (_, NumberFamily::Float) => from_bits >= to_bits,
        _ => to_bits < from_bits,
    }
}

/// One preview warning in the UI language.
pub(super) fn mutation_warning_text(warning: &MutationWarning) -> String {
    match warning {
        MutationWarning::UniquenessNotEnforced { key_columns } => crate::localization::format(
            "lance.management.warning_uniqueness_not_enforced",
            &[("key_columns", key_columns.join(", "))],
        ),
        MutationWarning::SourceDuplicatesSkipped { rows } => crate::localization::format(
            "lance.management.warning_source_duplicates_skipped",
            &[("row_count", crate::localization::count(rows))],
        ),
        MutationWarning::BackfillWritesEveryRow => {
            crate::localization::text("lance.management.warning_backfill_every_row")
        }
        MutationWarning::ColumnRewritten { column } => crate::localization::format(
            "lance.management.warning_column_rewritten",
            &[("column_name", column)],
        ),
        MutationWarning::IndicesInvalidated { column, indices } => crate::localization::format(
            "lance.management.warning_indices_invalidated",
            &[
                ("column_name", column.clone()),
                ("index_names", indices.join(", ")),
            ],
        ),
        MutationWarning::DroppedDataRetainedUntilCleanup { columns } => {
            crate::localization::format(
                "lance.management.warning_dropped_data_retained",
                &[("column_names", columns.join(", "))],
            )
        }
    }
}

/// The status-bar message after a Lance row edit commits: "1 row" takes its
/// own catalog entry so no locale has to render "1 rows".
pub(crate) fn commit_succeeded_text(
    affected_rows: u64,
    old_version: u64,
    new_version: u64,
) -> String {
    let old_version = old_version.to_string();
    let new_version = new_version.to_string();
    if affected_rows == 1 {
        crate::localization::format(
            "lance.table.commit_succeeded_one",
            &[("old_version", &old_version), ("new_version", &new_version)],
        )
    } else {
        crate::localization::format(
            "lance.table.commit_succeeded",
            &[
                ("old_version", &old_version),
                ("new_version", &new_version),
                ("affected_count", &crate::localization::count(affected_rows)),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_csv_parse_failure_names_the_row_column_value_and_type() {
        let raw = "source decoding failed: Parser error: Error while parsing value 'rev-a' as type \
                   'Int32' for column 4 at line 1. Row data: '[d-951,Router reset guide]'";
        let text = csv_value_error_text(raw).expect("recognised");
        assert!(text.contains("rev-a"), "{text}");
        assert!(text.contains("Int32"), "{text}");
        assert!(text.contains('5'), "{text}");
        assert!(!text.contains("Parser error"), "{text}");
        assert_eq!(csv_value_error_text("disk full"), None);
    }

    #[test]
    fn narrowing_number_types_are_told_apart_from_other_mismatches() {
        assert!(narrows("Int64", "Int32"));
        assert!(narrows("Int8", "UInt64"));
        assert!(narrows("UInt32", "Int32"));
        assert!(narrows("Float64", "Float32"));
        assert!(narrows("Float32", "Int64"));
        assert!(narrows("Int64", "Float64"));
        assert!(!narrows("Int32", "Int64"));
        assert!(!narrows("UInt16", "Int32"));
        assert!(!narrows("Int16", "Float32"));
        assert!(!narrows("Utf8", "Int32"));
        assert!(!narrows("Int32", "Utf8"));
    }

    #[test]
    fn a_type_mismatch_names_both_types() {
        let mapping = |source: &str, target: &str| ReviewedColumnMapping {
            source: "n".into(),
            target: Some("n".into()),
            source_type: Some(source.into()),
            target_type: Some(target.into()),
            status: MappingStatus::TypeMismatch,
        };
        assert_eq!(
            mapping_status_text(&mapping("Int64", "Int32")),
            crate::localization::format(
                "lance.import.mapping_type_narrowing",
                &[("source", "Int64"), ("target", "Int32")]
            )
        );
        assert_eq!(
            mapping_status_text(&mapping("Utf8", "Int32")),
            crate::localization::format(
                "lance.import.mapping_type_incompatible",
                &[("source", "Utf8"), ("target", "Int32")]
            )
        );
    }

    #[test]
    fn an_import_without_rejects_says_so_instead_of_pointing_at_an_empty_list() {
        assert_eq!(
            reject_report_key(false, false),
            "lance.import.reject_report_none"
        );
        assert_eq!(
            reject_report_key(false, true),
            "lance.import.reject_report_complete"
        );
        assert_eq!(
            reject_report_key(true, true),
            "lance.import.reject_report_truncated"
        );
    }

    #[test]
    fn a_single_committed_row_is_singular() {
        let one = commit_succeeded_text(1, 1, 2);
        assert!(one.contains("1 row "), "{one}");
        assert!(!one.contains("rows"), "{one}");
        assert!(one.contains('1') && one.contains('2'));
        let many = commit_succeeded_text(3, 4, 5);
        assert!(many.contains("3 rows"), "{many}");
        assert!(!many.contains("lance.table"));
    }

    #[test]
    fn every_preview_warning_has_its_own_message_with_its_values() {
        let warnings = [
            MutationWarning::UniquenessNotEnforced {
                key_columns: vec!["id".into(), "tenant".into()],
            },
            MutationWarning::SourceDuplicatesSkipped { rows: 3 },
            MutationWarning::BackfillWritesEveryRow,
            MutationWarning::ColumnRewritten {
                column: "price".into(),
            },
            MutationWarning::IndicesInvalidated {
                column: "vector".into(),
                indices: vec!["ivf_idx".into()],
            },
            MutationWarning::DroppedDataRetainedUntilCleanup {
                columns: vec!["legacy".into()],
            },
        ];
        let texts = warnings
            .iter()
            .map(mutation_warning_text)
            .collect::<Vec<_>>();
        let distinct = texts.iter().collect::<BTreeSet<_>>();
        assert_eq!(distinct.len(), warnings.len());
        assert!(texts[0].contains("id, tenant"));
        assert!(texts[1].contains('3'));
        assert!(texts[3].contains("price"));
        assert!(texts[4].contains("vector") && texts[4].contains("ivf_idx"));
        assert!(texts[5].contains("legacy"));
        assert!(texts.iter().all(|text| !text.contains("lance.management")));
    }
}
