//! Reading a captured execution plan out of a query's result stream.

use sqlly_core::CellValue;
use sqlly_intel::plans::PlanDialect;

use crate::query::{QueryEvent, QueryHandle};

/// Drains a query stream and returns every ShowPlan XML document in it —
/// one per captured result set. `SET SHOWPLAN_XML ON` yields a single doc;
/// `SET STATISTICS XML ON` (actual plans) interleaves the query's own result
/// sets with one plan doc per statement, so cells are filtered to those
/// containing a `<ShowPlanXML` root. A server error (e.g. SHOWPLAN permission
/// denied) is captured verbatim so the pane can show the real reason instead
/// of a generic "no plan returned".
/// Assemble captured plan documents from the query events, per dialect:
/// SQL Server yields one ShowPlan XML document per plan row; PostgreSQL and
/// MySQL return one JSON document spread across text rows (joined by
/// newlines); SQLite returns `(id, parent, _, detail)` rows rendered as
/// `id|parent|detail` lines.
pub async fn collect_plan_documents(
    handle: QueryHandle,
    dialect: PlanDialect,
) -> (Vec<String>, Option<String>) {
    fn cell_as_tsv(val: &CellValue) -> String {
        match val {
            CellValue::Null => String::new(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(f) => f.to_string(),
            CellValue::String(s) => s.replace(['\t', '\r', '\n'], " "),
            CellValue::Bytes(b) => String::from_utf8_lossy(b).replace(['\t', '\r', '\n'], " "),
        }
    }
    fn collect_docs(
        dialect: PlanDialect,
        col_count: usize,
        rows: &[Vec<CellValue>],
        lines: &mut Vec<String>,
    ) {
        for row in rows {
            match dialect {
                PlanDialect::SqlServer => {
                    if let Some(CellValue::String(s)) = row.first()
                        && s.contains("<ShowPlanXML")
                    {
                        lines.push(s.clone());
                    }
                }
                PlanDialect::Sqlite => {
                    let cell = |i: usize| match row.get(i) {
                        Some(CellValue::I64(n)) => n.to_string(),
                        Some(CellValue::String(s)) => s.clone(),
                        _ => String::new(),
                    };
                    lines.push(format!("{}|{}|{}", cell(0), cell(1), cell(3)));
                }
                PlanDialect::ClickHouse if col_count >= 5 || row.len() >= 5 => {
                    let tsv: Vec<String> = row.iter().map(cell_as_tsv).collect();
                    lines.push(tsv.join("\t"));
                }
                // Oracle: one tab-separated PLAN_TABLE row per line, in the
                // capture's single text column.
                PlanDialect::Postgres
                | PlanDialect::MySql
                | PlanDialect::MariaDb
                | PlanDialect::ClickHouse
                | PlanDialect::Oracle
                | PlanDialect::Snowflake
                | PlanDialect::BigQuery
                | PlanDialect::Databricks
                | PlanDialect::Redshift => {
                    if let Some(CellValue::String(s)) = row.first() {
                        lines.push(s.clone());
                    }
                }
                // `(explain_key, explain_value)`: the JSON document is the
                // second column.
                PlanDialect::DuckDb => {
                    if let Some(CellValue::String(s)) = row.get(1) {
                        lines.push(s.clone());
                    }
                }
            }
        }
    }
    let mut events = handle.events;
    let mut docs: Vec<String> = Vec::new();
    let mut col_count: usize = 0;
    let mut server_error: Option<String> = None;
    loop {
        match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
            QueryEvent::ResultSet { columns, .. } => {
                col_count = columns.len();
                if dialect == PlanDialect::ClickHouse && col_count >= 5 && docs.is_empty() {
                    let header: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
                    docs.push(header.join("\t"));
                }
            }
            QueryEvent::Rows { rows, .. } => {
                collect_docs(dialect, col_count, &rows, &mut docs);
            }
            QueryEvent::SpillManifest { manifest } => {
                // A plan document wider than the executor's byte budget is
                // withheld from `Rows` and exists only in the spill file.
                // Every set is drained so the files are deleted even when the
                // document was already found in the streamed prefix.
                for set in &manifest.result_sets {
                    let Some(rows) = crate::take_spilled_rows(set) else {
                        continue;
                    };
                    collect_docs(dialect, col_count, &rows, &mut docs);
                }
            }
            QueryEvent::Error { message } => {
                server_error = Some(message);
                break;
            }
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                server_error = Some(crate::query::STOPPED_EARLY.to_string());
                break;
            }
            _ => {}
        }
    }
    // ShowPlan XML arrives one full document per collected row; the other
    // dialects return ONE document spread across rows — reassemble it.
    if !matches!(dialect, PlanDialect::SqlServer) && !docs.is_empty() {
        docs = vec![docs.join("\n")];
    }
    (docs, server_error)
}
