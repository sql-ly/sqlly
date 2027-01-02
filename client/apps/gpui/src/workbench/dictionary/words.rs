//! What the dictionary surface says: errors, grids and the wording of every
//! result, kind and gap.

use gpui::prelude::*;
use gpui::{AnyElement, div};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_services::dictionary::DictionaryError;
use sqlly_services::dictionary::impact::{Detail, Evidence, Gap, Impact, Kind};
use sqlly_services::dictionary::usage::{self, HistoryState, ServerCounters, Unit, UsageReport};
use sqlly_services::tool_read::ToolTable;

use crate::localization::{self, text};
use crate::theme::Theme;
use crate::workbench::kit;

pub(super) fn failure(error: &DictionaryError) -> AnyElement {
    let line = match error {
        DictionaryError::Read(error) => return kit::error_block(error),
        DictionaryError::NoTables(engine) => localization::format(
            "workbench.dictionary.error_no_tables",
            &[("engine", engine)],
        ),
        DictionaryError::TooLarge(_) => text("workbench.dictionary.error_too_large"),
        DictionaryError::File { path, why } => localization::format(
            "workbench.dictionary.error_file",
            &[("path", path), ("reason", why)],
        ),
        DictionaryError::NotOurs(path) => {
            localization::format("workbench.dictionary.error_not_ours", &[("path", path)])
        }
        DictionaryError::OtherDatabase(count) => localization::format(
            "workbench.dictionary.error_other_database",
            &[("count", localization::count(*count))],
        ),
        DictionaryError::MergeMarkers(path) => localization::format(
            "workbench.dictionary.error_merge_markers",
            &[("path", path)],
        ),
        DictionaryError::ChangedMeanwhile(path) => {
            localization::format("workbench.dictionary.error_changed", &[("path", path)])
        }
        DictionaryError::UnknownTarget(name) => {
            localization::format("workbench.dictionary.error_unknown", &[("name", name)])
        }
        DictionaryError::AmbiguousTarget { name, schemas } => localization::format(
            "workbench.dictionary.error_ambiguous",
            &[("name", name), ("names", schemas)],
        ),
        DictionaryError::Audit(why) => {
            localization::format("workbench.dictionary.error_audit", &[("reason", why)])
        }
    };
    div()
        .text_color(Theme::error())
        .child(line.replace(['\n', '\r'], " "))
        .into_any_element()
}

fn table(columns: &[&str], rows: Vec<Vec<CellValue>>) -> ToolTable {
    ToolTable {
        columns: columns
            .iter()
            .map(|key| ResultColumn {
                name: text(key),
                data_type: String::new(),
                nullable: true,
            })
            .collect(),
        rows,
        truncated: false,
    }
}

fn whole(value: impl TryInto<i64>) -> CellValue {
    value.try_into().map_or(CellValue::Null, CellValue::I64)
}

fn optional(value: &Option<String>) -> CellValue {
    value.clone().map_or(CellValue::Null, CellValue::String)
}

/// The two usage grids: tables, most used first, and all their columns.
/// A count that was not taken is empty, not zero.
pub(super) fn usage_tables(report: &UsageReport) -> (ToolTable, ToolTable) {
    let counted = matches!(report.history, HistoryState::Read { .. });
    let runs = |n: u64| if counted { whole(n) } else { CellValue::Null };
    let server = |n: Option<i64>| n.map_or(CellValue::Null, CellValue::I64);
    let ranked = usage::ranked(report);
    let tables = ranked
        .iter()
        .map(|t| {
            let counts = t.server.as_ref();
            vec![
                CellValue::String(t.id.label()),
                runs(t.runs),
                optional(&t.last),
                server(counts.and_then(|s| s.reads)),
                server(counts.and_then(|s| s.writes)),
            ]
        })
        .collect();
    let columns = ranked
        .iter()
        .flat_map(|t| {
            t.columns.iter().map(move |c| {
                vec![
                    CellValue::String(t.id.label()),
                    CellValue::String(c.name.clone()),
                    runs(c.runs),
                    optional(&c.last),
                    server(c.server_reads),
                ]
            })
        })
        .collect();
    (
        table(
            &[
                "workbench.dictionary.column_table",
                "workbench.dictionary.column_runs",
                "workbench.dictionary.column_last_run",
                "workbench.dictionary.column_server_reads",
                "workbench.dictionary.column_server_writes",
            ],
            tables,
        ),
        table(
            &[
                "workbench.dictionary.column_table",
                "workbench.dictionary.column_column",
                "workbench.dictionary.column_runs",
                "workbench.dictionary.column_last_run",
                "workbench.dictionary.column_server_reads",
            ],
            columns,
        ),
    )
}

pub(super) fn usage_notes(report: &UsageReport) -> Vec<String> {
    let mut lines = Vec::new();
    match &report.history {
        HistoryState::Read {
            statements,
            unclear,
            truncated,
        } => {
            lines.push(localization::format(
                "workbench.dictionary.history_state",
                &[
                    ("count", localization::count(*statements)),
                    ("unclear", localization::count(*unclear)),
                ],
            ));
            if *truncated {
                lines.push(text("workbench.dictionary.history_truncated"));
            }
        }
        HistoryState::Failed(why) => lines.push(localization::format(
            "workbench.dictionary.history_failed",
            &[("reason", why)],
        )),
    }
    match &report.server {
        ServerCounters::Read {
            unit,
            since,
            truncated,
        } => {
            lines.push(text(match unit {
                Unit::Operations => "workbench.dictionary.unit_operations",
                Unit::ScansAndRows => "workbench.dictionary.unit_scans",
                Unit::Rows => "workbench.dictionary.unit_rows",
                Unit::Queries => "workbench.dictionary.unit_queries",
                Unit::RowsSinceStatistics => "workbench.dictionary.unit_statistics",
            }));
            if let Some(since) = since {
                lines.push(localization::format(
                    "workbench.dictionary.counters_since",
                    &[("since", since)],
                ));
            }
            lines.push(text("workbench.dictionary.counters_restart"));
            if *truncated {
                lines.push(text("workbench.dictionary.counters_truncated"));
            }
        }
        ServerCounters::NotKept => lines.push(text("workbench.dictionary.counters_none")),
        ServerCounters::Failed(why) => lines.push(localization::format(
            "workbench.dictionary.counters_failed",
            &[("reason", why.replace(['\n', '\r'], " "))],
        )),
    }
    lines
}

pub(super) fn impact_table(impact: &Impact) -> ToolTable {
    let rows = impact
        .dependents
        .iter()
        .map(|d| {
            vec![
                CellValue::String(evidence_text(d.evidence)),
                CellValue::String(kind_text(d.kind)),
                CellValue::String(d.name.clone()),
                CellValue::String(detail_text(&d.detail)),
            ]
        })
        .collect();
    table(
        &[
            "workbench.dictionary.column_evidence",
            "workbench.dictionary.column_kind",
            "workbench.dictionary.column_name",
            "workbench.dictionary.column_detail",
        ],
        rows,
    )
}

pub(super) fn evidence_text(evidence: Evidence) -> String {
    text(match evidence {
        Evidence::Server => "workbench.dictionary.evidence_server",
        Evidence::Parsed => "workbench.dictionary.evidence_parsed",
        Evidence::Name => "workbench.dictionary.evidence_name",
    })
}

fn kind_text(kind: Kind) -> String {
    text(match kind {
        Kind::ForeignKey => "workbench.dictionary.kind_foreign_key",
        Kind::PrimaryKey => "workbench.dictionary.kind_primary_key",
        Kind::View => "workbench.dictionary.kind_view",
        Kind::Routine => "workbench.dictionary.kind_routine",
        Kind::Trigger => "workbench.dictionary.kind_trigger",
        Kind::Index => "workbench.dictionary.kind_index",
        Kind::Other => "workbench.dictionary.kind_other",
        Kind::SavedQuery => "workbench.dictionary.kind_saved_query",
        Kind::Notebook => "workbench.dictionary.kind_notebook",
        Kind::Script => "workbench.dictionary.kind_script",
        Kind::History => "workbench.dictionary.kind_history",
    })
}

fn detail_text(detail: &Detail) -> String {
    match detail {
        Detail::None => String::new(),
        Detail::Columns { from, to } => localization::format(
            "workbench.dictionary.detail_columns",
            &[("from", from), ("to", to)],
        ),
        Detail::EveryColumn => text("workbench.dictionary.detail_every_column"),
        Detail::TableOnly => text("workbench.dictionary.detail_table_only"),
        Detail::Ran {
            statement,
            runs,
            last,
        } => {
            let runs = localization::count(*runs);
            match last {
                Some(last) => localization::format(
                    "workbench.dictionary.detail_ran_last",
                    &[("statement", statement), ("runs", &runs), ("last", last)],
                ),
                None => localization::format(
                    "workbench.dictionary.detail_ran",
                    &[("statement", statement), ("runs", &runs)],
                ),
            }
        }
    }
}

pub(super) fn gap_text(gap: &Gap) -> String {
    let because = |key: &str, why: &str| {
        localization::format(key, &[("reason", why.replace(['\n', '\r'], " "))])
    };
    let many = |key: &str, count: usize| {
        localization::format(key, &[("count", localization::count(count))])
    };
    match gap {
        Gap::DynamicSql => text("workbench.dictionary.gap_dynamic_sql"),
        Gap::ApplicationCode => text("workbench.dictionary.gap_application_code"),
        Gap::Elsewhere => text("workbench.dictionary.gap_elsewhere"),
        Gap::NoServerRecords => text("workbench.dictionary.gap_no_server_records"),
        Gap::ServerRecordsFailed(why) => {
            because("workbench.dictionary.gap_server_records_failed", why)
        }
        Gap::NoDefinitions => text("workbench.dictionary.gap_no_definitions"),
        Gap::DefinitionsFailed(why) => because("workbench.dictionary.gap_definitions_failed", why),
        Gap::Unreadable(count) => many("workbench.dictionary.gap_unreadable", *count),
        Gap::Truncated => text("workbench.dictionary.gap_truncated"),
        Gap::HistoryFailed(why) => because("workbench.dictionary.gap_history_failed", why),
        Gap::HistoryTruncated => text("workbench.dictionary.gap_history_truncated"),
        Gap::SavedTruncated => text("workbench.dictionary.gap_saved_truncated"),
        Gap::SavedSkipped(count) => many("workbench.dictionary.gap_saved_skipped", *count),
        Gap::NoFolder => text("workbench.dictionary.gap_no_folder"),
        Gap::FolderFailed(why) => because("workbench.dictionary.gap_folder_failed", why),
        Gap::FolderTruncated => text("workbench.dictionary.gap_folder_truncated"),
        Gap::FilesSkipped(count) => many("workbench.dictionary.gap_files_skipped", *count),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::dictionary::catalog::ObjectId;
    use sqlly_services::dictionary::usage::TableUsage;

    #[test]
    fn a_count_that_was_not_taken_is_empty_not_zero() {
        let report = |history| UsageReport {
            tables: vec![TableUsage {
                id: ObjectId::new("public", "orders"),
                runs: 0,
                last: None,
                columns: Vec::new(),
                server: None,
            }],
            history,
            server: ServerCounters::NotKept,
        };
        let (failed, _) = usage_tables(&report(HistoryState::Failed("locked".into())));
        assert_eq!(failed.rows[0][1], CellValue::Null);
        assert_eq!(failed.rows[0][3], CellValue::Null);
        let read = HistoryState::Read {
            statements: 1,
            unclear: 0,
            truncated: false,
        };
        let (read, _) = usage_tables(&report(read));
        assert_eq!(read.rows[0][1], CellValue::I64(0));
    }
}
