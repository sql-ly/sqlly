//! One read for a tool: refuse anything that is not a read, collect the first
//! result set up to a cap, and say when the answer is only part of it.

use std::sync::Arc;

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn};
use tokio_util::sync::CancellationToken;

use crate::masking::{
    MaskingOverrides, MaskingRules, mask_error_values_from, mask_error_values_on,
};
use crate::{QueryEvent, QueryExecutor};

const ROW_BUFFER: usize = 256;

/// Bytes of values kept from one read, whatever its number of rows.
pub const MAX_BYTES: usize = 64 * 1024 * 1024;

/// The first result set of one read. Columns are found by name, so a server
/// version that adds, drops or reorders columns never shifts a value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolTable {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    /// There was more than the row or byte limit allows, and reading stopped
    /// there. A conclusion drawn from this table must say so.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// Not sent: the text would change something, or could not be judged.
    #[error("not a read: {0}")]
    NotARead(String),
    /// The stream stopped without completing, so the rows are not the answer.
    #[error("the result ended before the server said it was complete")]
    EndedEarly,
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

/// Takes the stored values a server quotes out of its errors, by the masking
/// rules of one connection. For every error of a read of the user's tables.
#[derive(Clone, Debug)]
pub struct ErrorMask {
    engine: DatabaseType,
    rules: MaskingRules,
    overrides: MaskingOverrides,
}

impl ErrorMask {
    pub fn new(rules: MaskingRules, profile: &ConnectionProfile) -> Self {
        Self {
            engine: profile.database_type,
            rules,
            overrides: profile.masking.clone(),
        }
    }

    /// `sql` is what was sent. What it says stays in the message, so when it
    /// holds values SQLLY read from a table, give a text with the names only.
    pub fn text(&self, sql: &str, message: &str) -> String {
        mask_error_values_on(self.engine, &self.rules, &self.overrides, sql, message)
    }

    /// For a statement that can read more than it names, such as one under
    /// row-level security. Only what `known` says stays.
    pub fn text_of_any_read(&self, known: &str, message: &str) -> String {
        mask_error_values_from(
            Some(self.engine),
            &self.rules,
            &self.overrides,
            "*",
            known,
            message,
        )
    }

    pub fn error(&self, sql: &str, error: ReadError) -> ReadError {
        match error {
            ReadError::Failed(message) => ReadError::Failed(self.text(sql, &message)),
            other => other,
        }
    }
}

impl ToolTable {
    /// The first of `names` the table has, matched without case.
    pub fn column(&self, names: &[&str]) -> Option<usize> {
        names.iter().find_map(|wanted| {
            self.columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(wanted))
        })
    }

    pub fn cell(&self, row: usize, names: &[&str]) -> Option<&CellValue> {
        self.rows.get(row)?.get(self.column(names)?)
    }

    /// Trimmed text, `None` when absent, null or blank.
    pub fn text(&self, row: usize, names: &[&str]) -> Option<String> {
        let text = match self.cell(row, names)? {
            CellValue::String(s) => s.trim().to_string(),
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(f) => f.to_string(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::Null | CellValue::Bytes(_) => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    /// A finite number, also when the server sent it as text.
    pub fn number(&self, row: usize, names: &[&str]) -> Option<f64> {
        match self.cell(row, names)? {
            CellValue::I64(n) => Some(*n as f64),
            CellValue::F64(f) => Some(*f),
            CellValue::String(s) => s.trim().parse().ok(),
            _ => None,
        }
        .filter(|n: &f64| n.is_finite())
    }

    /// A whole number, exact when the server sent an integer.
    pub fn integer(&self, row: usize, names: &[&str]) -> Option<i64> {
        match self.cell(row, names)? {
            CellValue::I64(n) => Some(*n),
            CellValue::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

/// Run `sql` and collect its first result set, at most `cap` rows and
/// [`MAX_BYTES`]. The connection's own policy still applies on top of the
/// check here.
pub async fn read_table(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    sql: &str,
    cap: usize,
    cancel: &CancellationToken,
) -> Result<ToolTable, ReadError> {
    read_table_within(executor, profile, sql, cap, MAX_BYTES, cancel).await
}

/// [`read_table`] with its own byte limit. The query is stopped on the server
/// as soon as either limit is passed.
pub async fn read_table_within(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    sql: &str,
    cap: usize,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<ToolTable, ReadError> {
    let verdict = sqlly_intel::query::safety::classify_select_only_for(profile.database_type, sql);
    if !verdict.select_only {
        return Err(ReadError::NotARead(verdict.reason.unwrap_or_default()));
    }
    let mut handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ReadError::Cancelled),
        handle = executor.execute_full_values(profile, None, sql, ROW_BUFFER) => {
            handle.map_err(|e| ReadError::Failed(e.to_string()))?
        }
    };
    let mut table = ToolTable::default();
    let mut held = 0usize;
    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = executor.cancel(&handle.task_id).await;
                return Err(ReadError::Cancelled);
            }
            event = handle.events.recv() => event,
        };
        match event {
            Some(QueryEvent::ResultSet { index: 0, columns }) => table.columns = columns,
            Some(QueryEvent::Rows { index: 0, rows }) => {
                for row in rows {
                    held = held.saturating_add(row_bytes(&row));
                    if table.rows.len() >= cap || held > max_bytes {
                        table.truncated = true;
                        let _ = executor.cancel(&handle.task_id).await;
                        return Ok(table);
                    }
                    table.rows.push(row);
                }
            }
            // A port without full values kept rows in a file instead.
            Some(
                QueryEvent::SpillWindow { index: 0, .. }
                | QueryEvent::RowsProgress { index: 0, .. },
            ) => {
                table.truncated = true;
            }
            // The file is ours to delete.
            Some(QueryEvent::SpillManifest { manifest }) => {
                for set in &manifest.result_sets {
                    table.truncated |= set.result_set_index == 0;
                    let _ = crate::take_spilled_rows(set);
                }
            }
            Some(QueryEvent::Error { message }) => return Err(ReadError::Failed(message)),
            Some(QueryEvent::Cancelled) => return Err(ReadError::Cancelled),
            Some(QueryEvent::Completed { .. }) => return Ok(table),
            Some(_) => {}
            None => return Err(ReadError::EndedEarly),
        }
    }
}

/// Text and binary in a row. An empty cell counts a little, so that a wide
/// result of them still ends.
fn row_bytes(row: &[CellValue]) -> usize {
    row.iter()
        .map(|cell| match cell {
            CellValue::String(text) => text.len().max(1),
            CellValue::Bytes(raw) => raw.len().max(1),
            _ => 1,
        })
        .sum()
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use sqlly_core::{MaskRule, RuleScope, SecretProvider, SecretRef, StudioResult};
    use tokio::sync::mpsc;

    use super::*;
    use crate::query::QueryHandle;

    pub fn postgres() -> ConnectionProfile {
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut profile = ConnectionProfile::sql_login("c", "localhost", "u", secret);
        profile.database_type = DatabaseType::Postgres;
        profile
    }

    /// The mask of a connection that hides the columns called `column`.
    pub fn mask_of(column: &str) -> ErrorMask {
        let mut profile = postgres();
        profile.masking.include = vec![MaskRule {
            pattern: column.into(),
            scope: RuleScope::ColumnName,
        }];
        ErrorMask::new(MaskingRules::default(), &profile)
    }

    /// Answers each statement with the next table, then with `error`.
    pub struct Failing {
        answers: Mutex<VecDeque<ToolTable>>,
        error: String,
    }

    impl Failing {
        pub fn new(answers: Vec<ToolTable>, error: &str) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                error: error.to_string(),
            })
        }
    }

    #[async_trait]
    impl QueryExecutor for Failing {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            _: &str,
            _: usize,
        ) -> StudioResult<QueryHandle> {
            let (tx, events) = mpsc::channel(4);
            let answer = self.answers.lock().unwrap().pop_front();
            let sent = match answer {
                Some(ToolTable { columns, rows, .. }) => vec![
                    QueryEvent::ResultSet { index: 0, columns },
                    QueryEvent::Rows { index: 0, rows },
                    QueryEvent::Completed { elapsed_ms: 1 },
                ],
                None => vec![QueryEvent::Error {
                    message: self.error.clone(),
                }],
            };
            for event in sent {
                tx.send(event).await.unwrap();
            }
            Ok(QueryHandle {
                task_id: "failing".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> StudioResult<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef, StudioResult};
    use tokio::sync::mpsc;

    use super::*;
    use crate::query::QueryHandle;

    /// Sends one-row batches without end, until it is cancelled.
    #[derive(Default)]
    struct Endless {
        cell: String,
        stopped: Arc<AtomicBool>,
    }

    #[async_trait]
    impl QueryExecutor for Endless {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            _: &str,
            _: usize,
        ) -> StudioResult<QueryHandle> {
            let (tx, events) = mpsc::channel(4);
            let (cell, stopped) = (self.cell.clone(), Arc::clone(&self.stopped));
            tokio::spawn(async move {
                let columns = Vec::new();
                let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
                while !stopped.load(Ordering::SeqCst) {
                    let rows = vec![vec![CellValue::String(cell.clone())]];
                    if tx.send(QueryEvent::Rows { index: 0, rows }).await.is_err() {
                        return;
                    }
                }
            });
            Ok(QueryHandle {
                task_id: "endless".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> StudioResult<()> {
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn read(cell: &str, cap: usize, max_bytes: usize) -> (ToolTable, bool) {
        let server = Arc::new(Endless {
            cell: cell.to_string(),
            ..Endless::default()
        });
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut profile = ConnectionProfile::sql_login("c", "localhost", "u", secret);
        profile.database_type = DatabaseType::Postgres;
        let table = read_table_within(
            server.clone(),
            &profile,
            "select a from t",
            cap,
            max_bytes,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        (table, server.stopped.load(Ordering::SeqCst))
    }

    #[test]
    fn an_error_shows_no_stored_value_of_a_masked_column() {
        let mask = test_support::mask_of("tax_no");
        let failed = |said: &str| ReadError::Failed(said.to_string());
        let quoted = failed("invalid input syntax for type integer: \"hunter2\"");
        let hidden = mask.error("SELECT tax_no FROM people", quoted.clone());
        assert!(!hidden.to_string().contains("hunter2"), "{hidden}");
        assert_eq!(mask.error("SELECT id FROM people", quoted.clone()), quoted);
        // What the user wrote is no secret to them.
        let own = "SELECT tax_no FROM people WHERE id = 'hunter2'";
        assert_eq!(mask.error(own, quoted.clone()), quoted);
        assert_eq!(
            mask.error(own, ReadError::EndedEarly),
            ReadError::EndedEarly
        );
        let any = mask.text_of_any_read("reader", "role \"reader\" saw \"hunter2\"");
        assert!(any.contains("reader") && !any.contains("hunter2"), "{any}");
    }

    #[tokio::test]
    async fn a_read_past_the_row_cap_is_stopped_on_the_server() {
        let (table, stopped) = read("a", 3, MAX_BYTES).await;
        assert_eq!(table.rows.len(), 3);
        assert!(table.truncated && stopped);
    }

    #[tokio::test]
    async fn a_read_past_the_byte_limit_is_stopped_on_the_server() {
        let (table, stopped) = read(&"x".repeat(40), 1000, 100).await;
        assert_eq!(table.rows.len(), 2);
        assert!(table.truncated && stopped);
    }
}
