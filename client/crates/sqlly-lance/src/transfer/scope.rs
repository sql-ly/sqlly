//! What an export reads: the whole table, a filtered subset, explicit rows
//! by key, or a read-only SQL query over the table. Filters and key lists run
//! as a scoped DataFusion query, so the predicate is pushed into the Lance
//! scan instead of filtering after a full read.

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{DEFAULT_TRANSFER_MAX_ROWS, invalid};
use crate::adapter::LanceAdapter;
use crate::error::{LanceError, Result};
use crate::model::{MAX_SQL_BYTES, RunProvenance, ScanRequest, SqlOperation, SqlRequest, SqlTable};
use crate::sql::{quote_identifier, quote_literal};
use crate::stream::BatchStream;

/// Most keys an explicit-row export may name.
pub const MAX_EXPORT_KEYS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportKey {
    Int(i64),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportScope {
    #[default]
    Table,
    /// Rows matching a SQL boolean expression over the table's columns, the
    /// same stable-predicate syntax as updates and deletes.
    Filter { predicate: String },
    /// Rows whose `key_column` equals one of `keys` (selected grid rows).
    Keys {
        key_column: String,
        keys: Vec<ExportKey>,
    },
    /// One read-only SELECT. Only the exported table is registered, under
    /// its own name.
    Query { sql: String },
}

impl ExportScope {
    pub fn is_table(&self) -> bool {
        matches!(self, Self::Table)
    }
}

/// The stream an export writes and the dataset version it read.
pub struct ScopedExportSource {
    pub schema: arrow_schema::SchemaRef,
    pub stream: BatchStream,
    pub resolved_version: Option<u64>,
}

fn key_literal(key: &ExportKey) -> Result<String> {
    match key {
        ExportKey::Int(value) => Ok(value.to_string()),
        ExportKey::Text(value) => {
            if value.contains('\0') {
                return Err(invalid("keys", "export keys must not contain NUL bytes"));
            }
            Ok(quote_literal(value))
        }
    }
}

/// The SQL a non-table scope runs, or `None` for [`ExportScope::Table`].
/// Validates the scope (including SQL AST safety); nothing is read.
pub fn export_scope_sql(table: &str, scope: &ExportScope) -> Result<Option<String>> {
    let from = quote_identifier(table);
    let sql = match scope {
        ExportScope::Table => return Ok(None),
        ExportScope::Filter { predicate } => {
            let predicate = predicate.trim();
            if predicate.is_empty() {
                return Err(invalid("predicate", "an export filter must not be empty"));
            }
            if predicate.contains('\0') {
                return Err(invalid(
                    "predicate",
                    "an export filter must not contain NUL bytes",
                ));
            }
            format!("SELECT * FROM {from} WHERE ({predicate})")
        }
        ExportScope::Keys { key_column, keys } => {
            let key_column = key_column.trim();
            if key_column.is_empty() {
                return Err(invalid("key_column", "a key column is required"));
            }
            if keys.is_empty() {
                return Err(invalid("keys", "select at least one row to export"));
            }
            if keys.len() > MAX_EXPORT_KEYS {
                return Err(invalid(
                    "keys",
                    format!("no more than {MAX_EXPORT_KEYS} rows may be exported by key"),
                ));
            }
            let literals = keys.iter().map(key_literal).collect::<Result<Vec<_>>>()?;
            format!(
                "SELECT * FROM {from} WHERE {} IN ({})",
                quote_identifier(key_column),
                literals.join(", ")
            )
        }
        ExportScope::Query { sql } => {
            if sql.trim().is_empty() {
                return Err(invalid("sql", "an export query must not be empty"));
            }
            sql.trim().trim_end_matches(';').to_owned()
        }
    };
    if sql.len() > MAX_SQL_BYTES {
        return Err(invalid(
            "sql",
            format!("the export query exceeds the {MAX_SQL_BYTES}-byte limit"),
        ));
    }
    let request = SqlRequest::new(sql.clone(), vec![SqlTable::new(table)]);
    if crate::sql::validate(&request)? != SqlOperation::Query {
        return Err(LanceError::unsafe_sql(
            "an export query must be a single SELECT",
        ));
    }
    Ok(Some(sql))
}

impl LanceAdapter {
    /// Opens the rows `scope` selects from `table` at `version` (head when
    /// `None`), capped at [`DEFAULT_TRANSFER_MAX_ROWS`] for whole-table
    /// exports. Queries must be a single SELECT; EXPLAIN is refused.
    pub async fn open_export_source(
        &self,
        table: &str,
        version: Option<u64>,
        scope: &ExportScope,
        cancellation: CancellationToken,
    ) -> Result<ScopedExportSource> {
        let Some(sql) = export_scope_sql(table, scope)? else {
            let mut scan = ScanRequest::new(table);
            scan.version = version;
            scan.limit = DEFAULT_TRANSFER_MAX_ROWS as usize;
            let result = self.scan(scan, cancellation).await?;
            return Ok(ScopedExportSource {
                resolved_version: first_version(&result.provenance),
                schema: result.schema,
                stream: result.stream,
            });
        };
        if version == Some(0) {
            return Err(LanceError::invalid_input(
                "version",
                "dataset versions start at 1",
            ));
        }
        let mut registration = SqlTable::new(table);
        registration.version = version;
        let request = SqlRequest::new(sql, vec![registration]);
        let result = self
            .execute_validated_sql(request, SqlOperation::Query, cancellation)
            .await?;
        Ok(ScopedExportSource {
            resolved_version: first_version(&result.provenance.run),
            schema: result.schema,
            stream: result.stream,
        })
    }
}

fn first_version(provenance: &RunProvenance) -> Option<u64> {
    provenance.tables.first().map(|table| table.version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_build_quoted_bounded_sql() {
        assert_eq!(
            export_scope_sql("items", &ExportScope::Table).unwrap(),
            None
        );
        assert_eq!(
            export_scope_sql(
                "my \"items\"",
                &ExportScope::Filter {
                    predicate: " score > 2 ".into()
                }
            )
            .unwrap()
            .unwrap(),
            "SELECT * FROM \"my \"\"items\"\"\" WHERE (score > 2)"
        );
        assert_eq!(
            export_scope_sql(
                "items",
                &ExportScope::Filter {
                    predicate: "text = 'a;b'".into()
                }
            )
            .unwrap()
            .unwrap(),
            "SELECT * FROM \"items\" WHERE (text = 'a;b')"
        );
        assert_eq!(
            export_scope_sql(
                "items",
                &ExportScope::Keys {
                    key_column: "id".into(),
                    keys: vec![ExportKey::Int(3), ExportKey::Text("o'k".into())],
                }
            )
            .unwrap()
            .unwrap(),
            "SELECT * FROM \"items\" WHERE \"id\" IN (3, 'o''k')"
        );
    }

    #[test]
    fn scopes_reject_empty_or_unbounded_input() {
        let filter = |predicate: &str| ExportScope::Filter {
            predicate: predicate.into(),
        };
        assert!(export_scope_sql("items", &filter("  ")).is_err());
        assert!(export_scope_sql("items", &filter("1 = 1; DROP TABLE items")).is_err());
        assert!(export_scope_sql("items", &filter("1 = 1\0")).is_err());
        let keys = |keys: Vec<ExportKey>| ExportScope::Keys {
            key_column: "id".into(),
            keys,
        };
        assert!(export_scope_sql("items", &keys(Vec::new())).is_err());
        assert!(
            export_scope_sql(
                "items",
                &keys((0..=MAX_EXPORT_KEYS as i64).map(ExportKey::Int).collect())
            )
            .is_err()
        );
        assert!(export_scope_sql("items", &ExportScope::Query { sql: String::new() }).is_err());
    }
}
