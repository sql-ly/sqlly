//! Pinned database clients for per-tab manual commit mode.
//!
//! Separate from [`crate::tds_pool::WarmPool`]: open transactions must never be
//! reaped by the idle TTL, and a busy slot must refuse a second concurrent run.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sqlly_core::{ConnectionKind, DisplayMessage, StudioError, StudioResult};

use super::{RunFailure, TransactionEnd};

/// Engine client pinned to a tab for the life of a manual transaction, or to
/// a script for the length of its run.
#[allow(clippy::large_enum_variant)]
pub(crate) enum PinnedClient {
    Tds(sqlly_engines::tds::TdsClient),
    Pg(sqlly_engines::pg::PgClient),
    MySql(sqlly_engines::mysql::MySqlClient),
    /// The rest are pinned for script runs only.
    Sqlite(sqlly_engines::sqlite::SqliteClient),
    DuckDb(sqlly_engines::duckdb::DuckDbClient),
    Oracle(sqlly_engines::oracle::OracleClient),
    ClickHouse(sqlly_engines::clickhouse::ClickHouseClient),
    LibSql(sqlly_engines::libsql::LibSqlStream),
    Redshift(sqlly_engines::redshift::RedshiftClient),
}

/// What the host sees about a pinned session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualTxState {
    /// BEGIN was issued and the client is idle in the slot.
    Open { statements: u32 },
    /// A statement is executing on the pinned client right now.
    Busy { statements: u32 },
    /// The client was lost (transport failure / cancel); the server rolled back.
    Lost,
}

/// What a successful COMMIT or ROLLBACK of a tab found on the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionEnded {
    /// The transaction with every change the tab counted.
    Whole,
    /// A transaction, but a failed run may have ended an earlier one.
    InDoubt,
    /// None was open: a statement of the user's had ended it.
    NothingOpen,
    /// It was lost before, and may have been saved.
    Unknown,
}

struct Slot {
    client: Option<PinnedClient>,
    statements: u32,
    lost: bool,
    /// Lost because SQLly itself closed it, see [`Held::let_go`].
    let_go: bool,
    /// A script's session: a `USE` moves it to another database instead of
    /// ending it, as in `sqlcmd`.
    follows_use: bool,
    /// Whether changes may have been saved if the session is lost now: only
    /// a run of plain reads and row changes cannot commit anything itself.
    unsure: bool,
    /// No transaction is open at the moment; the next statement begins one.
    /// Only on MySQL, where the session runs with `autocommit = 0`.
    nothing_open: bool,
    /// How often a run ended the transaction and a new one began.
    renewals: u32,
    /// See [`ManualTxNotes::doubts`].
    doubts: u32,
    /// Such a doubt is about the changes counted now.
    in_doubt: bool,
    /// See [`ManualTxNotes::uncounted`].
    uncounted: bool,
    /// MySQL: autocommit was on before, and is again in the pool.
    restore_autocommit: bool,
    single: Option<SingleTransaction>,
    /// Pool key the client goes back under. Kept from when it was opened: the
    /// tunnel may have been edited since, and this session is on the old one.
    home: Option<String>,
    /// Tells this slot from a later one under the same key.
    generation: u64,
    /// See [`Held::ride_out_cancel`].
    rides_out_cancel: bool,
    aborted: bool,
}

static GENERATIONS: AtomicU64 = AtomicU64::new(0);

/// A pinned client while something runs on it. Dropped without
/// [`Held::keep`], for whatever reason (the task was aborted, a timeout, an
/// early return), its transaction counts as lost: the connection closes with
/// it, and the server rolls back.
pub(crate) struct Held {
    sessions: PinnedSessions,
    key: String,
    generation: u64,
    client: Option<PinnedClient>,
    /// A script's session, not a tab's manual transaction.
    pub script: bool,
    /// The statement before this one left it able to roll back only.
    pub aborted: bool,
    pub nothing_open: bool,
    pub in_doubt: bool,
    /// Commits and rollbacks the server had reported when this run started.
    ends: (u64, u64),
}

/// The transactions of a tab get a lane of their own: tabs of two windows can
/// have the same id, and a statement meant for a transaction that is no
/// longer there must not find the tab's ordinary connection.
const TRANSACTION_LANE: &str = "transaction:";

/// A new session name for one transaction of the tab `tab_id`.
pub fn transaction_session(tab_id: &str) -> String {
    format!("{TRANSACTION_LANE}{}:{tab_id}", uuid::Uuid::new_v4())
}

fn is_transaction_session(session: &str) -> bool {
    session.starts_with(TRANSACTION_LANE)
}

/// The tab's ordinary lane: its connection becomes the transaction's, with
/// its temporary tables and settings, and goes back there.
pub(crate) fn home_lane(session: &str) -> &str {
    session
        .strip_prefix(TRANSACTION_LANE)
        .and_then(|rest| rest.split_once(':'))
        .map_or(session, |(_, tab)| tab)
}

/// More about a tab's transaction than its [`ManualTxState`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManualTxNotes {
    /// How often a run ended the transaction and a new one began.
    pub renewals: u32,
    /// How often a failed run may have committed the changes before it.
    pub doubts: u32,
    /// It is lost, and its changes may have been saved all the same.
    pub maybe_saved: bool,
    /// One of its runs failed or was cancelled. What that one changed is part
    /// of the transaction, but nobody can say how much it was.
    pub uncounted: bool,
}

impl Held {
    pub fn client(&mut self) -> &mut PinnedClient {
        self.client.as_mut().expect("held until it is given up")
    }

    /// The statement is over and the session still good.
    pub fn keep(mut self) {
        let client = self.client.take();
        self.sessions.settle(&self.key, self.generation, client);
    }

    /// Closes the session: a cancel was sent for a statement that ended by
    /// itself, and could hit the next one.
    pub fn let_go(self) {
        self.sessions
            .with_slot(&self.key, self.generation, |slot| slot.let_go = true);
    }

    /// Before any of the `keep`s: the run failed or was cancelled.
    pub fn count_unknown(&self) {
        self.sessions
            .with_slot(&self.key, self.generation, |slot| slot.uncounted = true);
    }

    /// Like [`Held::keep`], for a session on which a new transaction was
    /// begun since.
    pub fn keep_begun_anew(self, statements: u32) {
        let (sessions, key, generation) =
            (self.sessions.clone(), self.key.clone(), self.generation);
        self.keep();
        sessions.with_slot(&key, generation, |slot| {
            slot.statements = statements;
            slot.renewals = slot.renewals.saturating_add(1);
            slot.in_doubt = false;
            // Only a run in the new transaction itself can count for it.
            slot.uncounted &= statements > 0;
        });
    }

    /// The transaction can only be rolled back. `in_doubt` as in
    /// [`Held::keep_in_doubt`].
    pub fn keep_aborted(self, in_doubt: bool) {
        let (sessions, key, generation) =
            (self.sessions.clone(), self.key.clone(), self.generation);
        self.keep();
        sessions.with_slot(&key, generation, |slot| {
            slot.aborted = true;
            if in_doubt {
                slot.doubts = slot.doubts.saturating_add(1);
                slot.in_doubt = true;
            }
        });
    }

    /// Like [`Held::keep`], when no transaction is open on the session.
    pub fn keep_with_nothing_open(self) {
        self.keep_after_end(false);
    }

    /// After a run that ended the transaction; the next statement begins one.
    /// `told` is whether the user has to hear of it.
    pub fn keep_after_end(self, told: bool) {
        let (sessions, key, generation) =
            (self.sessions.clone(), self.key.clone(), self.generation);
        if told {
            self.keep_begun_anew(0);
        } else {
            self.put_back();
        }
        sessions.with_slot(&key, generation, |slot| slot.nothing_open = true);
    }

    /// After a failed run that holds a statement which may have committed.
    pub fn keep_in_doubt(self) {
        let (sessions, key, generation) =
            (self.sessions.clone(), self.key.clone(), self.generation);
        self.keep();
        sessions.with_slot(&key, generation, |slot| {
            slot.doubts = slot.doubts.saturating_add(1);
            slot.in_doubt = true;
        });
    }

    /// Puts the client back as if nothing had run.
    pub fn put_back(self) {
        let (sessions, key, generation) =
            (self.sessions.clone(), self.key.clone(), self.generation);
        self.keep();
        sessions.with_slot(&key, generation, |slot| {
            slot.statements = slot.statements.saturating_sub(1);
        });
    }

    /// What is known about the changes if the session is lost from now on.
    pub fn may_save(&mut self, unsure: bool) {
        self.ends = self.reported_ends();
        self.sessions
            .with_slot(&self.key, self.generation, |slot| slot.unsure = unsure);
    }

    /// SQL Server reports every commit, also one inside a procedure.
    pub fn committed_meanwhile(&mut self) -> bool {
        self.reported_ends().0 != self.ends.0
    }

    /// The same for rollbacks. One to a savepoint is none.
    pub fn rolled_back_meanwhile(&mut self) -> bool {
        self.reported_ends().1 != self.ends.1
    }

    fn reported_ends(&mut self) -> (u64, u64) {
        match self.client() {
            PinnedClient::Tds(client) => (
                client.transactions_committed(),
                client.transactions_rolled_back(),
            ),
            _ => (0, 0),
        }
    }

    /// A cancel ends only the statement: whoever cancels must not drop the
    /// run but let it end by itself.
    pub fn ride_out_cancel(&self) {
        self.sessions.with_slot(&self.key, self.generation, |slot| {
            slot.rides_out_cancel = true;
        });
    }

    /// Takes the client for good and forgets the slot.
    pub fn close(mut self) -> PinnedClient {
        let client = self.client.take().expect("held until it is given up");
        self.sessions.remove_generation(&self.key, self.generation);
        client
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if self.client.take().is_some() {
            self.sessions.settle(&self.key, self.generation, None);
        }
    }
}

/// The transaction SQLLY began for a whole script.
#[derive(Debug, Clone, Default)]
pub(crate) struct SingleTransaction {
    /// The server's id for it, where it has one, to tell it from another
    /// transaction the script began after ending this one.
    pub id: Option<String>,
}

/// Pinned sessions keyed by `WarmPool::pinned_key(lane, profile)`. Separate
/// from the warm pools on purpose: the reaper must never drop an open
/// user transaction, and a busy slot must refuse a second concurrent run.
#[derive(Clone, Default)]
pub(crate) struct PinnedSessions {
    inner: Arc<Mutex<HashMap<String, Slot>>>,
}

/// For a transaction that ended in a run that may have committed it.
pub(crate) fn transaction_unsure() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.transaction_unsure",
        "This tab's transaction has already ended, and SQLLY can't tell whether its changes were saved. Nothing more was run or committed. Check the data before you repeat them.",
    ))
}

/// Begun by hand in auto commit, on MySQL.
pub(crate) fn transaction_already_open() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.transaction_already_open",
        "This tab already has a transaction open that was begun in auto commit (A). Nothing was run. Switch the tab to auto commit (A), then commit or roll back there first.",
    ))
}

pub(crate) fn begin_not_carried_out() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.begin_not_carried_out",
        "The server did not start a transaction, so nothing was run. The tab's connection was closed, and settings such as SHOWPLAN are gone with it. If you run the statement again, it is really carried out.",
    ))
}

/// The server answered the COMMIT, but the transaction is still open.
pub(crate) fn commit_not_carried_out() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.commit_not_carried_out",
        "The server did not carry out the commit, and the transaction is still open. If SHOWPLAN, NOEXEC or PARSEONLY is on in this tab, switch it off first.",
    ))
}

pub(crate) fn statement_running() -> StudioError {
    StudioError::InvalidInput(super::run_failure::STATEMENT_RUNNING.to_string())
}

pub(crate) fn transaction_lost() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.transaction_lost",
        "This tab's transaction is gone, and its uncommitted changes with it. The statement was not run.",
    ))
}

/// The answer to Commit when the server has no transaction open: a statement
/// ended it, or an error did.
pub(crate) fn no_open_transaction() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.commit_no_transaction",
        "There was no open transaction to commit: a statement or an error had already ended it.",
    ))
}

/// The connection broke before the server had answered the COMMIT.
pub(crate) fn commit_unknown(error: &StudioError) -> StudioError {
    let detail = error.to_string();
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(
            "services.query.errors.commit_unknown",
            format!("The connection was lost during the commit, so it is not known whether the changes were saved. Check the data before you run them again. {detail}"),
        )
        .with_arg("detail", detail),
    )
}

/// The answer to a COMMIT of row edits that failed with `error`. Only a refusal
/// by the database itself proves that nothing was saved.
pub(crate) fn commit_failed(error: StudioError, engine: ConnectionKind) -> StudioError {
    if RunFailure::of(&error, engine) == RunFailure::Answered
        || oracle_rolled_back(&error, engine)
        || libsql_not_reached(&error, engine)
    {
        error
    } else if sqlly_engines::driver::is_connection_lost(&error) {
        commit_unknown(&error)
    } else {
        crate::row_editing::save_unsure(&error)
    }
}

/// The COMMIT was never sent.
fn libsql_not_reached(error: &StudioError, engine: ConnectionKind) -> bool {
    engine == ConnectionKind::HranaHttp
        && matches!(error, StudioError::Connection(text) if text.starts_with("cannot reach "))
}

/// `ORA-02091: transaction rolled back`, as after a deferred constraint.
fn oracle_rolled_back(error: &StudioError, engine: ConnectionKind) -> bool {
    engine == ConnectionKind::OracleNet
        && matches!(error, StudioError::QueryExecution(text) if text.contains("ORA-02091"))
}

/// The answer to Commit when there is nothing left to commit.
pub(crate) fn nothing_committed() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.commit_transaction_lost",
        "Nothing was committed: this tab's transaction is gone, and its uncommitted changes with it.",
    ))
}

/// Like [`rolled_back_instead`], after a run that had its own COMMIT too.
pub(crate) fn rest_rolled_back() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.commit_rest_rolled_back",
        "A statement failed, so the server could only roll back what was still open. If a COMMIT ran before that, earlier changes may already be saved. Check the data before you repeat them.",
    ))
}

pub(crate) fn rolled_back_instead() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.query.errors.commit_rolled_back",
        "Nothing was committed: a statement of this transaction failed, so the server could only roll it back.",
    ))
}

pub(crate) fn begin_sql(kind: ConnectionKind) -> &'static str {
    match kind {
        ConnectionKind::PostgresWire => "BEGIN",
        ConnectionKind::MySqlWire => "START TRANSACTION",
        ConnectionKind::Tds => "SET XACT_ABORT OFF; BEGIN TRANSACTION",
        _ => "BEGIN",
    }
}

pub(crate) fn end_sql(kind: ConnectionKind, end: TransactionEnd) -> &'static str {
    match (kind, end) {
        (ConnectionKind::Tds, TransactionEnd::Commit) => "IF @@TRANCOUNT > 0 COMMIT TRANSACTION",
        (ConnectionKind::Tds, TransactionEnd::Rollback) => {
            "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION"
        }
        (_, TransactionEnd::Commit) => "COMMIT",
        (_, TransactionEnd::Rollback) => "ROLLBACK",
    }
}

impl PinnedSessions {
    pub fn take(&self, key: &str) -> StudioResult<Option<Held>> {
        let mut inner = self.inner.lock().expect("pinned sessions poisoned");
        let Some(slot) = inner.get_mut(key) else {
            return Ok(None);
        };
        if slot.lost {
            return Ok(None);
        }
        if slot.client.is_none() {
            return Err(statement_running());
        }
        slot.rides_out_cancel = false;
        Ok(Some(Held {
            sessions: self.clone(),
            key: key.to_string(),
            generation: slot.generation,
            client: slot.client.take(),
            script: slot.follows_use,
            aborted: slot.aborted,
            nothing_open: slot.nothing_open,
            in_doubt: slot.in_doubt,
            ends: (0, 0),
        }))
    }

    /// Puts the client back, or marks the transaction lost when there is
    /// none. A slot opened since then under the same key is left alone.
    fn settle(&self, key: &str, generation: u64, client: Option<PinnedClient>) {
        self.with_slot(key, generation, |slot| {
            slot.rides_out_cancel = false;
            slot.aborted = false;
            slot.lost = client.is_none();
            slot.nothing_open = false;
            if client.is_some() {
                slot.statements = slot.statements.saturating_add(1);
            }
            slot.client = client;
        });
    }

    fn with_slot(&self, key: &str, generation: u64, change: impl FnOnce(&mut Slot)) {
        let mut inner = self.inner.lock().expect("pinned sessions poisoned");
        if let Some(slot) = inner
            .get_mut(key)
            .filter(|slot| slot.generation == generation)
        {
            change(slot);
        }
    }

    fn remove_generation(&self, key: &str, generation: u64) {
        let mut inner = self.inner.lock().expect("pinned sessions poisoned");
        if inner
            .get(key)
            .is_some_and(|slot| slot.generation == generation)
        {
            inner.remove(key);
        }
    }

    /// Whether the run that holds `key` ends by itself after a cancel.
    pub fn rides_out_cancel(&self, key: &str) -> bool {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .get(key)
            .is_some_and(|slot| slot.rides_out_cancel)
    }

    /// Refuses a statement for a transaction that is gone. On another
    /// connection it would be committed at once.
    pub fn refuse_lost(&self, key: &str) -> StudioResult<()> {
        match self.state(key) {
            Some(ManualTxState::Lost) if self.notes(key).maybe_saved => Err(transaction_unsure()),
            Some(ManualTxState::Lost) => Err(transaction_lost()),
            None if is_transaction_session(key) => Err(transaction_unsure()),
            _ => Ok(()),
        }
    }

    /// The answer to Commit when the session is no longer there.
    pub fn nothing_to_commit(&self, key: &str) -> StudioError {
        if self.notes(key).maybe_saved {
            transaction_unsure()
        } else {
            nothing_committed()
        }
    }

    pub fn notes(&self, key: &str) -> ManualTxNotes {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .get(key)
            .map(|slot| ManualTxNotes {
                renewals: slot.renewals,
                doubts: slot.doubts,
                maybe_saved: slot.lost && slot.unsure,
                uncounted: slot.uncounted,
            })
            .unwrap_or_default()
    }

    /// A run tells that it is over a moment before its session is back.
    pub async fn wait_until_idle(&self, key: &str) {
        for _ in 0..500 {
            if !matches!(self.state(key), Some(ManualTxState::Busy { .. })) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    pub fn restores_autocommit(&self, key: &str) -> bool {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .get(key)
            .is_some_and(|slot| slot.restore_autocommit)
    }

    pub fn restore_autocommit(&self, key: &str) {
        let mut inner = self.inner.lock().expect("pinned sessions poisoned");
        if let Some(slot) = inner.get_mut(key) {
            slot.restore_autocommit = true;
        }
    }

    pub fn close(&self, key: &str) {
        let _ = self.remove(key);
    }

    fn remove(&self, key: &str) -> Option<Slot> {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .remove(key)
    }

    pub fn open(&self, key: String, client: PinnedClient, home: String) {
        self.insert(key, client, false, None, Some(home));
    }

    /// The pool key the client at `key` was opened for.
    pub fn home(&self, key: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .get(key)
            .and_then(|slot| slot.home.clone())
    }

    /// Pins a script's connection: it keeps its transactions, temporary
    /// tables and `USE` between batches.
    pub fn open_script(
        &self,
        key: String,
        client: PinnedClient,
        single: Option<SingleTransaction>,
    ) {
        self.insert(key, client, true, single, None);
    }

    /// The single transaction the script at `key` was opened with.
    pub fn single(&self, key: &str) -> Option<SingleTransaction> {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .get(key)
            .and_then(|slot| slot.single.clone())
    }

    fn insert(
        &self,
        key: String,
        client: PinnedClient,
        follows_use: bool,
        single: Option<SingleTransaction>,
        home: Option<String>,
    ) {
        self.inner.lock().expect("pinned sessions poisoned").insert(
            key,
            Slot {
                client: Some(client),
                statements: 0,
                lost: false,
                let_go: false,
                follows_use,
                unsure: false,
                nothing_open: false,
                renewals: 0,
                doubts: 0,
                in_doubt: false,
                uncounted: false,
                restore_autocommit: false,
                single,
                home,
                generation: GENERATIONS.fetch_add(1, Ordering::Relaxed),
                rides_out_cancel: false,
                aborted: false,
            },
        );
    }

    pub fn follows_use(&self, key: &str) -> bool {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .get(key)
            .is_some_and(|slot| slot.follows_use)
    }

    pub fn was_let_go(&self, key: &str) -> bool {
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .get(key)
            .is_some_and(|slot| slot.lost && slot.let_go)
    }

    pub fn state(&self, key: &str) -> Option<ManualTxState> {
        let inner = self.inner.lock().expect("pinned sessions poisoned");
        let slot = inner.get(key)?;
        if slot.lost {
            return Some(ManualTxState::Lost);
        }
        if slot.client.is_some() {
            Some(ManualTxState::Open {
                statements: slot.statements,
            })
        } else {
            Some(ManualTxState::Busy {
                statements: slot.statements,
            })
        }
    }

    pub fn keys_for_identity(&self, identity: &str) -> Vec<String> {
        let suffix = format!("\u{1f}{identity}");
        self.inner
            .lock()
            .expect("pinned sessions poisoned")
            .keys()
            .filter(|k| k.ends_with(&suffix) || **k == identity)
            .cloned()
            .collect()
    }

    /// Ends every session of `identity` and returns the idle clients (for
    /// best-effort rollback on profile eviction). The slots stay, as lost: a
    /// tab that does not know yet must not run its next statement elsewhere.
    pub(crate) fn drain_identity_clients(&self, identity: &str) -> Vec<PinnedClient> {
        let keys = self.keys_for_identity(identity);
        let mut inner = self.inner.lock().expect("pinned sessions poisoned");
        keys.iter()
            .filter_map(|key| {
                let slot = inner.get_mut(key)?;
                slot.lost = true;
                // A statement still running must not bring it back.
                slot.generation = GENERATIONS.fetch_add(1, Ordering::Relaxed);
                slot.client.take()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(lane: &str, identity: &str) -> String {
        format!("{lane}\u{1f}{identity}")
    }

    fn busy(statements: u32) -> Slot {
        Slot {
            client: None,
            statements,
            lost: false,
            let_go: false,
            follows_use: false,
            unsure: false,
            nothing_open: false,
            renewals: 0,
            doubts: 0,
            in_doubt: false,
            uncounted: false,
            restore_autocommit: false,
            single: None,
            home: None,
            generation: GENERATIONS.fetch_add(1, Ordering::Relaxed),
            rides_out_cancel: false,
            aborted: false,
        }
    }

    #[tokio::test]
    async fn a_session_we_closed_ourselves_is_told_from_a_lost_one() {
        for let_go in [true, false] {
            let pinned = PinnedSessions::default();
            pinned.open_script("k".into(), client().await, None);
            let held = pinned.take("k").unwrap().expect("open");
            assert!(!pinned.was_let_go("k"), "still running");
            if let_go {
                held.let_go();
            } else {
                drop(held);
            }
            assert_eq!(pinned.state("k"), Some(ManualTxState::Lost));
            assert_eq!(pinned.was_let_go("k"), let_go);
        }
    }

    async fn client() -> PinnedClient {
        let mut profile = sqlly_core::ConnectionProfile::sql_login(
            "t",
            ":memory:",
            "",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        PinnedClient::Sqlite(
            sqlly_engines::sqlite::open_client(&profile)
                .await
                .expect("opens"),
        )
    }

    #[tokio::test]
    async fn a_session_nobody_put_back_counts_as_lost() {
        let pinned = PinnedSessions::default();
        pinned.open("k".into(), client().await, "home".into());
        let held = pinned.take("k").unwrap().expect("open");
        assert_eq!(
            pinned.state("k"),
            Some(ManualTxState::Busy { statements: 0 })
        );
        held.keep();
        assert_eq!(
            pinned.state("k"),
            Some(ManualTxState::Open { statements: 1 })
        );
        assert!(pinned.refuse_lost("k").is_ok());

        drop(pinned.take("k").unwrap().expect("open"));
        assert_eq!(pinned.state("k"), Some(ManualTxState::Lost));
        assert!(pinned.refuse_lost("k").is_err());
        assert!(pinned.refuse_lost("another tab").is_ok());
        // Named by the app, unknown here: it must not run anywhere else.
        let unknown = transaction_session("tab");
        assert!(pinned.refuse_lost(&unknown).is_err());
    }

    #[tokio::test]
    async fn a_run_that_ends_late_does_not_touch_the_next_transaction() {
        let pinned = PinnedSessions::default();
        for keeps in [true, false] {
            pinned.open("k".into(), client().await, "old".into());
            let late = pinned.take("k").unwrap().expect("open");
            late.ride_out_cancel();
            assert!(pinned.rides_out_cancel("k"));
            pinned.close("k");
            pinned.open("k".into(), client().await, "new".into());
            late.ride_out_cancel();
            assert!(!pinned.rides_out_cancel("k"));
            if keeps {
                late.keep();
            } else {
                drop(late);
            }
            assert_eq!(
                pinned.state("k"),
                Some(ManualTxState::Open { statements: 0 })
            );
            assert_eq!(pinned.home("k").as_deref(), Some("new"));
        }
    }

    #[test]
    fn take_on_busy_slot_is_an_error() {
        let pinned = PinnedSessions::default();
        let k = key("tab-1", "identity-a");
        pinned.inner.lock().unwrap().insert(k.clone(), busy(1));
        let err = match pinned.take(&k) {
            Err(err) => err.to_string(),
            Ok(_) => panic!("expected busy error"),
        };
        assert!(err.contains("already running"));
    }

    #[test]
    fn put_back_increments_statements_and_reports_open() {
        let pinned = PinnedSessions::default();
        let k = key("tab-1", "identity-a");
        pinned.inner.lock().unwrap().insert(k.clone(), busy(0));
        assert_eq!(
            pinned.state(&k),
            Some(ManualTxState::Busy { statements: 0 })
        );
        {
            let mut inner = pinned.inner.lock().unwrap();
            let slot = inner.get_mut(&k).unwrap();
            slot.statements = slot.statements.saturating_add(1);
        }
        assert_eq!(
            pinned.state(&k),
            Some(ManualTxState::Busy { statements: 1 })
        );
    }

    #[test]
    fn mark_lost_reports_lost_and_take_returns_none() {
        let pinned = PinnedSessions::default();
        let k = key("tab-1", "identity-a");
        pinned.inner.lock().unwrap().insert(k.clone(), busy(2));
        let generation = pinned.inner.lock().unwrap()[&k].generation;
        pinned.settle(&k, generation, None);
        assert_eq!(pinned.state(&k), Some(ManualTxState::Lost));
        assert!(pinned.take(&k).unwrap().is_none());
    }

    #[test]
    fn keys_for_identity_matches_only_that_identity() {
        let pinned = PinnedSessions::default();
        let a1 = key("tab-1", "identity-a");
        let a2 = key("tab-2", "identity-a");
        let b1 = key("tab-1", "identity-b");
        pinned.inner.lock().unwrap().insert(a1.clone(), busy(0));
        pinned.inner.lock().unwrap().insert(a2.clone(), busy(0));
        pinned.inner.lock().unwrap().insert(b1.clone(), busy(0));
        let mut keys = pinned.keys_for_identity("identity-a");
        keys.sort();
        assert_eq!(keys, vec![a1, a2]);
    }

    #[test]
    fn begin_and_end_sql_per_engine() {
        assert_eq!(begin_sql(ConnectionKind::PostgresWire), "BEGIN");
        assert_eq!(begin_sql(ConnectionKind::MySqlWire), "START TRANSACTION");
        assert!(
            begin_sql(ConnectionKind::Tds).starts_with("SET XACT_ABORT OFF"),
            "TDS begin must disable XACT_ABORT for manual mode"
        );
        assert_eq!(
            end_sql(ConnectionKind::Tds, TransactionEnd::Commit),
            "IF @@TRANCOUNT > 0 COMMIT TRANSACTION"
        );
        assert_eq!(
            end_sql(ConnectionKind::PostgresWire, TransactionEnd::Rollback),
            "ROLLBACK"
        );
    }
}
