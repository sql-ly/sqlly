//! Sends one read-only `.show` command through the normal query service and
//! collects its first result set. Runs off the UI thread, so failures carry
//! the server's raw text only; every visible word is chosen at render.

use std::sync::Arc;

use sqlly_core::ConnectionProfile;
use sqlly_services::{QueryEvent, QueryExecutor};
use tokio_util::sync::CancellationToken;

use super::model::{EXTENT_CAP, FetchError, RawTable, classify_error};

const ROW_BUFFER: usize = 256;

/// The collected first result set, and whether rows past the cap arrived
/// (and were dropped) client-side.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fetched {
    pub table: RawTable,
    pub truncated: bool,
}

/// Whether the command only reads, per the shared Kusto safety rules. The
/// view refuses anything else before sending.
pub fn is_read_only(command: &str) -> bool {
    sqlly_intel::query::safety::kusto::first_non_read(command).is_none()
}

/// Fold one event into `fetched`; `Some(result)` once terminal.
pub fn fold_event(fetched: &mut Fetched, event: QueryEvent) -> Option<Result<(), FetchError>> {
    match event {
        QueryEvent::ResultSet { index: 0, columns } => fetched.table.columns = columns,
        QueryEvent::Rows { index: 0, rows } => {
            let room = EXTENT_CAP.saturating_sub(fetched.table.rows.len());
            if rows.len() > room {
                fetched.truncated = true;
            }
            fetched.table.rows.extend(rows.into_iter().take(room));
        }
        QueryEvent::Error { message } => return Some(Err(classify_error(&message))),
        QueryEvent::Completed { .. } => return Some(Ok(())),
        QueryEvent::Cancelled => return Some(Err(FetchError::Failed(String::new()))),
        _ => {}
    }
    None
}

/// Run `command` and collect its first result set. `cancel` stops the
/// wait: the running command is cancelled on the cluster by its task id
/// and the fetch ends as a cancellation, whose result the view discards.
pub async fn fetch(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    command: String,
    cancel: CancellationToken,
) -> Result<Fetched, FetchError> {
    if !is_read_only(&command) {
        return Err(FetchError::Failed(String::new()));
    }
    let mut handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(FetchError::Failed(String::new())),
        handle = executor.execute(&profile, &command, ROW_BUFFER) => {
            handle.map_err(|e| classify_error(&e.to_string()))?
        }
    };
    let mut fetched = Fetched::default();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = executor.cancel(&handle.task_id).await;
                return Err(FetchError::Failed(String::new()));
            }
            event = handle.events.recv() => match event {
                Some(event) => {
                    if let Some(result) = fold_event(&mut fetched, event) {
                        return result.map(|()| fetched);
                    }
                }
                None => return Ok(fetched),
            },
        }
    }
}
