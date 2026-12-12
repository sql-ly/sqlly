//! Sends one stage request through the normal query service and folds its
//! event stream into a [`RequestOutcome`]. Runs off the UI thread, so it
//! carries raw server text only; every visible word is chosen at render.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlly_core::{ConnectionProfile, StudioError};
use sqlly_services::{QueryEvent, QueryExecutor};
use tokio_util::sync::CancellationToken;

use super::model::{CLIENT_GRACE_SECS, Ending, PREVIEW_ROWS, RequestOutcome, SERVER_TIMEOUT_SECS};

const ROW_BUFFER: usize = 64;
/// How long to wait for the executor to confirm a cancel before giving up.
const CANCEL_CONFIRM: Duration = Duration::from_secs(5);

/// Pure fold of one event into the outcome; `true` once terminal. Only the
/// first result set is kept, capped at the preview size.
pub fn fold_event(outcome: &mut RequestOutcome, event: QueryEvent) -> bool {
    match event {
        QueryEvent::ResultSet { index: 0, columns } => outcome.columns = columns,
        QueryEvent::Rows { index: 0, rows } => {
            let room = (PREVIEW_ROWS as usize).saturating_sub(outcome.rows.len());
            outcome.rows.extend(rows.into_iter().take(room));
        }
        QueryEvent::ServerStatistics { statistics } => {
            if let Some(ms) = statistics.server_duration_ms {
                outcome.server_ms = Some(ms);
            }
        }
        QueryEvent::Error { message } => {
            outcome.end = Ending::Error(message);
            return true;
        }
        QueryEvent::Completed { .. } => return true,
        QueryEvent::Cancelled => {
            outcome.end = Ending::Canceled { confirmed: true };
            return true;
        }
        _ => {}
    }
    false
}

/// How a failed `execute` call ends the request: a transport failure is
/// told apart by the error's kind, not by its text.
fn execute_error(error: &StudioError) -> Ending {
    match error {
        StudioError::Connection(_) | StudioError::ConnectionMessage(_) => {
            Ending::Unreachable(error.detail().trim().to_string())
        }
        _ => Ending::Error(error.to_string()),
    }
}

pub async fn execute_request(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    request: String,
    cancel: CancellationToken,
) -> RequestOutcome {
    let started = Instant::now();
    let mut outcome = RequestOutcome::default();
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(u64::from(SERVER_TIMEOUT_SECS + CLIENT_GRACE_SECS));
    let finish = |mut outcome: RequestOutcome, end: Option<Ending>| {
        if let Some(end) = end {
            outcome.end = end;
        }
        outcome.client_ms = started.elapsed().as_millis();
        outcome
    };
    // Connecting (or an interactive sign-in) can block before any handle
    // exists: Stop and the deadline apply to that wait too.
    let mut handle = tokio::select! {
        result = executor.execute(&profile, &request, ROW_BUFFER) => match result {
            Ok(handle) => handle,
            Err(error) => return finish(outcome, Some(execute_error(&error))),
        },
        _ = cancel.cancelled() => {
            return finish(outcome, Some(Ending::Canceled { confirmed: false }));
        }
        _ = tokio::time::sleep_until(deadline) => {
            return finish(outcome, Some(Ending::TimedOut));
        }
    };
    // Phase 1: stream until the request ends, Stop, or the deadline.
    let timed_out = loop {
        tokio::select! {
            event = handle.events.recv() => match event {
                Some(event) => {
                    if fold_event(&mut outcome, event) {
                        return finish(outcome, None);
                    }
                }
                None => return finish(outcome, None),
            },
            _ = cancel.cancelled() => break false,
            _ = tokio::time::sleep_until(deadline) => break true,
        }
    };
    // Phase 2: ask the executor to cancel and wait briefly for it to say so.
    let _ = executor.cancel(&handle.task_id).await;
    let unconfirmed = if timed_out {
        Ending::TimedOut
    } else {
        Ending::Canceled { confirmed: false }
    };
    let confirm_by = tokio::time::Instant::now() + CANCEL_CONFIRM;
    loop {
        tokio::select! {
            event = handle.events.recv() => match event {
                Some(event) => {
                    if fold_event(&mut outcome, event) {
                        // A timeout stays a timeout however the stream ends.
                        return finish(outcome, timed_out.then_some(Ending::TimedOut));
                    }
                }
                None => return finish(outcome, Some(unconfirmed)),
            },
            _ = tokio::time::sleep_until(confirm_by) => {
                return finish(outcome, Some(unconfirmed));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{CellValue, ResultColumn, ServerStatistics};

    #[test]
    fn fold_keeps_first_set_capped_and_server_time() {
        let mut o = RequestOutcome::default();
        assert!(!fold_event(
            &mut o,
            QueryEvent::ResultSet {
                index: 0,
                columns: vec![ResultColumn {
                    name: "a".into(),
                    data_type: "long".into(),
                    nullable: false
                }],
            }
        ));
        let batch = |n: usize| (0..n).map(|i| vec![CellValue::I64(i as i64)]).collect();
        fold_event(
            &mut o,
            QueryEvent::Rows {
                index: 0,
                rows: batch(150),
            },
        );
        fold_event(
            &mut o,
            QueryEvent::Rows {
                index: 0,
                rows: batch(150),
            },
        );
        fold_event(
            &mut o,
            QueryEvent::Rows {
                index: 1,
                rows: batch(3),
            },
        );
        assert_eq!(o.rows.len(), PREVIEW_ROWS as usize);
        fold_event(
            &mut o,
            QueryEvent::ServerStatistics {
                statistics: Box::new(ServerStatistics {
                    server_duration_ms: Some(812.0),
                    ..Default::default()
                }),
            },
        );
        assert_eq!(o.server_ms, Some(812.0));
        assert!(fold_event(&mut o, QueryEvent::Completed { elapsed_ms: 9 }));
        assert_eq!(o.end, Ending::Completed);
    }

    #[test]
    fn fold_terminal_states() {
        let mut o = RequestOutcome::default();
        assert!(fold_event(&mut o, QueryEvent::Cancelled));
        assert_eq!(o.end, Ending::Canceled { confirmed: true });
        let mut o = RequestOutcome::default();
        assert!(fold_event(
            &mut o,
            QueryEvent::Error {
                message: "Request is invalid".into()
            }
        ));
        assert_eq!(o.end, Ending::Error("Request is invalid".into()));
        // Unreported statistics never become zero.
        let mut o = RequestOutcome::default();
        fold_event(
            &mut o,
            QueryEvent::ServerStatistics {
                statistics: Box::new(ServerStatistics::default()),
            },
        );
        assert_eq!(o.server_ms, None);
    }

    #[test]
    fn a_transport_failure_is_classified_by_kind() {
        assert_eq!(
            execute_error(&StudioError::Connection("dns failure".into())),
            Ending::Unreachable("dns failure".into())
        );
        assert!(matches!(
            execute_error(&StudioError::QueryExecution("bad".into())),
            Ending::Error(_)
        ));
    }
}
