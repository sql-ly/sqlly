//! Talking to the server for a capture. Every read asks for full values: a
//! ring is far longer than the preview the ordinary query path returns.

use sqlly_core::{CellValue, ConnectionProfile};

use super::session::{
    ProfilerScope, SessionPlan, leftover_sessions_sql, list_sessions_sql, read_ring_sql,
};
use crate::query::{QueryEvent, QueryExecutor};

/// The warm connection lane a capture polls on, so it does not reconnect
/// every second or hold up anything else on the connection.
const LANE: &str = "query-profiler";

/// Longest one statement may take before it counts as failed.
const STATEMENT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerError {
    /// What the server or the connection reported.
    Server(String),
    /// The statement took longer than [`STATEMENT_TIMEOUT`] or was stopped.
    NoAnswer,
}

impl RunnerError {
    /// Whether the login lacks a permission the profiler needs.
    pub fn is_missing_permission(&self) -> bool {
        matches!(self, Self::Server(message) if super::session::is_missing_permission(message))
    }
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Server(message) => f.write_str(message),
            Self::NoAnswer => write!(f, "no answer within {} s", STATEMENT_TIMEOUT.as_secs()),
        }
    }
}

/// A session that can be watched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningSession {
    pub name: String,
    /// When it started, as the server writes it. Empty when it is stopped.
    pub started: String,
}

/// One read of a session's ring.
#[derive(Debug, Clone, Default)]
pub struct RingRead {
    /// `None` when the session is not running any more.
    pub document: Option<String>,
    /// Events the session dropped before they reached the ring.
    pub dropped: u64,
}

/// Running sessions, and the scope they were found in: server sessions where
/// the server has them, database sessions where only those exist.
pub async fn running_sessions(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
) -> Result<(ProfilerScope, Vec<RunningSession>), RunnerError> {
    let preferred = ProfilerScope::for_database(profile.database_type);
    let (scope, rows) = match rows(queries, profile, &list_sessions_sql(preferred)).await {
        Ok(rows) => (preferred, rows),
        // A plain SQL Server connection can point at Azure SQL Database,
        // which has no server scope. Report the first error if both fail.
        Err(error) if preferred == ProfilerScope::Server => {
            let scope = ProfilerScope::Database;
            match self::rows(queries, profile, &list_sessions_sql(scope)).await {
                Ok(rows) => (scope, rows),
                Err(_) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    Ok((scope, sessions(rows)))
}

/// Sessions with SQLly's own name that are on the server now, running or
/// stopped. Nothing here removes one: it may be somebody's live capture.
pub async fn leftover_sessions(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    scope: ProfilerScope,
) -> Result<Vec<RunningSession>, RunnerError> {
    rows(queries, profile, &leftover_sessions_sql(scope))
        .await
        .map(sessions)
}

fn sessions(rows: Vec<Vec<CellValue>>) -> Vec<RunningSession> {
    rows.into_iter()
        .map(|row| RunningSession {
            name: text(row.first()),
            started: text(row.get(1)),
        })
        .collect()
}

/// Create and start the capture's session. When it is created but will not
/// start, it is removed again.
pub async fn start(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    plan: &SessionPlan,
) -> Result<(), RunnerError> {
    match rows(queries, profile, &plan.start_sql).await {
        Ok(_) => Ok(()),
        Err(error) => {
            let _ = rows(queries, profile, &plan.drop_sql).await;
            Err(error)
        }
    }
}

/// Remove the capture's session.
pub async fn remove(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    plan: &SessionPlan,
) -> Result<(), RunnerError> {
    rows(queries, profile, &plan.drop_sql).await.map(|_| ())
}

pub async fn read(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    scope: ProfilerScope,
    session_name: &str,
) -> Result<RingRead, RunnerError> {
    let rows = rows(queries, profile, &read_ring_sql(scope, session_name)).await?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(RingRead::default());
    };
    let dropped = match row.get(1) {
        Some(CellValue::I64(n)) => u64::try_from(*n).unwrap_or(0),
        other => text(other).parse().unwrap_or(0),
    };
    Ok(RingRead {
        // An empty target still means the session is there.
        document: Some(text(row.first())),
        dropped,
    })
}

fn text(cell: Option<&CellValue>) -> String {
    match cell {
        Some(CellValue::String(text)) => text.clone(),
        Some(CellValue::I64(number)) => number.to_string(),
        _ => String::new(),
    }
}

async fn rows(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
) -> Result<Vec<Vec<CellValue>>, RunnerError> {
    let mut handle = queries
        .execute_full_values(profile, Some(LANE), sql, 16)
        .await
        .map_err(|error| RunnerError::Server(error.to_string()))?;
    let drain = async {
        let mut collected = Vec::new();
        while let Some(event) = handle.events.recv().await {
            match event {
                QueryEvent::Rows { rows, .. } => collected.extend(rows),
                QueryEvent::Error { message } => return Err(RunnerError::Server(message)),
                QueryEvent::Cancelled => return Err(RunnerError::NoAnswer),
                QueryEvent::Completed { .. } => break,
                _ => {}
            }
        }
        Ok(collected)
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        match tokio::time::timeout(STATEMENT_TIMEOUT, drain).await {
            Ok(result) => result,
            Err(_) => {
                let _ = queries.cancel(&handle.task_id).await;
                Err(RunnerError::NoAnswer)
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = STATEMENT_TIMEOUT;
        drain.await
    }
}
