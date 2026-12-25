//! Catalog keys for the lab's enums and messages. States are always words,
//! never a color alone.

use sqlly_services::ingestion::source::DatabaseReadOnlyMode;
use sqlly_services::ingestion::{FileFormat, ProviderKind, RunStatus};

use super::model::{BudgetState, DraftError, DraftField, PipelineStage, StageStatus};

pub(super) fn format_key(format: FileFormat) -> &'static str {
    match format {
        FileFormat::Csv => "lance.ingestion.format_csv",
        FileFormat::JsonLines => "lance.ingestion.format_jsonl",
        FileFormat::Parquet => "lance.ingestion.format_parquet",
    }
}

pub(super) fn provider_key(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::Fixture => "lance.ingestion.provider_fixture",
        ProviderKind::Ollama => "lance.ingestion.provider_ollama",
        ProviderKind::Mlx => "lance.ingestion.provider_mlx",
        ProviderKind::OpenAi => "lance.ingestion.provider_openai",
    }
}

pub(super) fn field_key(field: DraftField) -> &'static str {
    match field {
        DraftField::Name => "lance.ingestion.field_name",
        DraftField::Query => "lance.ingestion.field_query",
        DraftField::FilePath => "lance.ingestion.field_file_path",
        DraftField::ParquetUri => "lance.ingestion.field_parquet_uri",
        DraftField::ParquetBatchSize => "lance.ingestion.field_parquet_batch_size",
        DraftField::DocsRoot => "lance.ingestion.field_docs_root",
        DraftField::MaxRecords => "lance.ingestion.field_max_records",
        DraftField::IdColumn => "lance.ingestion.field_id_column",
        DraftField::TextColumns => "lance.ingestion.field_text_columns",
        DraftField::MetadataColumns => "lance.ingestion.field_metadata_columns",
        DraftField::TimestampColumn => "lance.ingestion.field_timestamp_column",
        DraftField::RedactColumns => "lance.ingestion.field_redact_columns",
        DraftField::ChunkSize => "lance.ingestion.field_chunk_size",
        DraftField::ChunkOverlap => "lance.ingestion.field_chunk_overlap",
        DraftField::CharsPerToken => "lance.ingestion.field_chars_per_token",
        DraftField::Model => "lance.ingestion.field_model",
        DraftField::Dimensions => "lance.ingestion.field_dimensions",
        DraftField::BatchSize => "lance.ingestion.field_batch_size",
        DraftField::MaxInputTokens => "lance.ingestion.field_max_input_tokens",
        DraftField::PricePerMillion => "lance.ingestion.field_price",
        DraftField::BudgetCost => "lance.ingestion.field_budget_cost",
        DraftField::BudgetTokens => "lance.ingestion.field_budget_tokens",
        DraftField::TargetPath => "lance.ingestion.field_target_path",
        DraftField::TargetTable => "lance.ingestion.field_target_table",
        DraftField::CheckpointPath => "lance.ingestion.field_checkpoint_path",
        DraftField::BatchFlushRows => "lance.ingestion.field_batch_flush_rows",
        DraftField::JoinFields => "lance.ingestion.field_join_fields",
        DraftField::IndexPartitions => "lance.ingestion.field_index_partitions",
        DraftField::SuitePath => "lance.ingestion.field_suite_path",
        DraftField::JoinSearchText => "lance.ingestion.field_join_search",
    }
}

pub(super) fn stage_key(stage: PipelineStage) -> &'static str {
    match stage {
        PipelineStage::Source => "lance.ingestion.stage_source",
        PipelineStage::Parse => "lance.ingestion.stage_parse",
        PipelineStage::Normalize => "lance.ingestion.stage_normalize",
        PipelineStage::Chunk => "lance.ingestion.stage_chunk",
        PipelineStage::Embed => "lance.ingestion.stage_embed",
        PipelineStage::Validate => "lance.ingestion.stage_validate",
        PipelineStage::Write => "lance.ingestion.stage_write",
        PipelineStage::Index => "lance.ingestion.stage_index",
        PipelineStage::Evaluate => "lance.ingestion.stage_evaluate",
    }
}

pub(super) fn stage_status_key(status: StageStatus) -> &'static str {
    match status {
        StageStatus::Waiting => "lance.ingestion.status_waiting",
        StageStatus::Running => "lance.ingestion.status_running",
        StageStatus::Previewed => "lance.ingestion.status_previewed",
        StageStatus::Planned => "lance.ingestion.status_planned",
        StageStatus::Done => "lance.ingestion.status_done",
        StageStatus::Skipped => "lance.ingestion.status_skipped",
        StageStatus::NotConfigured => "lance.ingestion.status_not_configured",
        StageStatus::NotApplicable => "lance.ingestion.status_not_applicable",
        StageStatus::Failed => "lance.ingestion.status_failed",
    }
}

/// A run warning in the app language when it is one the app knows; other
/// warnings are shown as the pipeline wrote them.
pub(super) fn run_warning_text(warning: &str) -> String {
    let retained = warning
        .strip_suffix(sqlly_services::ingestion::pipeline::ORPHANS_RETAINED_WARNING)
        .and_then(|count| count.parse::<usize>().ok());
    match retained {
        Some(1) => crate::localization::text("lance.ingestion.warning_orphans_retained_one"),
        Some(count) => crate::localization::format(
            "lance.ingestion.warning_orphans_retained",
            &[("count", crate::localization::count(count))],
        ),
        None => warning.to_string(),
    }
}

pub(super) fn run_status_key(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Planned => "lance.ingestion.run_planned",
        RunStatus::Running => "lance.ingestion.run_running",
        RunStatus::Completed => "lance.ingestion.run_completed",
        RunStatus::CompletedWithWarnings => "lance.ingestion.run_completed_with_warnings",
        RunStatus::NoOp => "lance.ingestion.run_no_op",
        RunStatus::Failed => "lance.ingestion.run_failed",
        RunStatus::Cancelled => "lance.ingestion.run_cancelled",
    }
}

pub(super) fn read_only_mode_key(mode: DatabaseReadOnlyMode) -> &'static str {
    match mode {
        DatabaseReadOnlyMode::QueryOnlyPragma => "lance.ingestion.read_only_pragma",
        DatabaseReadOnlyMode::ReadOnlyTransaction => "lance.ingestion.read_only_transaction",
        DatabaseReadOnlyMode::RollbackWrapped => "lance.ingestion.read_only_rollback",
        DatabaseReadOnlyMode::ParserGateOnly => "lance.ingestion.read_only_parser_gate",
    }
}

pub(super) fn budget_text(state: &BudgetState) -> String {
    match state {
        BudgetState::Free => crate::localization::text("lance.ingestion.budget_free"),
        BudgetState::WithinBudget => crate::localization::text("lance.ingestion.budget_within"),
        BudgetState::NeedsApproval => {
            crate::localization::text("lance.ingestion.budget_needs_approval")
        }
        BudgetState::OverBudget(detail) => {
            crate::localization::format("lance.ingestion.budget_over", &[("detail", detail)])
        }
    }
}

pub(super) fn draft_error_text(error: &DraftError) -> String {
    match error {
        DraftError::Required(field) => crate::localization::format(
            "lance.ingestion.draft_required",
            &[("field", &crate::localization::text(field_key(*field)))],
        ),
        DraftError::NotANumber(field) => crate::localization::format(
            "lance.ingestion.draft_not_a_number",
            &[("field", &crate::localization::text(field_key(*field)))],
        ),
        DraftError::NoConnection => {
            crate::localization::text("lance.ingestion.draft_no_connection")
        }
        DraftError::PdfUnavailable => crate::localization::text("lance.ingestion.draft_pdf"),
        DraftError::Invalid(detail) => {
            crate::localization::format("lance.ingestion.draft_invalid", &[("detail", detail)])
        }
    }
}

/// Catalog text for a status or error key with its `{value}` value. Each
/// arm names its key so the placeholder contract is checked per message.
pub(super) fn status_line_text(key: &str, value: &str) -> String {
    match key {
        "lance.ingestion.plan_ready" => {
            crate::localization::format("lance.ingestion.plan_ready", &[("value", value)])
        }
        "lance.ingestion.run_finished" => {
            crate::localization::format("lance.ingestion.run_finished", &[("value", value)])
        }
        "lance.ingestion.saved" => {
            crate::localization::format("lance.ingestion.saved", &[("value", value)])
        }
        "lance.ingestion.metadata_built" => {
            crate::localization::format("lance.ingestion.metadata_built", &[("value", value)])
        }
        _ => crate::localization::text(key),
    }
}

/// Catalog text for a status or error key with its `{detail}` value. Each
/// arm names its key so the placeholder contract is checked per message.
pub(super) fn error_line_text(key: &str, detail: &str) -> String {
    match key {
        "lance.ingestion.error_invalid_config" => crate::localization::format(
            "lance.ingestion.error_invalid_config",
            &[("detail", detail)],
        ),
        "lance.ingestion.error_unavailable" => {
            crate::localization::format("lance.ingestion.error_unavailable", &[("detail", detail)])
        }
        "lance.ingestion.error_secret_column" => crate::localization::format(
            "lance.ingestion.error_secret_column",
            &[("detail", detail)],
        ),
        "lance.ingestion.error_approval_required" => crate::localization::format(
            "lance.ingestion.error_approval_required",
            &[("detail", detail)],
        ),
        "lance.ingestion.error_budget_exceeded" => crate::localization::format(
            "lance.ingestion.error_budget_exceeded",
            &[("detail", detail)],
        ),
        "lance.ingestion.error_source" => {
            crate::localization::format("lance.ingestion.error_source", &[("detail", detail)])
        }
        "lance.ingestion.error_provider" => {
            crate::localization::format("lance.ingestion.error_provider", &[("detail", detail)])
        }
        "lance.ingestion.error_validation" => {
            crate::localization::format("lance.ingestion.error_validation", &[("detail", detail)])
        }
        "lance.ingestion.error_destination" => {
            crate::localization::format("lance.ingestion.error_destination", &[("detail", detail)])
        }
        "lance.ingestion.error_checkpoint" => {
            crate::localization::format("lance.ingestion.error_checkpoint", &[("detail", detail)])
        }
        "lance.ingestion.error_lance" => {
            crate::localization::format("lance.ingestion.error_lance", &[("detail", detail)])
        }
        "lance.ingestion.save_failed" => {
            crate::localization::format("lance.ingestion.save_failed", &[("detail", detail)])
        }
        "lance.ingestion.join_no_table" => {
            crate::localization::format("lance.ingestion.join_no_table", &[("detail", detail)])
        }
        "lance.ingestion.suite_failed" => {
            crate::localization::format("lance.ingestion.suite_failed", &[("detail", detail)])
        }
        "lance.ingestion.join_search_failed" => {
            crate::localization::format("lance.ingestion.join_search_failed", &[("detail", detail)])
        }
        "lance.ingestion.join_no_hits" => {
            crate::localization::format("lance.ingestion.join_no_hits", &[("detail", detail)])
        }
        _ => crate::localization::text(key),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_orphans_warning_uses_the_catalog() {
        use sqlly_services::ingestion::pipeline::ORPHANS_RETAINED_WARNING;
        assert_eq!(
            run_warning_text(&format!("1{ORPHANS_RETAINED_WARNING}")),
            crate::localization::text("lance.ingestion.warning_orphans_retained_one")
        );
        assert_eq!(
            run_warning_text(&format!("3{ORPHANS_RETAINED_WARNING}")),
            crate::localization::format(
                "lance.ingestion.warning_orphans_retained",
                &[("count", crate::localization::count(3usize))],
            )
        );
        assert_eq!(run_warning_text("something else"), "something else");
    }

    #[test]
    fn every_field_and_stage_has_a_distinct_key() {
        let fields: Vec<_> = DraftField::ALL
            .iter()
            .map(|field| field_key(*field))
            .collect();
        let stages: Vec<_> = PipelineStage::ALL
            .iter()
            .map(|stage| stage_key(*stage))
            .collect();
        for set in [fields, stages] {
            for (index, key) in set.iter().enumerate() {
                assert!(!set[..index].contains(key), "{key} repeated");
            }
        }
    }
}
