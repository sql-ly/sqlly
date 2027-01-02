//! Reading one SELECT at the reader's own pace. The check's reader hands rows
//! to a function that cannot wait; a writer has to.

use std::sync::Arc;

use sqlly_core::ResultColumn;
use sqlly_intel::query::safety::check_connection_policy_for;
use tokio_util::sync::CancellationToken;

use super::run::Ends;
use crate::datacompare::proof::catalog::Rows;
use crate::datacompare::proof::reader::{ReadError, Side};
use crate::datacompare::proof::report::Incomplete;
use crate::datacompare::proof::sql::without_set_config;
use crate::datacompare::proof::types::Dialect;
use crate::masking::mask_error_values;
use crate::query::{QueryEvent, QueryExecutor, QueryHandle};

const ROW_BUFFER: usize = 1_000;

/// Connections opened under a name of their own, closed however it ends.
pub(super) struct Sessions {
    name: String,
    queries: [Arc<dyn QueryExecutor>; 2],
}

impl Sessions {
    pub(super) fn new(ends: &Ends) -> Self {
        Self {
            name: format!("verified-sync-{}-", uuid::Uuid::new_v4()),
            queries: [ends.source.queries.clone(), ends.target.queries.clone()],
        }
    }

    pub(super) fn source(&self) -> String {
        format!("{}s", self.name)
    }

    pub(super) fn target(&self) -> String {
        format!("{}t", self.name)
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        for queries in &self.queries {
            queries.close_sessions(&self.name);
        }
    }
}

/// One SELECT, handed over batch by batch at the reader's pace.
pub(super) struct Puller {
    side: Side,
    sql: String,
    handle: QueryHandle,
    pub(super) columns: Vec<ResultColumn>,
}

/// A server's error without the stored values it may quote.
fn failed(side: &Side, sql: &str, message: &str) -> ReadError {
    let overrides = &side.profile.masking;
    ReadError::Failed(mask_error_values(&side.masking, overrides, sql, message))
}

impl Puller {
    pub(super) async fn open(
        side: &Side,
        session: &str,
        sql: &str,
        cancel: &CancellationToken,
    ) -> Result<Self, ReadError> {
        // As the check does: a connection for SELECT alone refuses a setting.
        let plain;
        let sql: &str = if side.dialect == Dialect::Postgres
            && sql.contains("set_config('")
            && check_connection_policy_for(&side.profile, sql).is_err()
        {
            plain = without_set_config(sql);
            &plain
        } else {
            sql
        };
        let session = side.queries.closable_session(session);
        let opened = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ReadError::Cancelled),
            opened = side
                .queries
                .execute_exact_values(&side.profile, Some(&session), sql, ROW_BUFFER) => opened,
        };
        Ok(Self {
            handle: opened.map_err(|error| failed(side, sql, &error.to_string()))?,
            side: side.clone(),
            sql: sql.to_string(),
            columns: Vec::new(),
        })
    }

    /// `None` only when the server said the result is complete.
    pub(super) async fn next(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<Rows>, ReadError> {
        let error = loop {
            let event = tokio::select! {
                biased;
                () = cancel.cancelled() => break ReadError::Cancelled,
                event = self.handle.events.recv() => event,
            };
            match event {
                Some(QueryEvent::ResultSet { index: 0, columns }) => self.columns = columns,
                Some(QueryEvent::Rows { index: 0, rows }) => return Ok(Some(rows)),
                Some(QueryEvent::Completed { .. }) => return Ok(None),
                Some(QueryEvent::Error { message }) => {
                    return Err(failed(&self.side, &self.sql, &message));
                }
                Some(QueryEvent::Cancelled) => {
                    return Err(ReadError::Incomplete(Incomplete::Stopped));
                }
                Some(QueryEvent::TruncatedCells { .. }) => {
                    break ReadError::Incomplete(Incomplete::Shortened);
                }
                Some(
                    QueryEvent::SpillManifest { .. }
                    | QueryEvent::SpillWindow { .. }
                    | QueryEvent::RowsProgress { .. },
                ) => break ReadError::Incomplete(Incomplete::HeldBack),
                None => return Err(ReadError::Incomplete(Incomplete::EndedEarly)),
                Some(_) => {}
            }
        };
        self.stop().await;
        Err(error)
    }

    pub(super) async fn stop(&self) {
        let _ = self.side.queries.cancel(&self.handle.task_id).await;
    }
}
