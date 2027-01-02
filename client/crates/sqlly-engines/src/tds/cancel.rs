//! Stopping a running statement on SQL Server.
//!
//! SQLLY does not use the TDS Attention signal (yet); instead it ends the
//! session with `KILL <number>` from a side connection. The server gives the
//! number of a closed session to the next one that logs in, so two things
//! must never happen: that the session closes while a KILL is on its way, and
//! that the KILL arrives when the session already does something else. The
//! [`Gate`] a client shares with its cancel handle sees to both.
//!
//! The KILL itself is part of a batch that compares the server, the number
//! and the login time first. Where they cannot be compared nothing is killed:
//! our connection is closed, and the server may go on with the statement
//! until it notices. A pooler in between that hands our session to somebody
//! else while it runs does not show in any of them.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sqlly_core::{ConnectionProfile, StudioError, StudioResult};

use super::client::{ColdStart, TdsClient, Wire, connect_to};
use crate::ssh::DialPoint;

/// How long the side connection may take to log in. After that no KILL is
/// sent at all.
const LOGIN_LIMIT: Duration = Duration::from_secs(10);

/// How long the KILL may take to be answered.
const KILL_LIMIT: Duration = Duration::from_secs(5);

/// What stays the same for a session as long as it lives, and differs from
/// the next session with the same number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionId {
    pub spid: i16,
    pub server: String,
    pub login_time: String,
}

/// Whether a session can be killed, found out right after its login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Killable {
    Yes(SessionId),
    /// The login lacks the permission.
    NotAllowed,
    /// The server did not tell enough about the session.
    Unknown,
}

impl Killable {
    /// A permission the server cannot tell about is left to the KILL itself.
    pub fn read(
        spid: Option<i16>,
        server: Option<&str>,
        login_time: Option<&str>,
        allowed: Option<i32>,
    ) -> Self {
        if allowed == Some(0) {
            return Self::NotAllowed;
        }
        match (spid, server, login_time) {
            (Some(spid), Some(server), Some(login_time)) => Self::Yes(SessionId {
                spid,
                server: server.to_string(),
                login_time: login_time.to_string(),
            }),
            _ => Self::Unknown,
        }
    }
}

/// `@@SERVERNAME` is NULL on a server that was never given its name.
macro_rules! server_name {
    () => {
        "COALESCE(CONVERT(nvarchar(256), @@SERVERNAME), \
         CONVERT(nvarchar(256), SERVERPROPERTY('ServerName')))"
    };
}

/// Whether IMPLICIT_TRANSACTIONS is on, the session's number, the server's
/// name, and whether the login may kill. Reads no table or view, so it begins
/// no transaction. KILL has a permission of its own on Azure SQL Database (5)
/// and the SQL database in Fabric (12). What Synapse (6) and the serverless
/// pool or Fabric warehouse (11) want is not asked: there it is tried.
pub(super) const IDENTITY_SQL: &str = concat!(
    "SELECT @@OPTIONS & 2, @@SPID, ",
    server_name!(),
    ", CASE WHEN CONVERT(int, SERVERPROPERTY('EngineEdition')) IN (5, 12) \
     THEN HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'KILL DATABASE CONNECTION') \
     WHEN CONVERT(int, SERVERPROPERTY('EngineEdition')) IN (6, 11) THEN NULL \
     ELSE HAS_PERMS_BY_NAME(NULL, NULL, 'ALTER ANY CONNECTION') END"
);

/// Tells the session from the next one with the same number. Every session
/// sees itself in the view.
pub(super) const LOGIN_TIME_SQL: &str = "SELECT CONVERT(varchar(23), login_time, 126) \
     FROM sys.dm_exec_sessions WHERE session_id = @@SPID";

enum Stage<T> {
    /// The statement of this handle may still be running.
    Armed,
    /// It is over, or its connection is gone: too late to cancel.
    Over,
    /// A KILL is on its way. Holds the connection once its owner is done.
    Killing(Option<T>),
    /// The KILL has been answered or given up.
    Killed,
}

/// Who came first, the end of the statement or its cancel.
pub(super) struct Gate<T>(Mutex<Stage<T>>);

impl<T> Gate<T> {
    pub fn armed() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Stage::Armed)))
    }

    fn stage(&self) -> MutexGuard<'_, Stage<T>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Before a KILL. `None` when the statement was over first.
    fn fire(self: &Arc<Self>) -> Option<Killing<T>> {
        let mut stage = self.stage();
        if !matches!(*stage, Stage::Armed) {
            return None;
        }
        *stage = Stage::Killing(None);
        Some(Killing(self.clone()))
    }

    /// The statement is over. `false` when a KILL was sent for it: the
    /// connection must not be used again.
    pub fn end(&self) -> bool {
        let mut stage = self.stage();
        if matches!(*stage, Stage::Armed) {
            *stage = Stage::Over;
        }
        matches!(*stage, Stage::Over)
    }

    /// The owner is done with the connection. While a KILL is on its way it
    /// stays open here; otherwise the caller gets it back to close it.
    pub fn retire(&self, connection: T) -> Option<T> {
        let mut stage = self.stage();
        match &mut *stage {
            Stage::Killing(kept) => {
                *kept = Some(connection);
                None
            }
            Stage::Armed => {
                *stage = Stage::Over;
                Some(connection)
            }
            Stage::Over | Stage::Killed => Some(connection),
        }
    }
}

/// While this lives, the connection of the session to be killed stays open.
struct Killing<T>(Arc<Gate<T>>);

impl<T> Drop for Killing<T> {
    fn drop(&mut self) {
        let before = std::mem::replace(&mut *self.0.stage(), Stage::Killed);
        // Closes the connection, outside the lock.
        drop(before);
    }
}

/// Cancels the statement running on a [`TdsClient`]. Taken while the client is
/// idle, and good for one statement.
///
/// `KILL` ends the whole session, not just the batch, which matches SQLLY's
/// contract: a client whose stream was abandoned mid-run is discarded anyway.
/// It requires the ALTER ANY CONNECTION permission (sysadmin/processadmin);
/// without it only the connection is closed.
pub struct TdsCancelHandle {
    pub(super) profile: ConnectionProfile,
    /// The same number is somebody else's session on another server.
    pub(super) dial: DialPoint,
    pub(super) session: Killable,
    pub(super) gate: Arc<Gate<Wire>>,
}

/// A cancel the statement did not get ahead of. The connection of the session
/// stays open until [`TdsKill::send`] is over or this is dropped.
pub struct TdsKill {
    handle: TdsCancelHandle,
    killing: Killing<Wire>,
}

impl TdsCancelHandle {
    /// Decides at once whether there is still something to cancel. Call it
    /// before anything drops the client.
    pub fn fire(self) -> Option<TdsKill> {
        let killing = self.gate.fire()?;
        Some(TdsKill {
            handle: self,
            killing,
        })
    }

    async fn kill(&self) -> StudioResult<()> {
        let session = match &self.session {
            Killable::Yes(session) => session,
            Killable::NotAllowed => return Err(not_sent("the login may not end sessions")),
            Killable::Unknown => {
                return Err(not_sent("the server did not say which session this is"));
            }
        };
        // The password may be kept in a secret manager, so it is read like for
        // any other connection.
        let dial = self.dial.clone();
        let login = sqlly_core::external_secret::open(&self.profile, move |ready| {
            let dial = dial.clone();
            Box::pin(async move { connect_to(&dial, ready, ColdStart::GiveUp).await })
        });
        let mut side = tokio::time::timeout(LOGIN_LIMIT, login)
            .await
            .map_err(|_| gave_up("log in"))??;
        tokio::time::timeout(KILL_LIMIT, kill_over(&mut side, session))
            .await
            .map_err(|_| gave_up("answer"))?
    }
}

async fn kill_over(side: &mut TdsClient, session: &SessionId) -> StudioResult<()> {
    let answer = side
        .query(
            kill_sql(session.spid),
            &[&session.server, &session.login_time],
        )
        .await
        .map_err(failed)?;
    let rows = answer.into_first_result().await.map_err(failed)?;
    match rows.first() {
        None => Ok(()),
        // Any answer at all means that the KILL was not reached.
        Some(_) => Err(not_sent("this session was not found on the server")),
    }
}

impl TdsKill {
    /// Ask the server to end the session. An error means that the statement
    /// may still be running there, until the server notices that the
    /// connection is closed.
    pub async fn send(self) -> StudioResult<()> {
        let Self { handle, killing } = self;
        // The side connection is closed when this is over, also when time ran
        // out; only then the session's own.
        let sent = handle.kill().await;
        drop(killing);
        sent
    }
}

/// KILL takes no parameter, so the number is part of the text; everything
/// that came from the server is a parameter. The comparison only ever sets
/// the variable, so neither a NULL nor an error in it gets to the KILL.
/// Reading the view must not begin a transaction: KILL is refused inside one.
fn kill_sql(spid: i16) -> String {
    format!(
        "SET XACT_ABORT ON; SET IMPLICIT_TRANSACTIONS OFF; DECLARE @ours bit = 0; \
         SELECT @ours = 1 FROM sys.dm_exec_sessions WHERE session_id = {spid} \
         AND {name} = @P1 \
         AND CONVERT(varchar(23), login_time, 126) = @P2; \
         IF @ours = 1 KILL {spid} ELSE SELECT 'not found'",
        name = server_name!()
    )
}

fn not_sent(reason: &str) -> StudioError {
    StudioError::QueryExecution(format!("cancel request not sent: {reason}"))
}

fn failed(error: tiberius::error::Error) -> StudioError {
    StudioError::QueryExecution(format!("cancel request failed: {error}"))
}

fn gave_up(what: &str) -> StudioError {
    StudioError::QueryExecution(format!(
        "cancel request given up: the server did not {what} in time"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Says when it is closed.
    struct Connection(Arc<AtomicBool>);

    impl Drop for Connection {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn connection() -> (Connection, Arc<AtomicBool>) {
        let closed = Arc::new(AtomicBool::new(false));
        (Connection(closed.clone()), closed)
    }

    #[test]
    fn a_connection_stays_open_while_a_kill_is_on_its_way() {
        let gate = Gate::armed();
        let (ours, closed) = connection();
        let killing = gate.fire().expect("the statement is running");
        assert!(gate.retire(ours).is_none());
        assert!(!closed.load(Ordering::SeqCst), "its number would be free");
        drop(killing);
        assert!(closed.load(Ordering::SeqCst));
    }

    #[test]
    fn a_statement_that_ended_first_is_not_killed() {
        let gate = Gate::<Connection>::armed();
        assert!(gate.end(), "back to the pool");
        assert!(gate.fire().is_none());
        // Closed without a word to anybody.
        let gate = Gate::armed();
        let (ours, closed) = connection();
        drop(gate.retire(ours));
        assert!(closed.load(Ordering::SeqCst));
        assert!(gate.fire().is_none());
    }

    #[test]
    fn a_connection_with_a_kill_is_never_used_again() {
        let gate = Gate::<Connection>::armed();
        let killing = gate.fire().expect("the statement is running");
        assert!(!gate.end(), "on its way");
        assert!(gate.fire().is_none(), "one is enough");
        drop(killing);
        assert!(!gate.end(), "answered");
        let (ours, closed) = connection();
        drop(gate.retire(ours));
        assert!(closed.load(Ordering::SeqCst), "nobody waits for it now");
    }

    /// The KILL number is ours, what the server told is a parameter.
    #[test]
    fn a_kill_goes_out_only_behind_the_comparison() {
        let sql = kill_sql(57);
        assert_eq!(sql.matches("KILL").count(), 1, "{sql}");
        let (condition, kill) = sql.split_once("IF @ours = 1 KILL").unwrap();
        for part in [
            "session_id = 57",
            "SERVERPROPERTY('ServerName'))) = @P1",
            "login_time, 126) = @P2",
        ] {
            assert!(condition.contains(part), "{sql}");
        }
        assert_eq!(kill, " 57 ELSE SELECT 'not found'");
    }

    #[test]
    fn only_a_session_the_server_told_all_about_is_killed() {
        let (spid, server, login) = (Some(57), Some("db1"), Some("2026-01-02T03:04:05.677"));
        for allowed in [Some(1), None] {
            let whole = Killable::read(spid, server, login, allowed);
            assert!(matches!(whole, Killable::Yes(_)), "{whole:?}");
            for part in [
                Killable::read(None, server, login, allowed),
                Killable::read(spid, None, login, allowed),
                Killable::read(spid, server, None, allowed),
            ] {
                assert_eq!(part, Killable::Unknown);
            }
        }
        assert_eq!(
            Killable::read(spid, server, login, Some(0)),
            Killable::NotAllowed
        );
    }

    /// Nobody waits for a login that could not kill anyway.
    #[tokio::test]
    async fn without_the_permission_or_the_session_nobody_is_asked() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        for session in [Killable::NotAllowed, Killable::Unknown] {
            let mut before = profile();
            before.port = port;
            let dial = crate::ssh::TunnelManager::global()
                .dial(&before)
                .await
                .unwrap();
            let handle = TdsCancelHandle {
                session,
                ..handle_to(port, dial)
            };
            let gate = handle.gate.clone();
            let kill = handle.fire().expect("still running");
            assert!(kill.send().await.is_err());
            assert!(!gate.end(), "and the connection is not used again");
        }
        let asked = tokio::time::timeout(Duration::from_millis(200), listener.accept());
        assert!(asked.await.is_err());
    }

    /// A cancel opens a second connection, and that one needs the password too.
    #[tokio::test]
    async fn a_cancel_reads_a_password_kept_in_a_secret_manager() {
        let (port, seen) = crate::test_secret::silent_server().await;
        let mut profile = crate::test_secret::profile("tds-cancel");
        profile.port = port;
        profile.timeout_seconds = 5;
        let dial = crate::ssh::TunnelManager::global()
            .dial(&profile)
            .await
            .unwrap();
        let handle = TdsCancelHandle {
            profile,
            ..handle_to(port, dial)
        };
        let kill = handle.fire().expect("still running");
        assert!(kill.send().await.is_err(), "nobody answers the login");
        assert_eq!(crate::test_secret::reads("tds-cancel"), 1);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    fn handle_to(port: u16, dial: DialPoint) -> TdsCancelHandle {
        let mut profile = profile();
        profile.port = port;
        TdsCancelHandle {
            profile,
            dial,
            session: Killable::Yes(SessionId {
                spid: 57,
                server: "db1".into(),
                login_time: "2026-01-02T03:04:05.677".into(),
            }),
            gate: Gate::armed(),
        }
    }

    fn profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "127.0.0.1",
            "sa",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "pw".into(),
            },
        );
        profile.timeout_seconds = 1;
        profile
    }

    /// Between the start and the cancel the connection was edited: KILL goes
    /// to the server the session is on, or nowhere. That server does not
    /// answer the login here, so the time limit ends it.
    #[tokio::test]
    async fn a_cancel_goes_to_the_server_the_session_is_on() {
        use std::sync::atomic::AtomicUsize;
        let listen = async || {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(AtomicUsize::new(0));
            let counter = seen.clone();
            tokio::spawn(async move {
                let mut open = Vec::new();
                while let Ok((stream, _)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    open.push(stream);
                }
            });
            (port, seen)
        };
        let (old_port, old) = listen().await;
        let (new_port, new) = listen().await;
        let mut before = profile();
        before.port = old_port;
        let dial = crate::ssh::TunnelManager::global()
            .dial(&before)
            .await
            .unwrap();
        let handle = handle_to(new_port, dial);
        let gate = handle.gate.clone();
        let kill = handle.fire().expect("still running");
        assert!(!gate.end(), "decided before anything is sent");
        assert!(kill.send().await.is_err(), "nobody answers the login");
        assert!(matches!(*gate.stage(), Stage::Killed));
        assert_eq!(old.load(Ordering::SeqCst), 1);
        assert_eq!(new.load(Ordering::SeqCst), 0);
    }
}
