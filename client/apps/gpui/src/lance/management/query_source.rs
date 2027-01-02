//! Import source for "SQLLY query results": runs one read-only query on a
//! saved relational connection and stages its rows as JSON Lines, so the rows
//! go through the same inspection, schema review and reject report as a file
//! import. Nothing is written to Lance here.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::ser::{SerializeMap, Serializer as _};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_lance::CancellationToken;
use sqlly_services::{QueryEvent, QueryExecutor};

use super::super::management_backend::{
    DetectedClass, ManagementError, ManagementResult, QueryImportSource,
};

/// Most rows a query import stages; larger results must be narrowed.
pub(crate) const MAX_QUERY_IMPORT_ROWS: u64 = 100_000;
/// Most bytes a query import stages.
pub(crate) const MAX_QUERY_IMPORT_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const QUERY_IMPORT_FILE: &str = "query-results.jsonl";

/// The profile a query import runs under: the saved connection with the
/// SELECT-only gate and the database's read-only mode forced on.
pub(crate) fn read_only_profile(profile: &ConnectionProfile) -> ConnectionProfile {
    let mut profile = profile.clone();
    profile.block_all_but_select = true;
    profile.enforce_read_only = true;
    profile
}

/// Checks the source before anything runs and returns the SQL to execute
/// after SQLLY's read-only connection policy (which refuses anything that
/// is not a read).
pub(crate) fn gated_sql(source: &QueryImportSource) -> ManagementResult<String> {
    if source.profile.database_type.is_lance()
        || source.profile.database_type.is_command_engine()
        || source.profile.database_type.is_document_store()
    {
        return Err(ManagementError::detected(
            DetectedClass::InvalidInput,
            "lance.management.error_query_import_non_relational",
        ));
    }
    let sql = source.sql.trim();
    if sql.is_empty() {
        return Err(ManagementError::detected(
            DetectedClass::InvalidInput,
            "lance.management.error_query_import_empty_sql",
        ));
    }
    if source.max_rows == 0 || source.max_rows > MAX_QUERY_IMPORT_ROWS {
        return Err(ManagementError::detected_message(
            DetectedClass::InvalidInput,
            crate::localization::deferred(
                "lance.management.error_query_import_row_limit_range",
                &[("max_rows", MAX_QUERY_IMPORT_ROWS.to_string())],
            ),
        ));
    }
    let profile = read_only_profile(&source.profile);
    sqlly_intel::query::safety::apply_connection_policy_for(&profile, sql)
        .map_err(|error| ManagementError::PermissionDenied(error.to_string()))
}

/// What [`stage_query_rows`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedQuery {
    pub path: PathBuf,
    pub rows: u64,
    pub columns: Vec<String>,
}

fn serialize_row_jsonl(
    out: &mut Vec<u8>,
    columns: &[String],
    row: Vec<CellValue>,
) -> ManagementResult<()> {
    out.clear();
    let mut ser = serde_json::Serializer::new(&mut *out);
    let mut map = ser
        .serialize_map(Some(columns.len().min(row.len())))
        .map_err(|error| ManagementError::failed(error.to_string()))?;
    for (column, cell) in columns.iter().zip(row) {
        match cell {
            CellValue::Null => map
                .serialize_entry(column.as_str(), &())
                .map_err(|error| ManagementError::failed(error.to_string()))?,
            CellValue::Bool(value) => map
                .serialize_entry(column.as_str(), &value)
                .map_err(|error| ManagementError::failed(error.to_string()))?,
            CellValue::I64(value) => map
                .serialize_entry(column.as_str(), &value)
                .map_err(|error| ManagementError::failed(error.to_string()))?,
            CellValue::F64(value) => {
                if !value.is_finite() {
                    return Err(ManagementError::detected_message(
                        DetectedClass::InvalidInput,
                        crate::localization::deferred(
                            "lance.management.error_query_import_non_finite",
                            &[("column", column.as_str())],
                        ),
                    ));
                }
                map.serialize_entry(column.as_str(), &value)
                    .map_err(|error| ManagementError::failed(error.to_string()))?;
            }
            CellValue::String(text) => map
                .serialize_entry(column.as_str(), text.as_str())
                .map_err(|error| ManagementError::failed(error.to_string()))?,
            CellValue::Bytes(_) => {
                return Err(ManagementError::detected_message(
                    DetectedClass::Unsupported,
                    crate::localization::deferred(
                        "lance.management.error_query_import_binary_column",
                        &[("column", column.as_str())],
                    ),
                ));
            }
        }
    }
    map.end()
        .map_err(|error| ManagementError::failed(error.to_string()))?;
    out.push(b'\n');
    Ok(())
}

/// Runs the gated query and writes its first result set to
/// `dir/query-results.jsonl`. Fails, leaving no rows for review, when the
/// result is larger than the source's row limit or [`MAX_QUERY_IMPORT_BYTES`],
/// the query fails, or `cancellation` fires (the query is cancelled too).
pub(crate) async fn stage_query_rows(
    queries: &dyn QueryExecutor,
    source: &QueryImportSource,
    dir: &Path,
    cancellation: &CancellationToken,
) -> ManagementResult<StagedQuery> {
    let sql = gated_sql(source)?;
    let profile = read_only_profile(&source.profile);
    let path = dir.join(QUERY_IMPORT_FILE);
    let mut file = std::io::BufWriter::with_capacity(
        256 * 1024,
        std::fs::File::create(&path).map_err(|error| ManagementError::failed(error.to_string()))?,
    );
    let mut handle = queries
        .execute_full_values(&profile, None, &sql, 256)
        .await
        .map_err(|error| ManagementError::failed(error.to_string()))?;
    let mut columns: Vec<String> = Vec::new();
    let mut line_buf: Vec<u8> = Vec::with_capacity(512);
    let mut rows = 0_u64;
    let mut bytes = 0_u64;
    let stop = |task_id: String, error: ManagementError| async move {
        let _ = queries.cancel(&task_id).await;
        Err::<StagedQuery, _>(error)
    };
    loop {
        let event = tokio::select! {
            event = handle.events.recv() => event,
            () = cancellation.cancelled() => {
                return stop(handle.task_id.clone(), ManagementError::Cancelled).await;
            }
        };
        let Some(event) = event else {
            return Err(ManagementError::detected(
                DetectedClass::Failed,
                "lance.management.error_query_import_incomplete",
            ));
        };
        match event {
            QueryEvent::ResultSet {
                index: 0,
                columns: set,
            } => {
                columns = set.into_iter().map(|column| column.name).collect();
            }
            QueryEvent::Rows {
                index: 0,
                rows: batch,
            } => {
                for row in batch {
                    rows += 1;
                    if rows > source.max_rows {
                        return stop(
                            handle.task_id.clone(),
                            ManagementError::detected_message(
                                DetectedClass::InvalidInput,
                                crate::localization::deferred(
                                    "lance.management.error_query_import_too_many_rows",
                                    &[("limit", source.max_rows.to_string())],
                                ),
                            ),
                        )
                        .await;
                    }
                    if let Err(error) = serialize_row_jsonl(&mut line_buf, &columns, row) {
                        return stop(handle.task_id.clone(), error).await;
                    }
                    bytes += line_buf.len() as u64;
                    if bytes > MAX_QUERY_IMPORT_BYTES {
                        return stop(
                            handle.task_id.clone(),
                            ManagementError::detected_message(
                                DetectedClass::InvalidInput,
                                crate::localization::deferred(
                                    "lance.management.error_query_import_too_many_bytes",
                                    &[("limit", MAX_QUERY_IMPORT_BYTES.to_string())],
                                ),
                            ),
                        )
                        .await;
                    }
                    file.write_all(&line_buf)
                        .map_err(|error| ManagementError::failed(error.to_string()))?;
                }
            }
            QueryEvent::TruncatedCells { .. } | QueryEvent::SpillManifest { .. } => {
                return stop(
                    handle.task_id.clone(),
                    ManagementError::detected(
                        DetectedClass::Failed,
                        "lance.management.error_query_import_truncated",
                    ),
                )
                .await;
            }
            QueryEvent::Error { message } => return Err(ManagementError::failed(message)),
            QueryEvent::Cancelled => return Err(ManagementError::Cancelled),
            QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }
    file.flush()
        .map_err(|error| ManagementError::failed(error.to_string()))?;
    if columns.is_empty() {
        return Err(ManagementError::detected(
            DetectedClass::InvalidInput,
            "lance.management.error_query_import_no_result_set",
        ));
    }
    if rows == 0 {
        return Err(ManagementError::detected(
            DetectedClass::InvalidInput,
            "lance.management.error_query_import_no_rows",
        ));
    }
    Ok(StagedQuery {
        path,
        rows,
        columns,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use sqlly_core::{DatabaseType, ResultColumn, SecretProvider, SecretRef, StudioResult};
    use sqlly_services::QueryHandle;
    use tokio::sync::mpsc;

    use super::*;

    struct Canned {
        executed: Mutex<Vec<(String, bool)>>,
        rows: Vec<Vec<CellValue>>,
    }

    #[async_trait::async_trait]
    impl QueryExecutor for Canned {
        async fn execute(
            &self,
            profile: &ConnectionProfile,
            sql: &str,
            _row_buffer: usize,
        ) -> StudioResult<QueryHandle> {
            self.executed
                .lock()
                .unwrap()
                .push((sql.to_owned(), profile.block_all_but_select));
            let (tx, rx) = mpsc::channel(8);
            let rows = self.rows.clone();
            tokio::spawn(async move {
                let columns = ["id", "name"]
                    .iter()
                    .map(|name| ResultColumn {
                        name: (*name).into(),
                        data_type: "text".into(),
                        nullable: true,
                    })
                    .collect();
                let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
                let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
                let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
            });
            Ok(QueryHandle {
                task_id: "t".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    fn profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "source",
            "/tmp/source.db",
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::Sqlite;
        profile.block_all_but_select = false;
        profile.enforce_read_only = false;
        profile
    }

    fn source(sql: &str, max_rows: u64) -> QueryImportSource {
        QueryImportSource {
            profile: profile(),
            sql: sql.into(),
            max_rows,
        }
    }

    fn canned(rows: Vec<Vec<CellValue>>) -> Canned {
        Canned {
            executed: Mutex::new(Vec::new()),
            rows,
        }
    }

    fn run(
        queries: &Canned,
        source: &QueryImportSource,
        dir: &Path,
    ) -> ManagementResult<StagedQuery> {
        crate::tokio_handle().block_on(stage_query_rows(
            queries,
            source,
            dir,
            &CancellationToken::new(),
        ))
    }

    #[test]
    fn only_reads_run_and_always_under_the_read_only_gate() {
        let dir = tempfile::tempdir().unwrap();
        let queries = canned(vec![vec![CellValue::I64(1), CellValue::String("a".into())]]);
        for sql in ["DELETE FROM t", "DROP TABLE t", "  "] {
            assert!(
                run(&queries, &source(sql, 10), dir.path()).is_err(),
                "{sql}"
            );
        }
        assert!(queries.executed.lock().unwrap().is_empty());
        let staged = run(&queries, &source("SELECT id, name FROM t", 10), dir.path()).unwrap();
        assert_eq!(staged.rows, 1);
        assert_eq!(staged.columns, vec!["id", "name"]);
        let executed = queries.executed.lock().unwrap();
        assert_eq!(executed.len(), 1);
        assert!(executed[0].1, "the query ran without the SELECT-only gate");
        let text = std::fs::read_to_string(&staged.path).unwrap();
        assert_eq!(text.trim(), r#"{"id":1,"name":"a"}"#);
    }

    #[test]
    fn oversized_binary_or_empty_results_stage_nothing_for_review() {
        let dir = tempfile::tempdir().unwrap();
        let two = canned(vec![
            vec![CellValue::I64(1), CellValue::Null],
            vec![CellValue::I64(2), CellValue::Null],
        ]);
        assert!(run(&two, &source("SELECT * FROM t", 1), dir.path()).is_err());
        let binary = canned(vec![vec![CellValue::I64(1), CellValue::Bytes(vec![1, 2])]]);
        assert!(matches!(
            run(&binary, &source("SELECT * FROM t", 10), dir.path()),
            Err(ManagementError::Detected {
                class: DetectedClass::Unsupported,
                ..
            })
        ));
        let empty = canned(Vec::new());
        assert!(run(&empty, &source("SELECT * FROM t", 10), dir.path()).is_err());
        assert!(run(&empty, &source("SELECT 1", 0), dir.path()).is_err());
    }
}
