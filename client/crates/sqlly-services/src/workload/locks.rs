//! Who waits for whom, and ending a session without hitting a stranger.
//!
//! Session numbers are reused. Every session read here carries a token that
//! belongs to that one login, and [`end_session`] ends a session only while
//! number and token still match.

use std::collections::{BTreeMap, BTreeSet};

use tokio_util::sync::CancellationToken;

use super::capture::run_script;
use super::{Engine, Target, literal};
use crate::audit_trail::{self, AuditAction, AuditEntry, AuditError};
use crate::tool_read::{ReadError, ToolTable};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub id: i64,
    /// What tells this login from a later one with the same number. `None`
    /// when this login may not see it; such a session cannot be ended here.
    pub token: Option<String>,
    pub user: Option<String>,
    pub host: Option<String>,
    pub program: Option<String>,
    pub database: Option<String>,
    pub state: Option<String>,
    /// How long its transaction or statement has been open.
    pub seconds: Option<i64>,
    pub wait: Option<String>,
    pub statement: Option<String>,
    pub blocked_by: Vec<i64>,
}

const PG_TOKEN: &str = "(EXTRACT(EPOCH FROM a.backend_start) * 1000000)::bigint::text";

/// `None` for an engine whose statements do not wait on row locks.
fn sessions_sql(engine: Engine) -> Option<String> {
    Some(match engine {
        Engine::ClickHouse => return None,
        // pg_blocking_pids stops the lock manager for a moment, so it is
        // asked only about sessions that wait for a lock.
        Engine::Postgres => format!(
            "SELECT a.pid AS session_id, {PG_TOKEN} AS token, a.usename AS user_name, \
             a.client_addr::text AS host_name, a.application_name AS program_name, \
             a.datname AS database_name, a.state AS status, \
             EXTRACT(EPOCH FROM (clock_timestamp() - COALESCE(a.xact_start, a.query_start)))\
             ::bigint AS seconds, \
             a.wait_event_type || ': ' || a.wait_event AS wait_text, \
             CASE WHEN a.pid IN (SELECT l.pid FROM pg_catalog.pg_locks l WHERE NOT l.granted) \
             THEN array_to_string(pg_blocking_pids(a.pid), ',') END AS blocked_by, \
             a.query AS statement_text \
             FROM pg_catalog.pg_stat_activity a WHERE a.pid <> pg_backend_pid()"
        ),
        Engine::SqlServer => "SELECT s.session_id, \
             CONVERT(varchar(33), s.login_time, 126) AS token, s.login_name AS user_name, \
             s.host_name, s.program_name, DB_NAME(s.database_id) AS database_name, \
             COALESCE(r.status, s.status) AS status, \
             DATEDIFF(SECOND, COALESCE(r.start_time, s.last_request_start_time), GETDATE()) \
             AS seconds, r.wait_type AS wait_text, \
             CASE WHEN r.blocking_session_id <> 0 AND r.blocking_session_id <> s.session_id \
             THEN r.blocking_session_id END AS blocked_by, t.text AS statement_text \
             FROM sys.dm_exec_sessions s \
             LEFT JOIN sys.dm_exec_requests r ON r.session_id = s.session_id \
             LEFT JOIN sys.dm_exec_connections c ON c.session_id = s.session_id \
             AND c.parent_connection_id IS NULL \
             OUTER APPLY sys.dm_exec_sql_text(COALESCE(r.sql_handle, c.most_recent_sql_handle)) t \
             WHERE s.is_user_process = 1 AND s.session_id <> @@SPID"
            .to_string(),
        Engine::MySql => mysql_sessions(
            "SELECT DISTINCT waiting_pid AS waiting, blocking_pid AS blocking \
             FROM sys.innodb_lock_waits",
        ),
        Engine::MariaDb => mysql_sessions(
            "SELECT DISTINCT q.trx_mysql_thread_id AS waiting, \
             b.trx_mysql_thread_id AS blocking \
             FROM information_schema.INNODB_LOCK_WAITS w \
             JOIN information_schema.INNODB_TRX q ON q.trx_id = w.requesting_trx_id \
             JOIN information_schema.INNODB_TRX b ON b.trx_id = w.blocking_trx_id",
        ),
        Engine::Oracle => oracle_sessions(None),
    })
}

/// `waits` is read once, not once per session. A session with several
/// blockers comes back once for each.
fn mysql_sessions(waits: &str) -> String {
    // The host carries the client's port, so with the user it names one
    // login.
    format!(
        "SELECT p.ID AS session_id, CONCAT(p.USER, '@', p.HOST) AS token, \
         p.USER AS user_name, p.HOST AS host_name, p.DB AS database_name, \
         p.COMMAND AS status, p.TIME AS seconds, p.STATE AS wait_text, \
         w.blocking AS blocked_by, p.INFO AS statement_text \
         FROM information_schema.PROCESSLIST p \
         LEFT JOIN ({waits}) w ON w.waiting = p.ID WHERE p.ID <> CONNECTION_ID()"
    )
}

/// Sessions of the instance this connection is on, or of `instance`. Each
/// read may land on another instance of a cluster, where the same session
/// number is someone else, so the token names the instance too.
fn oracle_sessions(instance: Option<u64>) -> String {
    let (here, sessions, statements, scope) = match instance {
        None => (
            "SYS_CONTEXT('USERENV', 'INSTANCE')",
            "v$session",
            "v$sql q WHERE",
            "s.sid <> SYS_CONTEXT('USERENV', 'SID')".to_string(),
        ),
        Some(instance) => (
            "s.inst_id",
            "gv$session",
            "gv$sql q WHERE q.inst_id = s.inst_id AND",
            format!(
                "s.inst_id = {instance} AND NOT (s.sid = SYS_CONTEXT('USERENV', 'SID') \
                 AND s.inst_id = SYS_CONTEXT('USERENV', 'INSTANCE'))"
            ),
        ),
    };
    format!(
        "SELECT s.sid AS session_id, TO_CHAR(s.serial#) || '@' || {here} AS token, \
         s.username AS user_name, s.machine AS host_name, s.program AS program_name, \
         s.schemaname AS database_name, s.status, s.last_call_et AS seconds, \
         CASE WHEN s.state = 'WAITING' THEN s.event END AS wait_text, \
         CASE WHEN s.blocking_session_status = 'VALID' THEN \
         CASE WHEN s.blocking_instance = {here} THEN s.blocking_session \
         ELSE -(s.blocking_instance * {INSTANCE_STEP} + s.blocking_session) END END \
         AS blocked_by, \
         (SELECT MAX(q.sql_text) FROM {statements} \
         q.sql_id = NVL(s.sql_id, s.prev_sql_id)) AS statement_text \
         FROM {sessions} s WHERE s.type = 'USER' AND {scope}"
    )
}

/// A blocker on another Oracle instance is numbered
/// `-(instance * INSTANCE_STEP + sid)`: its own number may be taken by
/// someone else on this instance.
const INSTANCE_STEP: i64 = 1_000_000;

/// How a session number is shown: `57`, or `57@2` for session 57 of
/// instance 2.
pub fn session_label(id: i64) -> String {
    if id < 0 {
        let id = id.unsigned_abs();
        let step = INSTANCE_STEP.unsigned_abs();
        format!("{}@{}", id % step, id / step)
    } else {
        id.to_string()
    }
}

/// The serial number and instance in an Oracle session's token.
fn oracle_identity(session: &Session) -> Option<(u64, u64)> {
    let (serial, instance) = session.token.as_deref()?.split_once('@')?;
    Some((serial.parse().ok()?, instance.parse().ok()?))
}

/// Every session of a user, blocked or not.
pub async fn read_sessions(
    target: &Target,
    cancel: &CancellationToken,
) -> Result<Vec<Session>, ReadError> {
    match sessions_sql(target.engine) {
        Some(sql) => Ok(parse(&target.read(&sql, cancel).await?)),
        None => Ok(Vec::new()),
    }
}

/// The sessions `wanted` would be among. On an Oracle cluster this read can
/// land on another instance than the one `wanted` was seen on.
async fn read_beside(
    target: &Target,
    wanted: &Session,
    cancel: &CancellationToken,
) -> Result<Vec<Session>, ReadError> {
    let now = read_sessions(target, cancel).await?;
    if target.engine != Engine::Oracle {
        return Ok(now);
    }
    let Some((_, instance)) = oracle_identity(wanted) else {
        return Ok(now);
    };
    let same = |s: &Session| oracle_identity(s).is_some_and(|(_, other)| other == instance);
    if now.iter().any(same) {
        return Ok(now);
    }
    let sql = oracle_sessions(Some(instance));
    Ok(parse(&target.read(&sql, cancel).await?))
}

fn parse(table: &ToolTable) -> Vec<Session> {
    let mut sessions: Vec<Session> = Vec::new();
    for row in 0..table.rows.len() {
        let Some(id) = table.integer(row, &["session_id"]) else {
            continue;
        };
        let text = |name: &str| table.text(row, &[name]);
        let blocked_by: Vec<i64> = text("blocked_by")
            .unwrap_or_default()
            .split(',')
            .filter_map(|id| id.trim().parse().ok())
            .collect();
        // SQL Server lists a session once per request it has open, MySQL
        // once per blocker.
        if let Some(known) = sessions.iter_mut().find(|s| s.id == id) {
            known.blocked_by.extend(blocked_by);
            known.blocked_by.sort_unstable();
            known.blocked_by.dedup();
            continue;
        }
        sessions.push(Session {
            id,
            token: text("token"),
            user: text("user_name"),
            host: text("host_name"),
            program: text("program_name"),
            database: text("database_name"),
            state: text("status"),
            seconds: table.integer(row, &["seconds"]),
            wait: text("wait_text"),
            statement: text("statement_text"),
            blocked_by,
        });
    }
    sessions
}

/// One line of the blocking tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub id: i64,
    pub depth: usize,
    /// Sessions that wait for this one, directly or through others.
    pub waiting: usize,
    /// It waits, through others, for itself: a deadlock the server has not
    /// broken yet.
    pub cycle: bool,
}

/// Lines a tree shows at most. A session with several blockers is listed
/// under each of them, which can multiply.
const LINK_CAP: usize = 1_000;

/// The blocking tree: each session that holds others up, then those waiting
/// for it. Empty when nobody waits.
pub fn chains(sessions: &[Session]) -> Vec<Link> {
    let mut waiters: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut blocked: BTreeSet<i64> = BTreeSet::new();
    for session in sessions {
        for blocker in &session.blocked_by {
            waiters.entry(*blocker).or_default().push(session.id);
            blocked.insert(session.id);
        }
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut roots: Vec<i64> = waiters
        .keys()
        .copied()
        .filter(|id| !blocked.contains(id))
        .collect();
    // The one that holds up the most comes first.
    roots.sort_by_key(|id| std::cmp::Reverse(behind(*id, &waiters).len()));
    // Whoever is left over waits in a ring that has no first session.
    for id in roots.into_iter().chain(blocked.iter().copied()) {
        if !seen.contains(&id) {
            walk(id, &mut Vec::new(), &waiters, &mut seen, &mut out);
        }
    }
    out
}

fn behind(id: i64, waiters: &BTreeMap<i64, Vec<i64>>) -> BTreeSet<i64> {
    let mut found = BTreeSet::new();
    let mut open = vec![id];
    while let Some(next) = open.pop() {
        for waiter in waiters.get(&next).into_iter().flatten() {
            if found.insert(*waiter) {
                open.push(*waiter);
            }
        }
    }
    found
}

fn walk(
    id: i64,
    path: &mut Vec<i64>,
    waiters: &BTreeMap<i64, Vec<i64>>,
    seen: &mut BTreeSet<i64>,
    out: &mut Vec<Link>,
) {
    if out.len() >= LINK_CAP {
        return;
    }
    seen.insert(id);
    let mut waiting = behind(id, waiters);
    let cycle = waiting.remove(&id);
    out.push(Link {
        id,
        depth: path.len(),
        waiting: waiting.len(),
        cycle,
    });
    path.push(id);
    for waiter in waiters.get(&id).into_iter().flatten() {
        if !path.contains(waiter) {
            walk(*waiter, path, waiters, seen, out);
        }
    }
    path.pop();
}

/// The statement that ends `session`, which itself checks the token where the
/// engine allows that. `None` without a token.
pub fn end_session_sql(engine: Engine, session: &Session) -> Option<String> {
    let token = session.token.as_deref()?;
    let id = session.id;
    let quoted = literal(engine, token);
    match engine {
        Engine::ClickHouse => None,
        Engine::Postgres => Some(format!(
            "SELECT pg_terminate_backend(a.pid) AS ended FROM pg_catalog.pg_stat_activity a \
             WHERE a.pid = {id} AND {PG_TOKEN} = {quoted}"
        )),
        Engine::SqlServer => Some(format!(
            "IF EXISTS (SELECT 1 FROM sys.dm_exec_sessions WHERE session_id = {id} \
             AND CONVERT(varchar(33), login_time, 126) = {quoted})\n    KILL {id}\n\
             ELSE\n    RAISERROR('Session {id} has already ended.', 16, 1)"
        )),
        // KILL takes a number only; end_session checks the login just
        // before, and review_script asks the reader to.
        Engine::MySql | Engine::MariaDb => Some(format!("KILL {id}")),
        // Oracle checks the serial number itself.
        Engine::Oracle => oracle_identity(session).map(|(serial, instance)| {
            format!("ALTER SYSTEM KILL SESSION '{id},{serial},@{instance}' IMMEDIATE")
        }),
    }
}

/// [`end_session_sql`] for someone to run by hand, perhaps minutes later.
/// Where the statement cannot check whom it ends, it is commented out below
/// a query that does.
pub fn review_script(engine: Engine, session: &Session) -> Option<String> {
    let sql = end_session_sql(engine, session)?;
    if !matches!(engine, Engine::MySql | Engine::MariaDb) {
        return Some(sql);
    }
    let token = literal(engine, session.token.as_deref()?);
    Some(format!(
        "SELECT ID, USER, HOST, DB, COMMAND, TIME, STATE, INFO\n\
         FROM information_schema.PROCESSLIST\n\
         WHERE ID = {} AND CONCAT(USER, '@', HOST) = {token};\n\n\
         -- Session numbers can be reused. Run this only if the query above returns a row:\n\
         -- {sql};\n",
        session.id
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ended,
    /// Told to end. It is still listed, usually while its work rolls back.
    Ending,
    /// It ended by itself; nothing was sent.
    AlreadyGone,
    /// The number belongs to another login now; nothing was sent.
    Replaced,
    /// It no longer holds anyone up; nothing was sent. Ask again.
    NoLongerBlocking,
    /// The server refused without giving a reason.
    Refused,
}

/// What came of a request to end a session.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub result: Result<Outcome, ReadError>,
    /// The statement was sent, but the audit trail could not be written: why.
    pub unrecorded: Option<String>,
    /// The statement was sent and its answer was lost, so the session may
    /// have ended.
    pub unsure: bool,
}

/// End `session` as the user saw it. Reads the sessions again first and stops
/// if anything that led to the decision has changed; `even_if_idle` skips
/// the check that it still blocks someone.
pub async fn end_session(
    target: &Target,
    session: &Session,
    was_blocking: bool,
    even_if_idle: bool,
    cancel: &CancellationToken,
) -> Report {
    let must_block = was_blocking && !even_if_idle;
    end_and_record(target, session, must_block, cancel, audit_trail::record).await
}

/// A trail that cannot be written does not leave the database blocked: the
/// statement is sent, and the report says that no record exists.
async fn end_and_record(
    target: &Target,
    session: &Session,
    must_block: bool,
    cancel: &CancellationToken,
    record: impl Fn(AuditEntry) -> Result<(), AuditError> + Sync,
) -> Report {
    let mut unrecorded = None;
    let mut sent = false;
    let mut result = end_checked(target, session, must_block, cancel, |sql| {
        sent = true;
        unrecorded = record(audit_entry(target, session, sql))
            .err()
            .map(|error| error.to_string());
    })
    .await;
    let mut unsure = false;
    if let (Err(error), true) = (&result, sent) {
        match read_beside(target, session, cancel).await {
            Ok(now) if check(&now, session, false).is_some() => result = Ok(Outcome::Ended),
            // It is still there, and the server said why.
            Ok(_) if matches!(error, ReadError::Failed(_)) => {}
            _ => unsure = true,
        }
    }
    Report {
        result,
        unrecorded,
        unsure,
    }
}

/// `sending` gets the statement right before it goes out.
async fn end_checked(
    target: &Target,
    session: &Session,
    must_block: bool,
    cancel: &CancellationToken,
    sending: impl FnOnce(&str) + Send,
) -> Result<Outcome, ReadError> {
    let now = read_beside(target, session, cancel).await?;
    if let Some(stop) = check(&now, session, must_block) {
        return Ok(stop);
    }
    let Some(sql) = end_session_sql(target.engine, session) else {
        return Ok(Outcome::Refused);
    };
    // Closed after the last look: nothing goes out, and nothing is recorded.
    if cancel.is_cancelled() {
        return Err(ReadError::Cancelled);
    }
    sending(&sql);
    // On record already, or reported as missing there.
    let direct = Target {
        executor: crate::query::recorded_by_caller(&target.executor),
        ..target.clone()
    };
    let sets = match run_script(&direct, None, &sql, cancel).await {
        // "session marked for kill": Oracle ends it once its work is undone.
        Err(ReadError::Failed(why)) if why.contains("ORA-00031") => Vec::new(),
        sent => sent?,
    };
    if target.engine == Engine::Postgres {
        match sets.first().filter(|set| !set.rows.is_empty()) {
            None => return Ok(Outcome::AlreadyGone),
            Some(set) if !super::flag(set, 0, "ended") => return Ok(Outcome::Refused),
            Some(_) => {}
        }
    }
    // The session has been told to end. Failing to look again does not
    // change that.
    Ok(match read_beside(target, session, cancel).await {
        Ok(after) if check(&after, session, false).is_some() => Outcome::Ended,
        _ => Outcome::Ending,
    })
}

/// Ending someone's session is a decision worth a line in the audit trail.
fn audit_entry(target: &Target, session: &Session, sql: &str) -> AuditEntry {
    let user = session.user.as_deref().unwrap_or("unknown user");
    let mut entry = AuditEntry::new(AuditAction::Approval)
        .on(&target.profile)
        .sql(sql, target.profile.database_type)
        .subject(format!("end session {} ({user})", session.id));
    // Where that session works, which may not be the connection's database.
    entry.database = session.database.clone().or(entry.database);
    entry
}

/// Why `wanted` must not be ended, given the sessions there are now.
fn check(now: &[Session], wanted: &Session, must_block: bool) -> Option<Outcome> {
    let Some(found) = now.iter().find(|s| s.id == wanted.id) else {
        return Some(Outcome::AlreadyGone);
    };
    if wanted.token.is_none() || found.token != wanted.token {
        return Some(Outcome::Replaced);
    }
    let blocks = now.iter().any(|s| s.blocked_by.contains(&wanted.id));
    (must_block && !blocks).then_some(Outcome::NoLongerBlocking)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use sqlly_core::{ConnectionProfile, DatabaseType, StudioResult};

    use super::super::testing::{profile, table};
    use super::*;
    use crate::{QueryEvent, QueryExecutor, QueryHandle};

    fn session(id: i64, blocked_by: &[i64]) -> Session {
        Session {
            id,
            token: Some(format!("t{id}")),
            blocked_by: blocked_by.to_vec(),
            ..Session::default()
        }
    }

    fn ids(links: &[Link]) -> Vec<(i64, usize, usize)> {
        links.iter().map(|l| (l.id, l.depth, l.waiting)).collect()
    }

    #[test]
    fn the_tree_starts_with_whoever_holds_up_the_most() {
        let sessions = [
            session(1, &[]),
            session(2, &[1]),
            session(3, &[2]),
            session(8, &[]),
            session(9, &[8]),
            session(5, &[]),
        ];
        assert_eq!(
            ids(&chains(&sessions)),
            [(1, 0, 2), (2, 1, 1), (3, 2, 0), (8, 0, 1), (9, 1, 0)]
        );
        assert!(chains(&[session(1, &[])]).is_empty());
    }

    #[test]
    fn rings_and_unlisted_blockers_are_shown() {
        let ring = chains(&[session(1, &[2]), session(2, &[1])]);
        assert_eq!(ids(&ring), [(1, 0, 1), (2, 1, 1)]);
        assert!(ring.iter().all(|link| link.cycle));
        // A prepared transaction blocks as session 0, which nobody lists.
        assert_eq!(ids(&chains(&[session(4, &[0])])), [(0, 0, 1), (4, 1, 0)]);
    }

    #[test]
    fn a_session_is_only_ended_while_it_is_the_same_one() {
        let seen = session(7, &[]);
        let waiting = session(8, &[7]);
        assert_eq!(check(&[seen.clone(), waiting], &seen, true), None);
        assert_eq!(
            check(std::slice::from_ref(&seen), &seen, true),
            Some(Outcome::NoLongerBlocking)
        );
        assert_eq!(check(std::slice::from_ref(&seen), &seen, false), None);
        assert_eq!(check(&[], &seen, true), Some(Outcome::AlreadyGone));
        let mut stranger = seen.clone();
        stranger.token = Some("other".into());
        assert_eq!(check(&[stranger], &seen, true), Some(Outcome::Replaced));
        // An identity nobody can see proves nothing.
        let mut unknown = seen;
        unknown.token = None;
        assert_eq!(
            check(std::slice::from_ref(&unknown), &unknown, false),
            Some(Outcome::Replaced)
        );
    }

    #[test]
    fn a_token_cannot_break_out_of_the_statement() {
        let mut hostile = session(7, &[]);
        hostile.token = Some("x'; DROP TABLE t; --".into());
        assert_eq!(end_session_sql(Engine::Oracle, &hostile), None);
        let sql = end_session_sql(Engine::Postgres, &hostile).unwrap();
        assert!(sql.ends_with("= 'x''; DROP TABLE t; --'"));
        hostile.token = None;
        assert_eq!(end_session_sql(Engine::MySql, &hostile), None);
    }

    #[test]
    fn oracle_sessions_are_named_with_their_instance() {
        let mut seen = session(57, &[]);
        seen.token = Some("4711@2".into());
        assert_eq!(
            end_session_sql(Engine::Oracle, &seen).unwrap(),
            "ALTER SYSTEM KILL SESSION '57,4711,@2' IMMEDIATE"
        );
        // Without the instance the statement could end a stranger.
        seen.token = Some("4711".into());
        assert_eq!(end_session_sql(Engine::Oracle, &seen), None);
        assert_eq!(session_label(57), "57");
        assert_eq!(session_label(-2_000_057), "57@2");
    }

    #[test]
    fn a_script_for_later_checks_who_has_the_number() {
        let mut seen = session(7, &[]);
        seen.token = Some("app@10.0.0.1:5000\nKILL 8".into());
        let script = review_script(Engine::MySql, &seen).unwrap();
        assert!(script.contains("WHERE ID = 7 AND CONCAT(USER, '@', HOST) = 'app@"));
        assert!(script.ends_with("\n-- KILL 7;\n"));
        let sql = end_session_sql(Engine::Postgres, &seen);
        assert_eq!(review_script(Engine::Postgres, &seen), sql);
    }

    #[test]
    fn a_session_with_two_blockers_is_listed_once() {
        let columns = ["session_id", "token", "blocked_by"];
        let sessions = parse(&table(&columns, &[&["9", "t9", "7"], &["9", "t9", "8"]]));
        assert_eq!(sessions, [session(9, &[7, 8])]);
    }

    #[test]
    fn session_reads_are_reads() {
        for (engine, db) in [
            (Engine::Postgres, DatabaseType::Postgres),
            (Engine::SqlServer, DatabaseType::SqlServer),
            (Engine::MySql, DatabaseType::MySql),
            (Engine::MariaDb, DatabaseType::MariaDb),
            (Engine::Oracle, DatabaseType::Oracle),
        ] {
            let sql = sessions_sql(engine).unwrap();
            let verdict = sqlly_intel::query::safety::classify_select_only_for(db, &sql);
            assert!(verdict.select_only, "{db:?}: {:?}", verdict.reason);
        }
        let sql = oracle_sessions(Some(2));
        let verdict =
            sqlly_intel::query::safety::classify_select_only_for(DatabaseType::Oracle, &sql);
        assert!(verdict.select_only, "{:?}", verdict.reason);
    }

    /// Answers each statement with the next table and remembers what it was
    /// asked.
    struct Server {
        answers: Mutex<Vec<ToolTable>>,
        asked: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl QueryExecutor for Server {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            sql: &str,
            _: usize,
        ) -> StudioResult<QueryHandle> {
            self.asked.lock().unwrap().push(sql.to_string());
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                return Err(sqlly_core::StudioError::Connection("gone".into()));
            }
            let answer = answers.remove(0);
            let (tx, events) = tokio::sync::mpsc::channel(4);
            tx.try_send(QueryEvent::ResultSet {
                index: 0,
                columns: answer.columns,
            })
            .unwrap();
            tx.try_send(QueryEvent::Rows {
                index: 0,
                rows: answer.rows,
            })
            .unwrap();
            tx.try_send(QueryEvent::Completed { elapsed_ms: 0 })
                .unwrap();
            Ok(QueryHandle {
                task_id: "t".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_reused_number_is_never_killed() {
        let columns = ["session_id", "token", "blocked_by"];
        let server = Arc::new(Server {
            answers: Mutex::new(vec![table(
                &columns,
                &[&["7", "new login", ""], &["8", "t8", "7"]],
            )]),
            asked: Mutex::new(Vec::new()),
        });
        let target = Target {
            executor: server.clone(),
            profile: profile(DatabaseType::MySql),
            engine: Engine::MySql,
            mask: crate::tool_read::ErrorMask::new(
                Default::default(),
                &profile(DatabaseType::MySql),
            ),
        };
        let outcome = end_session(
            &target,
            &session(7, &[]),
            true,
            false,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(outcome.result, Ok(Outcome::Replaced));
        assert_eq!(outcome.unrecorded, None, "nothing was sent");
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(!asked[0].contains("KILL"));
    }

    fn server(engine: Engine, db: DatabaseType, answers: Vec<ToolTable>) -> (Arc<Server>, Target) {
        let server = Arc::new(Server {
            answers: Mutex::new(answers),
            asked: Mutex::new(Vec::new()),
        });
        let target = Target {
            executor: server.clone(),
            profile: profile(db),
            engine,
            mask: crate::tool_read::ErrorMask::new(Default::default(), &profile(db)),
        };
        (server, target)
    }

    #[tokio::test]
    async fn a_check_that_lands_on_another_instance_asks_the_right_one() {
        let columns = ["session_id", "token", "blocked_by"];
        let (server, target) = server(
            Engine::Oracle,
            DatabaseType::Oracle,
            vec![
                table(&columns, &[&["57", "4711@1", ""]]),
                table(&columns, &[&["57", "9@2", ""]]),
            ],
        );
        let mut wanted = session(57, &[]);
        wanted.token = Some("4711@2".into());
        let cancel = CancellationToken::new();
        let outcome = end_session(&target, &wanted, false, false, &cancel).await;
        assert_eq!(outcome.result, Ok(Outcome::Replaced));
        let asked = server.asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].contains("s.inst_id = 2"));
    }

    #[tokio::test]
    async fn a_session_told_to_end_is_not_reported_as_an_error() {
        let columns = ["session_id", "token", "blocked_by"];
        let (server, target) = server(
            Engine::MySql,
            DatabaseType::MySql,
            vec![table(&columns, &[&["7", "t7", ""]]), table(&[], &[])],
        );
        let cancel = CancellationToken::new();
        let outcome = end_session(&target, &session(7, &[]), false, false, &cancel).await;
        assert_eq!(outcome.result, Ok(Outcome::Ending));
        assert_eq!(server.asked.lock().unwrap()[1], "KILL 7");
    }

    #[tokio::test]
    async fn a_session_ended_without_a_record_says_so() {
        let columns = ["session_id", "token", "blocked_by"];
        let locked = |_: AuditEntry| Err(AuditError::Busy);
        let cancel = CancellationToken::new();
        let still_there = || table(&columns, &[&["7", "t7", ""]]);

        // The session is told to end; then the connection is lost.
        let (asked, target) = server(
            Engine::MySql,
            DatabaseType::MySql,
            vec![still_there(), table(&[], &[])],
        );
        let report = end_and_record(&target, &session(7, &[]), false, &cancel, locked).await;
        assert_eq!(report.result, Ok(Outcome::Ending));
        assert_eq!(report.unrecorded, Some(AuditError::Busy.to_string()));
        assert_eq!(asked.asked.lock().unwrap()[1], "KILL 7");

        // The answer to the statement itself is lost: it may have worked.
        let (_, target) = server(Engine::MySql, DatabaseType::MySql, vec![still_there()]);
        let report = end_and_record(&target, &session(7, &[]), false, &cancel, locked).await;
        assert!(report.result.is_err());
        assert!(report.unrecorded.is_some());
        assert!(report.unsure, "the list could not be read again");

        // Nothing was sent, so there is nothing to record.
        let (_, target) = server(
            Engine::MySql,
            DatabaseType::MySql,
            vec![table(&columns, &[&["8", "t8", ""]])],
        );
        let report = end_and_record(&target, &session(7, &[]), false, &cancel, locked).await;
        assert_eq!(report.result, Ok(Outcome::AlreadyGone));
        assert_eq!(report.unrecorded, None);
    }
}
