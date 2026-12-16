//! Catalog keys and display text for the trace inspector. Every state is a
//! word, never just a color.

use sqlly_retrieval::{
    DropReason, FindingBasis, StageRecord, TraceFinding, TraceFindingKind, TraceStage,
};

use super::TraceStatus;
use super::model::{FateLabel, StageCell};

pub(super) fn trace_stage_key(stage: TraceStage) -> &'static str {
    match stage {
        TraceStage::Retrieval => "lance.traces.stage_retrieval",
        TraceStage::Rerank => "lance.traces.stage_rerank",
        TraceStage::Context => "lance.traces.stage_context",
        TraceStage::Answer => "lance.traces.stage_answer",
    }
}

pub(super) fn stage_record_text(record: StageRecord) -> String {
    match record {
        StageRecord::NotTraced => crate::localization::text("lance.traces.record_not_traced"),
        StageRecord::Empty => crate::localization::text("lance.traces.record_empty"),
        StageRecord::Recorded { entries } => crate::localization::format(
            "lance.traces.record_entries",
            &[("count", &crate::localization::count(entries))],
        ),
    }
}

pub(super) fn cell_text(cell: &StageCell) -> String {
    match cell {
        StageCell::NotTraced => crate::localization::text("lance.traces.cell_not_traced"),
        StageCell::Absent => crate::localization::text("lance.traces.cell_absent"),
        StageCell::Cited => crate::localization::text("lance.traces.cell_cited"),
        StageCell::Present {
            positions,
            truncated,
        } => {
            let list = positions
                .iter()
                .map(|position| format!("#{position}"))
                .collect::<Vec<_>>()
                .join(", ");
            if *truncated {
                crate::localization::format("lance.traces.cell_truncated", &[("positions", &list)])
            } else {
                list
            }
        }
    }
}

pub(super) fn fate_text(fate: FateLabel) -> String {
    match fate {
        FateLabel::SentCited => crate::localization::text("lance.traces.fate_sent_cited"),
        FateLabel::SentNotCited => crate::localization::text("lance.traces.fate_sent_not_cited"),
        FateLabel::SentAnswerNotTraced => {
            crate::localization::text("lance.traces.fate_sent_answer_not_traced")
        }
        FateLabel::LostAt(stage) => crate::localization::format(
            "lance.traces.fate_lost_at",
            &[("stage", &crate::localization::text(trace_stage_key(stage)))],
        ),
        FateLabel::NotRetrieved => crate::localization::text("lance.traces.fate_not_retrieved"),
        FateLabel::Undetermined => crate::localization::text("lance.traces.fate_undetermined"),
    }
}

pub(super) fn trace_drop_reason_key(reason: DropReason) -> &'static str {
    match reason {
        DropReason::TokenBudget => "lance.traces.drop_token_budget",
        DropReason::Duplicate => "lance.traces.drop_duplicate",
        DropReason::Filtered => "lance.traces.drop_filtered",
        DropReason::Other => "lance.traces.drop_other",
    }
}

pub(super) fn trace_finding_key(kind: TraceFindingKind) -> &'static str {
    match kind {
        TraceFindingKind::MissingExpectedChunk => "lance.traces.finding_missing_expected",
        TraceFindingKind::TruncationDrop => "lance.traces.finding_truncation_drop",
        TraceFindingKind::TruncatedInContext => "lance.traces.finding_truncated_in_context",
        TraceFindingKind::DuplicatedContext => "lance.traces.finding_duplicated_context",
        TraceFindingKind::UnverifiableCitation => "lance.traces.finding_unverifiable_citation",
        TraceFindingKind::ContextOverBudget => "lance.traces.finding_context_over_budget",
        TraceFindingKind::VersionMismatch => "lance.traces.finding_version_mismatch",
    }
}

/// A finding's detail in the app language. The analysis writes one fixed
/// English sentence for these kinds; the others carry counts and IDs and
/// stay as written.
pub(super) fn trace_finding_detail(finding: &TraceFinding) -> String {
    let key = match (finding.kind, finding.basis) {
        (TraceFindingKind::TruncationDrop, FindingBasis::Recorded) => {
            "lance.traces.detail_budget_drop_recorded"
        }
        (TraceFindingKind::TruncationDrop, FindingBasis::Inferred) => {
            "lance.traces.detail_budget_drop_inferred"
        }
        (TraceFindingKind::TruncatedInContext, _) => "lance.traces.detail_cut_to_fit",
        _ => return finding.detail.clone(),
    };
    crate::localization::text(key).to_string()
}

pub(super) fn trace_basis_key(basis: FindingBasis) -> &'static str {
    match basis {
        FindingBasis::Recorded => "lance.traces.basis_recorded",
        FindingBasis::Inferred => "lance.traces.basis_inferred",
    }
}

/// Catalog text for a typed toolbar status notice, formatted in the active
/// language at render time.
pub(super) fn status_line_text(status: &TraceStatus) -> String {
    match status {
        TraceStatus::Imported(count) => crate::localization::format(
            "lance.traces.imported",
            &[("value", &crate::localization::count(*count))],
        ),
        TraceStatus::IdCopied(value) => {
            crate::localization::format("lance.traces.id_copied", &[("value", value)])
        }
        TraceStatus::ChunkCopied(value) => {
            crate::localization::format("lance.traces.chunk_copied", &[("value", value)])
        }
        TraceStatus::ReproSaved(value) => {
            crate::localization::format("lance.traces.repro_saved", &[("value", value)])
        }
        TraceStatus::SuiteSaved(value) => {
            crate::localization::format("lance.traces.suite_saved", &[("value", value)])
        }
    }
}

/// Catalog text for a status or error key with its `{detail}` value. Each
/// arm names its key so the placeholder contract is checked per message.
pub(super) fn error_line_text(key: &str, detail: &str) -> String {
    match key {
        "lance.traces.read_failed" => {
            crate::localization::format("lance.traces.read_failed", &[("detail", detail)])
        }
        "lance.traces.too_large" => {
            crate::localization::format("lance.traces.too_large", &[("detail", detail)])
        }
        "lance.traces.import_failed" => import_failed_text(detail),
        "lance.traces.export_failed" => {
            crate::localization::format("lance.traces.export_failed", &[("detail", detail)])
        }
        "lance.traces.detective_failed" => {
            crate::localization::format("lance.traces.detective_failed", &[("detail", detail)])
        }
        _ => crate::localization::text(key),
    }
}

/// A rejected import in one plain sentence, naming the bad line when the
/// parser reported one; the parser's own message sits behind a disclosure.
pub(super) fn import_failed_text(detail: &str) -> String {
    match import_error_line(detail) {
        Some(line) => crate::localization::format(
            "lance.traces.import_failed_line",
            &[("line", &crate::localization::count(line))],
        ),
        None => crate::localization::text("lance.traces.import_failed"),
    }
}

/// The line number in the importer's "trace line N: …" message.
pub(super) fn import_error_line(detail: &str) -> Option<usize> {
    let (_, rest) = detail.split_once("trace line ")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_errors_name_the_bad_line() {
        assert_eq!(
            import_error_line(
                "invalid retrieval domain: trace line 1: EOF while parsing a value at line 1 column 0"
            ),
            Some(1)
        );
        assert_eq!(
            import_error_line("invalid retrieval domain: trace line 27: duplicate trace_id `t`"),
            Some(27)
        );
        assert_eq!(
            import_error_line("invalid retrieval domain: trace file holds more than 10 traces"),
            None
        );
    }

    #[test]
    fn every_finding_kind_has_its_own_key() {
        let kinds = [
            TraceFindingKind::MissingExpectedChunk,
            TraceFindingKind::TruncationDrop,
            TraceFindingKind::TruncatedInContext,
            TraceFindingKind::DuplicatedContext,
            TraceFindingKind::UnverifiableCitation,
            TraceFindingKind::ContextOverBudget,
            TraceFindingKind::VersionMismatch,
        ];
        let keys: Vec<_> = kinds.iter().map(|kind| trace_finding_key(*kind)).collect();
        for (index, key) in keys.iter().enumerate() {
            assert!(!keys[..index].contains(key));
        }
    }

    #[test]
    fn not_traced_and_absent_read_differently() {
        assert_ne!(
            cell_text(&StageCell::NotTraced),
            cell_text(&StageCell::Absent)
        );
        assert_ne!(
            stage_record_text(StageRecord::NotTraced),
            stage_record_text(StageRecord::Empty)
        );
    }

    #[test]
    fn imported_status_formats_raw_count_at_render_time() {
        let rendered = status_line_text(&TraceStatus::Imported(1234));
        assert!(
            rendered.contains(&crate::localization::count(1234)),
            "{rendered}"
        );
    }
}
