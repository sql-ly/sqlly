//! What runs right now, who may see it, and the script that stops a session.
//!
//! Visibility and the right to stop a session follow the workspace role:
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/monitor-using-dmv>

use chrono::{DateTime, Utc};

use super::query_text::{QueryText, TEXT_LIMIT};
use super::rows::{ReadProblem, Row, Rows, classify_error};

/// Whose sessions a live listing covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    /// The Admin-only view answered, so every session is listed.
    AllSessions,
    /// The Admin-only view was refused: only the reader's own sessions.
    OwnOnly,
    /// The check failed for another reason. Must not be shown as "all".
    Unknown,
}

/// Only workspace admins can read `sys.dm_exec_connections`, so reading it
/// tells whether the session list is everyone's.
pub const VISIBILITY_SQL: &str =
    "SELECT COUNT(*) AS connection_count FROM sys.dm_exec_connections;";

pub fn visibility(probe: Result<(), &str>) -> Visibility {
    match probe {
        Ok(()) => Visibility::AllSessions,
        Err(message) if classify_error(message) == ReadProblem::Forbidden => Visibility::OwnOnly,
        Err(_) => Visibility::Unknown,
    }
}

/// Running requests, plus idle sessions that still hold a transaction open
/// (they can block others without running anything). `full` adds the query
/// text and leaves system sessions out; pass `false` when that read failed.
pub fn sessions_sql(limit: u32, full: bool) -> String {
    let limit = limit.clamp(1, 1000);
    let (text, join, user_only) = if full {
        (
            format!("LEFT(t.text, {TEXT_LIMIT})"),
            "\nOUTER APPLY sys.dm_exec_sql_text(r.sql_handle) AS t",
            "\n  AND s.is_user_process = 1",
        )
    } else {
        ("CAST(NULL AS varchar(1))".to_string(), "", "")
    };
    format!(
        "SELECT TOP ({limit})
    s.session_id,
    s.login_name,
    s.program_name,
    COALESCE(r.status, s.status) AS status,
    r.command,
    CONVERT(varchar(23), s.login_time, 126) AS login_time,
    CONVERT(varchar(23), r.start_time, 126) AS start_time,
    r.total_elapsed_time AS elapsed_ms,
    r.cpu_time AS cpu_ms,
    r.wait_type,
    r.blocking_session_id,
    s.open_transaction_count,
    CONVERT(varchar(36), r.dist_statement_id) AS statement_id,
    {text} AS query_text
FROM sys.dm_exec_sessions AS s
LEFT JOIN sys.dm_exec_requests AS r
    ON r.session_id = s.session_id{join}
WHERE s.session_id <> @@SPID{user_only}
  AND (r.session_id IS NOT NULL OR s.open_transaction_count > 0)
ORDER BY r.total_elapsed_time DESC;
"
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveSession {
    pub session_id: i64,
    pub login: Option<String>,
    pub program: Option<String>,
    pub status: Option<String>,
    /// As the server wrote them, so a stop script can compare exactly.
    pub login_time: Option<String>,
    pub start_time: Option<String>,
    pub elapsed_ms: Option<i64>,
    pub blocked_by: Option<i64>,
    pub open_transactions: Option<i64>,
    pub text: Option<QueryText>,
}

/// One entry per row, in order: a grid row index is an index here. A row
/// without a usable session ID reads as `None`.
pub fn sessions(rows: &Rows) -> Vec<Option<LiveSession>> {
    rows.iter().map(|row| session(&row)).collect()
}

fn session(row: &Row<'_>) -> Option<LiveSession> {
    Some(LiveSession {
        session_id: row.whole("session_id").filter(|id| *id > 0)?,
        login: row.string("login_name"),
        program: row.string("program_name"),
        status: row.string("status"),
        login_time: row.string("login_time"),
        start_time: row.string("start_time"),
        elapsed_ms: row.whole("elapsed_ms"),
        blocked_by: row.whole("blocking_session_id").filter(|id| *id > 0),
        open_transactions: row.whole("open_transaction_count"),
        text: QueryText::read(row, "query_text", TEXT_LIMIT),
    })
}

/// How many listed sessions wait on `session_id`.
pub fn blocked_by(all: &[Option<LiveSession>], session_id: i64) -> usize {
    all.iter()
        .flatten()
        .filter(|s| s.blocked_by == Some(session_id))
        .count()
}

/// A script that ends `target` only if it is still the session that was
/// confirmed. Session IDs are reused, and a session moves on to other
/// queries, so the user, the sign-in time and the query's start time must
/// all still match. `None` when the listing did not name enough to check.
pub fn stop_script(target: &LiveSession, seen_at: DateTime<Utc>) -> Option<String> {
    let id = target.session_id;
    let login = target.login.as_deref()?.replace('\'', "''");
    let login_time = checked_time(target.login_time.as_deref()?)?;
    let request = match target.start_time.as_deref() {
        Some(start) => format!(
            "EXISTS (SELECT 1 FROM sys.dm_exec_requests AS r
              WHERE r.session_id = s.session_id
                AND CONVERT(varchar(23), r.start_time, 126) = '{}')",
            checked_time(start)?
        ),
        None => "NOT EXISTS (SELECT 1 FROM sys.dm_exec_requests AS r
                  WHERE r.session_id = s.session_id)"
            .to_string(),
    };
    Some(format!(
        "-- Ends session {id}, listed at {}.
-- Its uncommitted work is rolled back. Nothing happens if the session has
-- moved on to something else since.
IF EXISTS (
    SELECT 1 FROM sys.dm_exec_sessions AS s
    WHERE s.session_id = {id}
      AND s.login_name = N'{login}'
      AND CONVERT(varchar(23), s.login_time, 126) = '{login_time}'
      AND {request}
)
    KILL {id};
ELSE
    THROW 50000, 'Session {id} has changed since it was listed. Nothing was stopped.', 1;
",
        seen_at.format("%Y-%m-%d %H:%M:%S UTC")
    ))
}

/// The time as is, when it holds nothing but a timestamp's characters.
fn checked_time(text: &str) -> Option<&str> {
    let ok = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | ':' | '.' | 'T' | ' '));
    ok.then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::sample;
    use chrono::TimeZone;

    fn at() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap()
    }

    #[test]
    fn only_a_successful_admin_read_means_all_sessions() {
        assert_eq!(visibility(Ok(())), Visibility::AllSessions);
        assert_eq!(
            visibility(Err(
                "The user does not have permission to perform this action."
            )),
            Visibility::OwnOnly
        );
        assert_eq!(visibility(Err("timed out")), Visibility::Unknown);
    }

    #[test]
    fn idle_sessions_with_open_transactions_are_listed() {
        let sql = sessions_sql(5000, true);
        assert!(sql.contains("TOP (1000)") && sql.contains("open_transaction_count > 0"));
        assert!(sql.contains("dm_exec_sql_text"));
        let basic = sessions_sql(10, false);
        assert!(!basic.contains("dm_exec_sql_text") && !basic.contains("is_user_process"));
    }

    #[test]
    fn a_stop_script_checks_the_session_is_still_the_same_one() {
        let mut target = sessions(&sample::live(at())).remove(0).unwrap();
        target.login = Some("o'hara@larkspur.example".into());
        let sql = stop_script(&target, at()).unwrap();
        assert!(sql.contains("N'o''hara@larkspur.example'"));
        assert!(sql.contains(target.start_time.as_deref().unwrap()));
        assert!(sql.contains(&format!("KILL {};", target.session_id)));

        target.start_time = None;
        assert!(
            stop_script(&target, at())
                .unwrap()
                .contains("AND NOT EXISTS")
        );
    }

    #[test]
    fn no_stop_script_without_enough_to_check() {
        let good = sessions(&sample::live(at())).remove(0).unwrap();
        for change in [
            |s: &mut LiveSession| s.login = None,
            |s: &mut LiveSession| s.login_time = None,
            |s: &mut LiveSession| s.login_time = Some("'; DROP TABLE x --".into()),
            |s: &mut LiveSession| s.start_time = Some("x'".into()),
        ] {
            let mut target = good.clone();
            change(&mut target);
            assert_eq!(stop_script(&target, at()), None);
        }
    }

    #[test]
    fn blocking_is_counted_from_the_listing() {
        let all = sessions(&sample::live(at()));
        let blocker = all.iter().flatten().find_map(|s| s.blocked_by).unwrap();
        assert!(blocked_by(&all, blocker) >= 1);
        assert_eq!(blocked_by(&all, 99_999), 0);
    }
}
