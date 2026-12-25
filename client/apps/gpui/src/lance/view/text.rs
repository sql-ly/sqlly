//! Localized text for versions, operations, schema roles and search validation.

use super::*;

pub(super) fn resolved_version_text(version: Option<u64>) -> String {
    version.map_or_else(
        || crate::localization::text("lance.table.unknown_version"),
        |version| {
            crate::localization::format(
                "lance.table.resolved_version",
                &[("version", &version.to_string())],
            )
        },
    )
}

/// The workspace tab title: the table name, plus the tag or branch for a
/// checkout so a branch tab is not mistaken for the table's main tab.
pub(super) fn tab_title_text(table: &str, checkout: Option<&LanceCheckout>) -> String {
    match checkout {
        Some(checkout) => format!("{table} · {}", ref_token_text(&checkout.label)),
        None => table.to_string(),
    }
}

/// `tag release-1` / `branch experiment`, the breadcrumb token of a
/// checkout by name.
pub(super) fn ref_token_text(label: &LanceRefLabel) -> String {
    match label {
        LanceRefLabel::Tag(name) => {
            crate::localization::format("lance.table.tag_token", &[("ref_name", name)])
        }
        LanceRefLabel::Branch(name) => {
            crate::localization::format("lance.table.branch_token", &[("ref_name", name)])
        }
    }
}

pub(super) fn operation_message_key(phase: OperationPhase, section: LanceSection) -> &'static str {
    match phase {
        OperationPhase::Running => "lance.table.operation_loading",
        OperationPhase::CancelRequested => "lance.table.cancel_requested",
        OperationPhase::Cancelled => "lance.table.cancelled",
        OperationPhase::Idle | OperationPhase::Succeeded | OperationPhase::Failed => {
            section_key(section)
        }
    }
}

pub(super) fn schema_has_no_fields(schema: Option<&SchemaViewModel>) -> bool {
    schema.is_some_and(|schema| schema.fields.is_empty())
}

pub(super) fn schema_role_text(evidence: &VectorEvidence) -> String {
    match evidence {
        VectorEvidence::Candidate {
            dimensions,
            element_type,
        } => crate::localization::format(
            "lance.schema.vector_candidate",
            &[
                ("element_type", element_type),
                ("dimensions", &dimensions.to_string()),
            ],
        ),
        VectorEvidence::Unknown => crate::localization::text("lance.schema.vector_unknown"),
    }
}

pub(super) fn section_key(section: LanceSection) -> &'static str {
    match section {
        LanceSection::Data => "lance.table.data_tab",
        LanceSection::Overview => "lance.table.overview_tab",
        LanceSection::Schema => "lance.table.schema_tab",
        LanceSection::Indexes => "lance.table.indexes_tab",
        LanceSection::Versions => "lance.table.versions_tab",
        LanceSection::Search => "lance.table.search_tab",
        LanceSection::Detective => "lance.detective.title",
        LanceSection::SearchLab => "lance.search_lab.title",
        LanceSection::IndexLab => "lance.index_lab.title",
        LanceSection::Observatory => "lance.observatory.title",
        LanceSection::Media => "lance.media.title",
        LanceSection::Management => "lance.management.title",
        LanceSection::Export => "lance.table.export_section",
        LanceSection::TimeMachine => "lance.time_machine.title",
        LanceSection::Ingestion => "lance.table.ingestion_section",
        LanceSection::Traces => "lance.table.traces_section",
        LanceSection::Projects => "lance.table.projects_section",
    }
}

pub(super) fn search_validation_text(error: &SearchValidationError) -> String {
    match error {
        SearchValidationError::NoVectorColumn => {
            crate::localization::text("lance.search.no_vector_columns")
        }
        SearchValidationError::TopK => crate::localization::format(
            "lance.search.invalid_top_k",
            &[("max", &MAX_SEARCH_RESULTS.to_string())],
        ),
        SearchValidationError::Vector(VectorInputError::DimensionMismatch { expected, actual }) => {
            crate::localization::format(
                "lance.search.dimension_mismatch",
                &[
                    ("expected", &expected.to_string()),
                    ("actual", &actual.to_string()),
                ],
            )
        }
        SearchValidationError::Vector(_) => {
            crate::localization::text("lance.search.invalid_vector_json")
        }
        SearchValidationError::TuningParam(message) => message.clone(),
    }
}
