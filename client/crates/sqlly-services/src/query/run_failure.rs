//! Whether the statement of a failed run may have been carried out. The event
//! of a failure has only its text.

use sqlly_core::ConnectionKind;
use sqlly_core::StudioError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunFailure {
    /// Refused before anything was sent.
    NotSent,
    /// The database answered with this error.
    Answered,
    /// Anything else: it may have been carried out.
    Unknown,
}

/// Refusals of a tab's transaction, before the statement is sent.
const NOT_SENT: [&str; 4] = [
    "services.query.errors.transaction_lost",
    "services.query.errors.transaction_unsure",
    "services.query.errors.transaction_already_open",
    "services.query.errors.begin_not_carried_out",
];

/// The audit trail could not take the statement, so it stayed here.
const NOT_RECORDED: &str = "workbench.audit_trail.not_run";

pub(super) const STATEMENT_RUNNING: &str =
    "A statement is already running in this tab's transaction";

impl RunFailure {
    /// `Answered` only on proof: every other error of a driver may just as
    /// well mean that the answer is missing.
    pub fn of(error: &StudioError, engine: ConnectionKind) -> Self {
        match error {
            StudioError::QueryExecutionMessage(message)
                if message.key().is_some_and(|key| NOT_SENT.contains(&key)) =>
            {
                Self::NotSent
            }
            StudioError::InvalidInput(text) if text == STATEMENT_RUNNING => Self::NotSent,
            StudioError::Message(message) if message.key() == Some(NOT_RECORDED) => Self::NotSent,
            StudioError::QueryExecution(text) if is_answer(text, engine) => Self::Answered,
            _ => Self::Unknown,
        }
    }
}

/// SQLite runs in this process, so there is always an answer. The drivers for
/// the two wire protocols begin a server's own error, and no other, with these
/// words, and the code tells whether it can stand in for a missing answer. A
/// SQL Server run ends well for its driver after an error of the server.
fn is_answer(text: &str, engine: ConnectionKind) -> bool {
    match engine {
        ConnectionKind::SqliteFile => true,
        // An attached database can be on another machine.
        ConnectionKind::DuckDbFile => {
            let commit = text.strip_prefix("TransactionContext Error: Failed to commit: ");
            DUCKDB_ANSWERS.iter().any(|kind| text.starts_with(kind))
                || commit.is_some_and(|why| DUCKDB_COMMIT.iter().any(|it| why.starts_with(it)))
        }
        // SQLite checks its constraints before it commits.
        ConnectionKind::HranaHttp => text.contains(" constraint failed"),
        // Has the code in front of the colon if the outcome is open.
        ConnectionKind::PostgresWire => text.starts_with("db error: "),
        ConnectionKind::MySqlWire => {
            let code = text.strip_prefix("Server error: `ERROR ");
            let code = code.and_then(|rest| rest.split_once(' ')?.0.parse().ok());
            code.is_some_and(|code| !MYSQL_UNSURE.contains(&code))
        }
        _ => false,
    }
}

/// Errors of DuckDB itself, not of a connection it uses.
const DUCKDB_ANSWERS: [&str; 5] = [
    "Parser Error: ",
    "Binder Error: ",
    "Catalog Error: ",
    "Constraint Error: ",
    "Conversion Error: ",
];

/// Why DuckDB refuses a COMMIT. It names no kind of error there.
const DUCKDB_COMMIT: [&str; 2] = [
    "PRIMARY KEY or UNIQUE constraint violation: ",
    "Duplicate key \"",
];

/// The server shuts down, failed while it committed, ended the connection or
/// lost it, or (TiDB) does not know the outcome.
const MYSQL_UNSURE: [u16; 7] = [1053, 1180, 1927, 2006, 2013, 4031, 8501];

/// How the latest failed runs ended, until someone asks.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Default)]
pub(super) struct RunFailures(
    std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(String, RunFailure)>>>,
);

#[cfg(not(target_arch = "wasm32"))]
impl RunFailures {
    const KEPT: usize = 256;

    pub(super) fn note(&self, task_id: &str, failure: RunFailure) {
        let mut ends = self.0.lock().expect("run ends poisoned");
        if ends.len() >= Self::KEPT {
            ends.pop_front();
        }
        ends.push_back((task_id.to_string(), failure));
    }

    pub(super) fn of(&self, task_id: &str) -> Option<RunFailure> {
        let ends = self.0.lock().expect("run ends poisoned");
        ends.iter()
            .find(|(id, _)| id == task_id)
            .map(|(_, failure)| *failure)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::super::{manual_tx, producer};
    use super::*;

    #[test]
    fn a_refusal_before_sending_was_not_sent() {
        for refusal in [
            manual_tx::transaction_lost(),
            manual_tx::transaction_unsure(),
            manual_tx::transaction_already_open(),
            manual_tx::begin_not_carried_out(),
            manual_tx::statement_running(),
        ] {
            let failure = RunFailure::of(&refusal, ConnectionKind::Tds);
            assert_eq!(failure, RunFailure::NotSent, "{refusal}");
        }
    }

    #[test]
    fn a_servers_own_error_is_an_answer() {
        for (engine, text) in [
            (
                ConnectionKind::PostgresWire,
                "db error: ERROR: duplicate key",
            ),
            (
                ConnectionKind::MySqlWire,
                "Server error: `ERROR 1062 (23000): Duplicate'",
            ),
            (ConnectionKind::SqliteFile, "no such table: t"),
            (
                ConnectionKind::DuckDbFile,
                "Constraint Error: Duplicate key",
            ),
        ] {
            let error = StudioError::QueryExecution(text.into());
            assert_eq!(
                RunFailure::of(&error, engine),
                RunFailure::Answered,
                "{text}"
            );
        }
    }

    /// Also an error that is only a text.
    #[test]
    fn without_proof_the_end_is_unknown() {
        let lost = "The connection was lost after the command was sent, so it is not known whether it was carried out";
        for (engine, error) in [
            (
                ConnectionKind::Resp,
                StudioError::QueryExecution(lost.into()),
            ),
            (
                ConnectionKind::OracleNet,
                StudioError::QueryExecution("ORA-03113".into()),
            ),
            (
                ConnectionKind::Tds,
                StudioError::QueryExecution("Protocol error".into()),
            ),
            (
                ConnectionKind::PostgresWire,
                StudioError::QueryExecution("connection closed".into()),
            ),
            (
                ConnectionKind::PostgresWire,
                StudioError::QueryExecution("db error 57P01: FATAL: ending".into()),
            ),
            (
                ConnectionKind::MySqlWire,
                StudioError::QueryExecution("Driver error: `x'".into()),
            ),
            (
                ConnectionKind::MySqlWire,
                StudioError::QueryExecution("Server error: `ERROR 2013 (HY000): Lost'".into()),
            ),
            (
                ConnectionKind::MySqlWire,
                StudioError::QueryExecution("Server error: without a code".into()),
            ),
            (
                ConnectionKind::DuckDbFile,
                StudioError::QueryExecution("IO Error: server closed the connection".into()),
            ),
            (
                ConnectionKind::SqliteFile,
                StudioError::Other("db error".into()),
            ),
            (
                ConnectionKind::PostgresWire,
                StudioError::Connection("db error".into()),
            ),
            (
                ConnectionKind::Tds,
                producer::change_unknown_if_lost(StudioError::Connection("reset".into()), false),
            ),
        ] {
            assert_eq!(
                RunFailure::of(&error, engine),
                RunFailure::Unknown,
                "{error}"
            );
        }
    }
}
