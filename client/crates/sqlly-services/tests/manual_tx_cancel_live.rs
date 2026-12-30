//! Cancelling a statement inside a tab's manual transaction, against real
//! servers. MySQL and MariaDB keep the transaction; SQL Server and PostgreSQL
//! lose it, and nothing may then run outside it.
//!
//! Opt-in through `SQLLY_MYSQL_SERVER` / `_PORT` / `_USER` / `_PASSWORD`
//! (`SQLLY_MYSQL_ENGINE=mariadb` for MariaDB), `SQLLY_PG_…` and
//! `SQLLY_SQL_…`. Uses one table, `cancel_live_rows`, and drops it again.

#![cfg(not(target_arch = "wasm32"))]

use std::time::Duration;

use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::DefaultQueryExecutor;
use sqlly_services::query::{
    ManualTxState, QueryEvent, QueryExecutor, ScriptTransactionState, TransactionEnd,
    TransactionEnded,
};

const TABLE: &str = "cancel_live_rows";

fn server(db: DatabaseType) -> Option<ConnectionProfile> {
    let (prefix, port, home) = match db {
        DatabaseType::MySql => ("MYSQL", 3306, "mysql"),
        DatabaseType::Postgres => ("PG", 5432, "postgres"),
        DatabaseType::SqlServer => ("SQL", 1433, "master"),
        _ => unreachable!("not used here"),
    };
    let var = |name: &str| std::env::var(format!("SQLLY_{prefix}_{name}")).ok();
    let (Some(host), Some(user)) = (var("SERVER"), var("USER")) else {
        eprintln!("skipping {db:?}: SQLLY_{prefix}_SERVER / _USER not set");
        return None;
    };
    let mut profile = ConnectionProfile::sql_login(
        "cancel-live",
        host,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: format!("SQLLY_{prefix}_PASSWORD"),
        },
    );
    profile.port = var("PORT").and_then(|p| p.parse().ok()).unwrap_or(port);
    profile.database = Some(var("DATABASE").unwrap_or_else(|| home.into()));
    profile.database_type = match var("ENGINE") {
        Some(engine) if engine.eq_ignore_ascii_case("mariadb") => DatabaseType::MariaDb,
        _ => db,
    };
    profile.encrypt = db == DatabaseType::SqlServer;
    profile.trust_server_certificate = true;
    Some(profile)
}

struct Tab {
    /// As the app names it; back in auto mode the tab is on lane "tab".
    session: String,
    queries: DefaultQueryExecutor,
    profile: ConnectionProfile,
}

async fn answer(
    queries: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    session: Option<&str>,
    sql: &str,
) -> Result<Vec<String>, String> {
    let mut events = queries
        .execute_in_session(profile, session, sql, 64)
        .await
        .expect("starts")
        .events;
    let (mut out, mut failed) = (Vec::new(), None);
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::Rows { rows, .. } => {
                out.extend(rows.iter().map(|row| format!("{row:?}")));
            }
            QueryEvent::Error { message } => failed = Some(message),
            QueryEvent::Cancelled => failed = Some("cancelled".into()),
            _ => {}
        }
    }
    failed.map_or(Ok(out), Err)
}

impl Tab {
    fn state(&self) -> Option<ManualTxState> {
        self.queries
            .manual_transaction_state(&self.profile, &self.session)
    }

    /// Runs in the tab's transaction. The error, or the rows as text.
    async fn run(&self, sql: &str) -> Result<Vec<String>, String> {
        self.run_as(Some(&self.session), sql).await
    }

    async fn run_as(&self, session: Option<&str>, sql: &str) -> Result<Vec<String>, String> {
        answer(&self.queries, &self.profile, session, sql).await
    }

    /// Starts `sql`, cancels it after `delay` and waits until the session is
    /// settled one way or the other.
    async fn cancel(&self, sql: &str, delay: Duration) -> ManualTxState {
        let mut running = self
            .queries
            .execute_in_session(&self.profile, Some(&self.session), sql, 1)
            .await
            .expect("starts");
        tokio::time::sleep(delay).await;
        self.queries
            .cancel(&running.task_id)
            .await
            .expect("cancels");
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while running.events.recv().await.is_some() {}
        });
        ended.await.expect("the tab hears of the cancel at once");
        for _ in 0..1200 {
            match self.state() {
                Some(ManualTxState::Busy { .. }) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Some(settled) => return settled,
                None => panic!("the transaction was forgotten"),
            }
        }
        panic!("the session is stuck: {:?}", self.state());
    }

    async fn begin(&self) {
        self.queries
            .begin_manual_transaction(&self.profile, &self.session)
            .await
            .expect("begins");
    }

    async fn end(&self, end: TransactionEnd) -> Result<TransactionEnded, String> {
        self.queries
            .end_manual_transaction(&self.profile, &self.session, end)
            .await
            .map_err(|error| error.to_string())
    }

    async fn saved(&self) -> usize {
        // SQL Server: without waiting for the rows an open transaction has
        // locked, which are not saved.
        let skip = if self.profile.database_type == DatabaseType::SqlServer {
            " WITH (READPAST)"
        } else {
            ""
        };
        self.run_as(None, &format!("SELECT id FROM {TABLE}{skip}"))
            .await
            .expect("reads")
            .len()
    }
}

async fn tab(db: DatabaseType) -> Option<Tab> {
    let tab = Tab {
        session: sqlly_services::query::transaction_session("tab"),
        queries: DefaultQueryExecutor::new(),
        profile: server(db)?,
    };
    let _ = tab.run_as(None, &format!("DROP TABLE {TABLE}")).await;
    tab.run_as(
        None,
        &format!("CREATE TABLE {TABLE} (id INT NOT NULL PRIMARY KEY)"),
    )
    .await
    .expect("creates the table");
    Some(tab)
}

fn insert(id: u32) -> String {
    format!("INSERT INTO {TABLE} (id) VALUES ({id})")
}

const HALF_A_SECOND: Duration = Duration::from_millis(500);

#[tokio::test(flavor = "multi_thread")]
async fn mysql_keeps_the_transaction_after_a_cancel() {
    let Some(tab) = tab(DatabaseType::MySql).await else {
        return;
    };
    tab.begin().await;
    tab.run(&insert(1)).await.expect("inserts");
    let state = tab.cancel("SELECT SLEEP(30)", HALF_A_SECOND).await;
    assert_eq!(state, ManualTxState::Open { statements: 2 });
    assert_eq!(tab.saved().await, 0, "nothing is committed yet");

    // What follows the cancelled statement in the same batch does not run.
    // Not SLEEP: MySQL ends that without an error and goes on with the batch.
    let slow = "SELECT COUNT(*) FROM information_schema.COLUMNS a, \
                information_schema.COLUMNS b, information_schema.COLUMNS c";
    let batch = format!("{}; {slow}; {}", insert(2), insert(3));
    let state = tab.cancel(&batch, HALF_A_SECOND).await;
    assert!(matches!(state, ManualTxState::Open { .. }), "{state:?}");
    tokio::time::sleep(HALF_A_SECOND).await;
    let rows = tab
        .run(&format!("SELECT id FROM {TABLE}"))
        .await
        .expect("reads");
    assert_eq!(rows.len(), 2, "{rows:?}");

    // A cancelled write is undone as a whole, the earlier ones stay.
    let slow = format!("INSERT INTO {TABLE} (id) SELECT id + 10 + SLEEP(5) FROM {TABLE}");
    let state = tab.cancel(&slow, HALF_A_SECOND).await;
    assert!(matches!(state, ManualTxState::Open { .. }), "{state:?}");
    tab.end(TransactionEnd::Commit).await.expect("commits");
    assert_eq!(tab.saved().await, 2);

    // Cancelled while its rows are still coming, with nobody reading them.
    tab.begin().await;
    tab.run(&insert(4)).await.expect("inserts");
    let many = "SELECT a.* FROM information_schema.COLUMNS a, information_schema.COLUMNS b";
    let state = tab.cancel(many, HALF_A_SECOND).await;
    eprintln!("cancelled while reading rows: {state:?}");
    if state != ManualTxState::Lost {
        tab.end(TransactionEnd::Commit).await.expect("commits");
        assert_eq!(tab.saved().await, 3);
    }

    // A cancel around the moment the statement ends hits it or nothing.
    tab.begin().await;
    for turn in 0..60u64 {
        let state = tab
            .cancel("SELECT SLEEP(0.03)", Duration::from_millis(20 + turn / 3))
            .await;
        assert!(
            matches!(state, ManualTxState::Open { .. }),
            "{turn}: {state:?}"
        );
        let next = tab.run("SELECT SLEEP(0.002)").await;
        assert!(
            next.as_ref().is_ok_and(|rows| rows.len() == 1),
            "{turn}: {next:?}"
        );
    }
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");
    let _ = tab.run_as(None, &format!("DROP TABLE {TABLE}")).await;
}

/// `statement` ends the transaction by itself, as a success. What follows must
/// be in a transaction again, and Commit must reach it.
async fn begins_anew_after(tab: &Tab, statement: &str, saved_by_it: usize) {
    let before = tab.saved().await;
    tab.begin().await;
    tab.run(&insert(101)).await.expect("inserts");
    tab.run(statement).await.expect(statement);
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 0 }));
    tab.run(&insert(102)).await.expect("inserts");
    assert_eq!(tab.saved().await, before + saved_by_it, "after {statement}");
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");
    assert_eq!(tab.saved().await, before + saved_by_it, "after {statement}");
    let undo = format!("DELETE FROM {TABLE} WHERE id > 100");
    tab.run_as(None, &undo).await.expect("cleans up");
}

/// The server ends the session (`kill` makes the statement for it from the
/// session's id). Nothing may be committed, then or later.
async fn says_so_when_the_server_hangs_up(tab: &Tab, own_id: &str, kill: impl Fn(&str) -> String) {
    let before = tab.saved().await;
    for commit_first in [true, false] {
        tab.begin().await;
        tab.run(&insert(201)).await.expect("inserts");
        let id = tab.run(own_id).await.expect("reads its id").remove(0);
        let id: String = id.chars().filter(char::is_ascii_digit).collect();
        // `I64(…)` in the row's text holds the type's own digits.
        let id = id.strip_prefix("64").unwrap_or(&id);
        tab.run_as(None, &kill(id)).await.expect("ends the session");
        tokio::time::sleep(HALF_A_SECOND).await;
        if !commit_first {
            tab.run(&insert(202))
                .await
                .expect_err("the connection is gone");
            tab.run(&insert(203)).await.expect_err("not on another one");
        }
        let commit = tab.end(TransactionEnd::Commit).await;
        let commit = commit.expect_err("nothing to commit");
        assert!(commit.contains("Nothing was committed"), "{commit}");
        assert_eq!(tab.saved().await, before);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_schema_changes_and_own_commits_do_not_leave_autocommit_behind() {
    let Some(tab) = tab(DatabaseType::MySql).await else {
        return;
    };
    begins_anew_after(&tab, "COMMIT", 1).await;
    begins_anew_after(&tab, "ROLLBACK", 0).await;
    let ddl = format!("ALTER TABLE {TABLE} ADD COLUMN extra INT NULL");
    begins_anew_after(&tab, &ddl, 1).await;
    counts_as_in_auto_mode(
        &tab,
        &["SELECT ROW_COUNT()", "SHOW WARNINGS", "SELECT FOUND_ROWS()"],
    )
    .await;

    // What follows the schema change in the same run is not committed.
    let before = tab.saved().await;
    tab.begin().await;
    let run = format!(
        "ALTER TABLE {TABLE} ADD COLUMN more INT NULL; {}",
        insert(501)
    );
    tab.run(&run).await.expect("runs");
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 1 }));
    assert_eq!(tab.saved().await, before);
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");
    assert_eq!(tab.saved().await, before);

    // A temporary table commits nothing, and a COMMIT that was not reached
    // neither.
    tab.begin().await;
    tab.run(&insert(504)).await.expect("inserts");
    let temporary = format!("CREATE TEMPORARY TABLE {TABLE}_tmp (id INT)");
    tab.run(&temporary).await.expect("creates");
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 2 }));
    tab.run("SELECT no_such_column; COMMIT")
        .await
        .expect_err("fails");
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 3 }));
    let notes = tab
        .queries
        .manual_transaction_notes(&tab.profile, &tab.session);
    assert_eq!((notes.renewals, notes.doubts), (0, 1));
    let ended = tab.end(TransactionEnd::Rollback).await;
    assert_eq!(ended, Ok(TransactionEnded::InDoubt));
    assert_eq!(tab.saved().await, before);

    // After a schema change nothing is open, and Commit has nothing to do.
    tab.begin().await;
    let comment = format!("ALTER TABLE {TABLE} COMMENT = 'x'");
    tab.run(&comment).await.expect("alters");
    // Not SHOW TABLES: reading the dictionary begins a transaction on MySQL 8.
    tab.run("DO 0").await.expect("does nothing");
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 0 }));
    let state = tab.cancel("SELECT SLEEP(30)", HALF_A_SECOND).await;
    assert!(matches!(state, ManualTxState::Open { .. }), "{state:?}");
    let ended = tab.end(TransactionEnd::Commit).await;
    assert_eq!(ended, Ok(TransactionEnded::NothingOpen));

    // The user's own ROLLBACK discards the insert; Commit must not count it.
    tab.begin().await;
    tab.run(&insert(505)).await.expect("inserts");
    tab.run("ROLLBACK").await.expect("rolls back");
    let ended = tab.end(TransactionEnd::Commit).await;
    assert_eq!(ended, Ok(TransactionEnded::NothingOpen));
    assert_eq!(tab.saved().await, before);

    // A schema change saves what was before it, also when an error follows.
    tab.begin().await;
    tab.run(&insert(502)).await.expect("inserts");
    let run = format!("ALTER TABLE {TABLE} DROP COLUMN more; SELECT no_such_column");
    tab.run(&run).await.expect_err("fails");
    assert_eq!(tab.state(), Some(ManualTxState::Lost));
    let refused = tab.run(&insert(503)).await.expect_err("held back");
    assert!(refused.contains("can't tell whether"), "{refused}");
    let commit = tab.end(TransactionEnd::Commit).await;
    let commit = commit.expect_err("nothing to commit");
    assert!(commit.contains("can't tell whether"), "{commit}");
    assert_eq!(tab.saved().await, before + 1);

    // The pooled connection commits by itself again.
    tab.begin().await;
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");
    let auto = tab.run_as(Some("tab"), "SELECT @@autocommit").await;
    assert!(
        auto.as_ref().is_ok_and(|rows| rows[0].contains('1')),
        "{auto:?}"
    );
    says_so_when_the_server_hangs_up(&tab, "SELECT CONNECTION_ID()", |id| format!("KILL {id}"))
        .await;
    let _ = tab.run_as(None, &format!("DROP TABLE {TABLE}")).await;
}

/// What a run tells about the one before it is the same as in auto mode: the
/// checks in between must not be seen.
async fn counts_as_in_auto_mode(tab: &Tab, questions: &[&str]) {
    for id in [401, 402, 403] {
        tab.run_as(None, &insert(id)).await.expect("inserts");
    }
    let update = format!("UPDATE {TABLE} SET id = id + 10 WHERE id > 400");
    let warns = format!("DROP TABLE IF EXISTS {TABLE}_none");
    for question in questions {
        for before in [update.as_str(), warns.as_str(), "SELECT no_such_column"] {
            let mut answers = Vec::new();
            for manual in [false, true] {
                if manual {
                    tab.begin().await;
                }
                let lane = if manual { &tab.session } else { "auto" };
                let _ = tab.run_as(Some(lane), before).await;
                answers.push(tab.run_as(Some(lane), question).await);
                if manual {
                    let _ = tab.end(TransactionEnd::Rollback).await;
                }
            }
            eprintln!("{before} / {question}: {answers:?}");
            // PostgreSQL refuses everything after an error, and ROW_COUNT()
            // after one is known to be 0 instead of -1.
            if before == "SELECT no_such_column" {
                continue;
            }
            assert_eq!(answers[0], answers[1], "{before} / {question}");
        }
    }
    let undo = format!("DELETE FROM {TABLE} WHERE id > 400");
    tab.run_as(None, &undo).await.expect("cleans up");
}

/// A COMMIT can wait for long, as with a standby that does not answer. Here a
/// deferred trigger waits for a lock, which holds up nobody else's COMMIT.
async fn waits_for_a_commit_and_knows_when_it_is_cut_off(tab: &Tab) {
    let undo = format!("DROP FUNCTION IF EXISTS {TABLE}_wait() CASCADE");
    tab.run_as(None, &undo).await.expect("cleans up");
    let wait = format!(
        "CREATE FUNCTION {TABLE}_wait() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_advisory_xact_lock(471147); RETURN NULL; END $$"
    );
    tab.run_as(None, &wait).await.expect("creates");
    let trigger = format!(
        "CREATE CONSTRAINT TRIGGER {TABLE}_wait AFTER INSERT ON {TABLE} \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION {TABLE}_wait()"
    );
    tab.run_as(None, &trigger).await.expect("creates");
    let holder = sqlly_services::query::transaction_session("holder");
    let before = tab.saved().await;
    for cut_off in [false, true] {
        let begun = tab.queries.begin_manual_transaction(&tab.profile, &holder);
        begun.await.expect("begins");
        let lock = "SELECT 1 FROM pg_advisory_xact_lock(471147)";
        tab.run_as(Some(&holder), lock).await.expect("locks");
        tab.begin().await;
        tab.run(&insert(701)).await.expect("inserts");
        let id = tab.run("SELECT pg_backend_pid()::text").await;
        let id: String = id.expect("reads its id")[0]
            .chars()
            .filter(char::is_ascii_digit)
            .collect();

        let mut commit = std::pin::pin!(tab.end(TransactionEnd::Commit));
        // Longer than a ROLLBACK is waited for.
        let limit = Duration::from_secs(if cut_off { 1 } else { 12 });
        let early = tokio::time::timeout(limit, commit.as_mut()).await;
        assert!(early.is_err(), "{early:?}");
        let let_go = async || {
            let end = TransactionEnd::Rollback;
            let released = tab
                .queries
                .end_manual_transaction(&tab.profile, &holder, end);
            released.await.expect("lets go of the lock");
        };
        if cut_off {
            let kill = format!("SELECT pg_terminate_backend({id})");
            tab.run_as(None, &kill).await.expect("ends the session");
            let told = commit.await.expect_err("nobody knows");
            assert!(told.contains("not known whether"), "{told}");
            let_go().await;
            assert_eq!(tab.saved().await, before);
        } else {
            let_go().await;
            assert_eq!(commit.await, Ok(TransactionEnded::Whole));
            assert_eq!(tab.saved().await, before + 1);
            let undo = format!("DELETE FROM {TABLE} WHERE id = 701");
            tab.run_as(None, &undo).await.expect("cleans up");
        }
    }
    tab.run_as(None, &undo).await.expect("cleans up");
}

async fn loses_it(tab: Tab, sleep: &str) {
    tab.begin().await;
    tab.run(&insert(1)).await.expect("inserts");
    assert_eq!(tab.cancel(sleep, HALF_A_SECOND).await, ManualTxState::Lost);
    let refused = tab
        .run(&insert(2))
        .await
        .expect_err("not outside the transaction");
    assert!(refused.contains("was not run"), "{refused}");
    let commit = tab
        .end(TransactionEnd::Commit)
        .await
        .expect_err("nothing to commit");
    assert!(commit.contains("Nothing was committed"), "{commit}");
    assert_eq!(tab.saved().await, 0);

    tab.begin().await;
    tab.run(&insert(3)).await.expect("inserts");
    tab.end(TransactionEnd::Commit).await.expect("commits");
    assert_eq!(tab.saved().await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_server_loses_the_transaction_and_says_so() {
    let Some(tab) = tab(DatabaseType::SqlServer).await else {
        return;
    };
    begins_anew_after(&tab, "COMMIT", 1).await;
    begins_anew_after(&tab, "ROLLBACK", 0).await;
    says_so_when_the_server_hangs_up(&tab, "SELECT CAST(@@SPID AS bigint)", |id| {
        format!("KILL {id}")
    })
    .await;

    counts_as_in_auto_mode(&tab, &["SELECT @@ROWCOUNT", "SELECT @@ERROR"]).await;

    // Batches after one that ended the transaction are not run.
    tab.begin().await;
    let script = format!(
        "{}\nGO\nROLLBACK\nGO\n{}\nGO\n{}",
        insert(601),
        insert(602),
        insert(603)
    );
    let stopped = tab.run(&script).await.expect_err("stops");
    assert!(stopped.contains("were not run"), "{stopped}");
    let _ = tab.end(TransactionEnd::Rollback).await;
    assert_eq!(tab.saved().await, 0);

    // A run that ends the transaction and begins one itself: what was before
    // it no longer counts, also when a procedure does it.
    let again = format!("ROLLBACK; BEGIN TRANSACTION; {}", insert(611));
    let hidden = format!("EXEC sp_executesql N'{again}'");
    for (run, saved) in [
        (again.clone(), 0),
        (hidden, 0),
        (again.replace("ROLLBACK", "COMMIT"), 2),
    ] {
        tab.begin().await;
        tab.run(&insert(612)).await.expect("inserts");
        tab.run(&insert(613)).await.expect("inserts");
        tab.run(&run).await.expect("begins anew");
        assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 1 }));
        tab.end(TransactionEnd::Rollback).await.expect("rolls back");
        assert_eq!(tab.saved().await, saved, "{run}");
    }
    let undo = format!("DELETE FROM {TABLE}");
    tab.run_as(None, &undo).await.expect("cleans up");

    // Back to a savepoint is not the end.
    tab.begin().await;
    tab.run(&insert(614)).await.expect("inserts");
    let partly = format!("SAVE TRAN s; {}; ROLLBACK TRAN s", insert(615));
    tab.run(&partly).await.expect("rolls back partly");
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 2 }));
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");

    // The counters of Include Statistics still run after a typed COMMIT.
    tab.begin().await;
    let counters = sqlly_intel::query::safety::session_counters_sql();
    let run = format!("{counters}\nGO\nCOMMIT\nGO\n{counters}");
    let rows = tab.run(&run).await.expect("commits");
    assert_eq!(rows.len(), 12, "{rows:?}");
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");

    // An error that does not end the transaction counts like any run.
    tab.begin().await;
    tab.run(&insert(621)).await.expect("inserts");
    tab.run(&insert(621)).await.expect_err("a duplicate key");
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 2 }));
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");

    // A procedure that rolls back and begins again discards what was before.
    let procedure = format!(
        "CREATE OR ALTER PROCEDURE {TABLE}_undo AS BEGIN {}; ROLLBACK; BEGIN TRANSACTION; {}; END",
        insert(631),
        insert(632)
    );
    tab.run_as(None, &procedure).await.expect("creates");
    tab.begin().await;
    tab.run(&insert(633)).await.expect("inserts");
    tab.run(&format!("EXEC {TABLE}_undo")).await.expect("runs");
    assert_eq!(tab.state(), Some(ManualTxState::Open { statements: 1 }));
    tab.end(TransactionEnd::Commit).await.expect("commits");
    assert_eq!(tab.saved().await, 1, "only what the procedure added last");
    for undo in [
        format!("DELETE FROM {TABLE}"),
        format!("DROP PROCEDURE {TABLE}_undo"),
    ] {
        tab.run_as(None, &undo).await.expect("cleans up");
    }

    // Under SHOWPLAN a COMMIT is only compiled.
    tab.begin().await;
    tab.run(&insert(604)).await.expect("inserts");
    tab.run("SET SHOWPLAN_XML ON").await.expect("sets");
    let commit = tab.end(TransactionEnd::Commit).await;
    let commit = commit.expect_err("not carried out");
    assert!(commit.contains("still open"), "{commit}");
    assert!(matches!(tab.state(), Some(ManualTxState::Open { .. })));
    // Longer than a warm connection goes unprobed: the way out must still
    // lead to the same transaction.
    tokio::time::sleep(Duration::from_secs(35)).await;
    tab.run("SET SHOWPLAN_XML OFF").await.expect("sets");
    tab.end(TransactionEnd::Commit).await.expect("commits");
    assert_eq!(tab.saved().await, 1);
    let undo = format!("DELETE FROM {TABLE}");
    tab.run_as(None, &undo).await.expect("cleans up");

    // With a BEGIN of the user's own, one COMMIT only counts down.
    tab.begin().await;
    tab.run("BEGIN TRANSACTION").await.expect("nests");
    tab.run(&insert(301)).await.expect("inserts");
    tab.end(TransactionEnd::Commit).await.expect("commits");
    assert_eq!(tab.saved().await, 1);
    let undo = format!("DELETE FROM {TABLE}");
    tab.run_as(None, &undo).await.expect("cleans up");

    // An error under XACT_ABORT ends the transaction on the server.
    tab.begin().await;
    tab.run("SET XACT_ABORT ON").await.expect("sets");
    tab.run(&insert(1)).await.expect("inserts");
    tab.run(&insert(1)).await.expect_err("a duplicate key");
    assert_eq!(tab.state(), Some(ManualTxState::Lost));
    tab.run(&insert(2))
        .await
        .expect_err("not outside the transaction");
    tab.end(TransactionEnd::Commit)
        .await
        .expect_err("nothing to commit");
    assert_eq!(tab.saved().await, 0);

    loses_it(tab, "WAITFOR DELAY '00:00:30'").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_loses_the_transaction_and_says_so() {
    let Some(tab) = tab(DatabaseType::Postgres).await else {
        return;
    };
    begins_anew_after(&tab, "COMMIT", 1).await;
    begins_anew_after(&tab, "ROLLBACK", 0).await;

    // The first COMMIT has saved, whatever happens to the rest of the run.
    let before = tab.saved().await;
    for typed in [false, true] {
        tab.begin().await;
        tab.run(&insert(121)).await.expect("inserts");
        tab.run("COMMIT; BEGIN; SELECT no_such_column")
            .await
            .expect_err("fails");
        let told = if typed {
            tab.run("COMMIT").await.expect_err("rolls back")
        } else {
            let told = tab.end(TransactionEnd::Commit).await;
            told.expect_err("rolls back")
        };
        assert!(told.contains("may already be saved"), "{told}");
        assert_eq!(tab.saved().await, before + 1);
        if typed {
            tab.end(TransactionEnd::Rollback).await.expect("rolls back");
        }
        let undo = format!("DELETE FROM {TABLE} WHERE id > 100");
        tab.run_as(None, &undo).await.expect("cleans up");
    }
    waits_for_a_commit_and_knows_when_it_is_cut_off(&tab).await;
    says_so_when_the_server_hangs_up(&tab, "SELECT pg_backend_pid()::bigint", |id| {
        format!("SELECT pg_terminate_backend({id})")
    })
    .await;

    // The same when the user types the COMMIT.
    tab.begin().await;
    tab.run(&insert(1)).await.expect("inserts");
    tab.run("SELECT no_such_column").await.expect_err("fails");
    let commit = tab.run("COMMIT").await.expect_err("rolled back");
    assert!(commit.contains("only roll it back"), "{commit}");
    tab.end(TransactionEnd::Rollback).await.expect("rolls back");
    assert_eq!(tab.saved().await, 0);

    // After an error PostgreSQL answers COMMIT with a rollback.
    tab.begin().await;
    tab.run(&insert(1)).await.expect("inserts");
    tab.run("SELECT no_such_column").await.expect_err("fails");
    let commit = tab
        .end(TransactionEnd::Commit)
        .await
        .expect_err("rolled back");
    assert!(commit.contains("only roll it back"), "{commit}");
    assert_eq!(tab.saved().await, 0);
    loses_it(tab, "SELECT pg_sleep(30)").await;
}

/// A KILL names a session by its number, and the server hands the number of a
/// closed session to the next login: whoever logs in right after a cancel
/// must not be ended in its place.
///
/// The server logs every session that a KILL ended. Without enough of them the
/// cancels came before the statement ran, and nothing was shown. The log counts
/// for the whole server, so no other test may run there meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_cancels_end_nobody_else() {
    let Some(profile) = server(DatabaseType::SqlServer) else {
        return;
    };
    // Without the table: the other tests of this file use it meanwhile.
    let tab = Tab {
        session: sqlly_services::query::transaction_session("long"),
        queries: DefaultQueryExecutor::new(),
        profile,
    };
    tab.begin().await;
    // Every round logs in anew, because the cancel before closed the connection.
    let mut logins = Vec::new();
    for _ in 0..3 {
        let started = std::time::Instant::now();
        ask(&tab.profile, "SELECT 1").await;
        logins.push(started.elapsed());
    }
    logins.sort();
    let login = logins[1];
    let killed_before = killed_sessions(&tab.profile).await.len();
    let dials = CountedDials::start(&tab.profile).await;
    let mut newcomer = tab.profile.clone();
    newcomer.id = sqlly_core::ConnectionId::new();
    newcomer.server = "127.0.0.1".into();
    newcomer.port = dials.port;
    newcomer.application_name = NEWCOMER.into();
    let watch = SessionWatch::start(&tab.profile).await;
    let mut others: Vec<(String, Vec<String>)> = Vec::new();
    let mut ended = Vec::new();
    for round in 0..40u32 {
        let mut running = tab
            .queries
            .execute_in_session(&tab.profile, None, "WAITFOR DELAY '00:00:20'", 1)
            .await
            .expect("starts");
        // Half of them while the statement surely runs, half of them at any
        // moment from the login on.
        let steps = round / 2 % 10;
        let pause = match round % 2 {
            0 => login * 2 + Duration::from_millis(5) * steps,
            _ => login * steps / 8,
        };
        tokio::time::sleep(pause).await;
        tab.queries.cancel(&running.task_id).await.expect("cancels");
        while running.events.recv().await.is_some() {}
        let other = sqlly_services::query::transaction_session(&format!("other {round}"));
        // A KILL can also hit it before the login is through.
        let dialed = dials.count();
        let login = tab
            .queries
            .begin_manual_transaction(&newcomer, &other)
            .await;
        // The program logs in again by itself when the first connection ends
        // before it has told its number.
        let dialed = dials.count() - dialed;
        if dialed != 1 {
            ended.push(format!("{other:?} needed {dialed} connections"));
        }
        if let Err(error) = login {
            ended.push(format!("{other:?} at its login: {error}"));
            continue;
        }
        match answer(&tab.queries, &newcomer, Some(&other), WHO_AM_I).await {
            Ok(who) if who.len() == 1 => others.push((other, who)),
            who => ended.push(format!("{other:?} right after its login: {who:?}")),
        }
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    // The same connection as at first, without a look at any clock.
    let mut unharmed = Vec::new();
    for (other, who) in &others {
        let now = answer(&tab.queries, &newcomer, Some(other), WHO_AM_I).await;
        if now.as_ref() == Ok(who) {
            unharmed.push(who[0].clone());
        } else {
            ended.push(format!("{other:?} was {who:?}, afterwards {now:?}"));
        }
    }
    let all = dials.count();
    if all != 40 {
        ended.push(format!("40 newcomers needed {all} connections"));
    }
    let ours = answer(
        &tab.queries,
        &tab.profile,
        Some(&tab.session),
        "SELECT @@TRANCOUNT",
    );
    if let Err(error) = ours.await {
        ended.push(format!("the tab's own transaction: {error}"));
    }
    let own = (&tab.profile, &tab.session);
    let ends = others.iter().map(|(other, _)| (&newcomer, other));
    for (profile, session) in ends.chain([own]) {
        let rollback = TransactionEnd::Rollback;
        let _ = tab
            .queries
            .end_manual_transaction(profile, session, rollback)
            .await;
    }
    let seen = watch.stop().await;
    let kills = killed_sessions(&tab.profile).await.split_off(killed_before);
    let killed = kills.len();
    let (ties, hit): (Vec<_>, Vec<_>) = newcomers_suspected(&kills, &seen)
        .into_iter()
        .partition(|suspect| suspect.lived_on(&unharmed));
    for tie in &ties {
        eprintln!("MEASURED tie in the server's log, connection unharmed: {tie:?}");
    }
    eprintln!(
        "MEASURED: 40 cancels, login and answer {login:?}, {killed} sessions ended by a KILL, \
         {} newcomers kept their connection, {} findings against it, {} in the server's log, {} ties resolved",
        unharmed.len(),
        ended.len(),
        hit.len(),
        ties.len()
    );
    assert!(
        ended.is_empty() && hit.is_empty(),
        "ended by a KILL not meant for them: {ended:#?}, in the server's log: {hit:#?}"
    );
    assert!(
        killed >= 15,
        "NOT EXERCISED: only {killed} of 40 cancels ended a running statement"
    );
}

/// Number, login time and id of the connection a session runs on. The id is
/// never given out again. With MARS there would be more than one row.
const WHO_AM_I: &str = "SELECT CONVERT(varchar(10), s.session_id), \
    CONVERT(varchar(23), s.login_time, 121), CONVERT(varchar(36), c.connection_id) \
    FROM sys.dm_exec_sessions s JOIN sys.dm_exec_connections c ON c.session_id = s.session_id \
    WHERE s.session_id = @@SPID AND c.parent_connection_id IS NULL";

/// Passes connections on to the server and counts them, also those that end
/// before their login is through.
struct CountedDials {
    port: u16,
    count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl CountedDials {
    async fn start(profile: &ConnectionProfile) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.expect("a port");
        let port = listener.local_addr().expect("bound").port();
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let (counted, server) = (count.clone(), (profile.server.clone(), profile.port));
        tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                let server = server.clone();
                tokio::spawn(async move {
                    let mut far = tokio::net::TcpStream::connect(server).await?;
                    near.set_nodelay(true)?;
                    far.set_nodelay(true)?;
                    tokio::io::copy_bidirectional(&mut near, &mut far).await
                });
            }
        });
        Self { port, count }
    }

    fn count(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The application name of the sessions that no KILL is meant for.
const NEWCOMER: &str = "sqlly-cancel-newcomer";

/// Number and time of every session that the server's log says was ended by a
/// KILL, oldest first.
async fn killed_sessions(profile: &ConnectionProfile) -> Vec<(String, String)> {
    let sql = "SET NOCOUNT ON; \
        CREATE TABLE #log (at datetime, by_whom nvarchar(100), line nvarchar(max)); \
        INSERT #log EXEC master.sys.sp_readerrorlog 0, 1, N'was killed by'; \
        SELECT SUBSTRING(line, 12, CHARINDEX(' was killed', line) - 12), \
        CONVERT(varchar(23), at, 121) FROM #log WHERE line LIKE 'Process ID %' ORDER BY at;";
    let rows = ask(profile, sql).await;
    rows.iter()
        .map(|row| (text(&row[0]), text(&row[1])))
        .collect()
}

fn text(value: &sqlly_core::CellValue) -> String {
    match value {
        sqlly_core::CellValue::String(text) => text.trim().to_string(),
        other => panic!("not a text: {other:?}"),
    }
}

/// A session as the server lists it: login time, number, application.
type Seen = (String, String, String);

/// Notes every session of the server while the cancels run, on one connection
/// of its own. A session that is ended during its login cannot tell its number.
struct SessionWatch {
    over: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: tokio::task::JoinHandle<std::collections::BTreeSet<Seen>>,
}

impl SessionWatch {
    async fn start(profile: &ConnectionProfile) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut client = sqlly_engines::tds::open_client(profile)
            .await
            .expect("logs in");
        let over = std::sync::Arc::new(AtomicBool::new(false));
        let told = over.clone();
        let task = tokio::spawn(async move {
            let sql = "SELECT CONVERT(varchar(23), login_time, 121), \
                CONVERT(varchar(10), session_id), ISNULL(program_name, '') \
                FROM sys.dm_exec_sessions WHERE is_user_process = 1";
            let mut seen = std::collections::BTreeSet::new();
            while !told.load(Ordering::Relaxed) {
                let sets = sqlly_engines::tds::query_rows_on_client(&mut client, sql, &[])
                    .await
                    .expect("lists the sessions");
                for row in &sets[0].rows {
                    seen.insert((text(&row[0]), text(&row[1]), text(&row[2])));
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            seen
        });
        Self { over, task }
    }

    async fn stop(self) -> std::collections::BTreeSet<Seen> {
        self.over.store(true, std::sync::atomic::Ordering::Relaxed);
        self.task.await.expect("watched to the end")
    }
}

/// A KILL that may have been for a newcomer.
#[derive(Debug, PartialEq)]
struct Suspect {
    number: String,
    login: String,
    kill: String,
}

impl Suspect {
    /// Whether the session is among those that still had the connection of
    /// their login at the end, as [`WHO_AM_I`] told it.
    fn lived_on(&self, unharmed: &[String]) -> bool {
        unharmed.iter().any(|who| {
            who.contains(&format!("\"{}\"", self.number))
                && who.contains(&format!("\"{}\"", self.login))
        })
    }
}

/// The KILLs whose number belonged to a newcomer at that time: the last login
/// under the number before the KILL was a newcomer's. The log knows only
/// hundredths of a second, so a login right after a KILL is suspected too.
fn newcomers_suspected(
    kills: &[(String, String)],
    seen: &std::collections::BTreeSet<Seen>,
) -> Vec<Suspect> {
    let mut suspected = Vec::new();
    for (number, at) in kills {
        let owner = seen
            .iter()
            .rfind(|(login, session, _)| session == number && login <= at);
        if let Some((login, _, application)) = owner
            && application == NEWCOMER
        {
            suspected.push(Suspect {
                number: number.clone(),
                login: login.clone(),
                kill: at.clone(),
            });
        }
    }
    suspected
}

#[test]
fn a_kill_belongs_to_the_last_login_under_its_number() {
    let seen = |login: &str, number: &str, application: &str| -> Seen {
        (login.into(), number.into(), application.into())
    };
    let sessions = std::collections::BTreeSet::from([
        seen("10:00:01.000", "56", "SQLly"),
        seen("10:00:02.000", "56", NEWCOMER),
        seen("10:00:01.500", "57", NEWCOMER),
    ]);
    let kill = |number: &str, at: &str| (number.to_string(), at.to_string());
    assert!(newcomers_suspected(&[kill("56", "10:00:01.900")], &sessions).is_empty());
    assert!(newcomers_suspected(&[kill("58", "10:00:03.000")], &sessions).is_empty());
    for at in ["10:00:02.010", "10:00:02.000"] {
        let suspected = newcomers_suspected(&[kill("56", at)], &sessions);
        assert_eq!(suspected.len(), 1, "{at}");
        let row = |number: &str, login: &str| {
            format!("[String(\"{number}\"), String(\"{login}\"), String(\"0A1B\")]")
        };
        assert!(suspected[0].lived_on(&[row("56", "10:00:02.000")]));
        assert!(!suspected[0].lived_on(&[]), "no proof");
        let others = [row("57", "10:00:02.000"), row("56", "10:00:02.003")];
        assert!(!suspected[0].lived_on(&others), "somebody else's");
    }
}

/// A connection of the server's administrator, and a login of its own for
/// one test, which is dropped again.
struct OwnLogin {
    admin: ConnectionProfile,
    profile: ConnectionProfile,
    name: String,
}

impl OwnLogin {
    async fn create(name: &str, grant: &str) -> Option<Self> {
        let admin = server(DatabaseType::SqlServer)?;
        let password = format!("Aa1!{}", uuid::Uuid::new_v4());
        let mut profile = admin.clone();
        profile.id = sqlly_core::ConnectionId::new();
        profile.authentication = ConnectionProfile::sql_login(
            "own",
            "",
            name,
            SecretRef {
                provider: SecretProvider::InMemory,
                key: password.clone(),
            },
        )
        .authentication;
        let own = Self {
            admin,
            profile,
            name: name.into(),
        };
        own.drop_it().await;
        let database = own.admin.database.clone().expect("named");
        ask(
            &own.admin,
            &format!(
                "CREATE LOGIN {name} WITH PASSWORD = '{password}', CHECK_POLICY = OFF; USE master; {grant}; \
                 USE [{database}]; CREATE USER {name} FOR LOGIN {name}; \
                 ALTER ROLE db_owner ADD MEMBER {name};"
            ),
        )
        .await;
        Some(own)
    }

    /// How many statements of the login the server is working on.
    async fn running(&self) -> usize {
        let rows = ask(
            &self.admin,
            &format!(
                "SELECT r.session_id FROM sys.dm_exec_requests r \
                 JOIN sys.dm_exec_sessions s ON s.session_id = r.session_id \
                 WHERE s.login_name = '{}'",
                self.name
            ),
        )
        .await;
        rows.len()
    }

    async fn drop_it(&self) {
        let name = &self.name;
        let database = self.admin.database.clone().expect("named");
        // Only sessions of this login, which exists for this test alone.
        ask(
            &self.admin,
            &format!(
                "DECLARE @end nvarchar(max) = N''; \
                 SELECT @end += CONCAT('KILL ', session_id, ';') FROM sys.dm_exec_sessions \
                 WHERE login_name = '{name}'; EXEC (@end); \
                 USE [{database}]; IF USER_ID('{name}') IS NOT NULL DROP USER {name}; \
                 IF SUSER_ID('{name}') IS NOT NULL DROP LOGIN {name};"
            ),
        )
        .await;
    }
}

/// Runs `sql` on a connection of its own.
async fn ask(profile: &ConnectionProfile, sql: &str) -> Vec<Vec<sqlly_core::CellValue>> {
    let mut client = sqlly_engines::tds::open_client(profile)
        .await
        .expect("logs in");
    let mut sets = sqlly_engines::tds::query_rows_on_client(&mut client, sql, &[])
        .await
        .expect("answers");
    sets.pop().map(|set| set.rows).unwrap_or_default()
}

async fn number_of(client: &mut sqlly_engines::tds::TdsClient) -> String {
    let sets = sqlly_engines::tds::query_rows_on_client(client, "SELECT @@SPID", &[])
        .await
        .expect("answers");
    format!("{:?}", sets[0].rows[0][0])
}

/// The login may end sessions but does not see them, so nobody can tell it
/// whose session a number is.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_kills_nothing_it_cannot_see() {
    let grant = "GRANT ALTER ANY CONNECTION TO tx_cancel_blind";
    let Some(own) = OwnLogin::create("tx_cancel_blind", grant).await else {
        return;
    };
    let mut client = sqlly_engines::tds::open_client(&own.profile)
        .await
        .expect("logs in");
    let handle = client.cached_cancel_handle(&own.profile).expect("idle");
    let kill = handle.fire().expect("not over yet");
    let told = kill.send().await.expect_err("not sent").to_string();
    // The session is still there: nothing was killed.
    let number = number_of(&mut client).await;
    drop(client);
    own.drop_it().await;
    assert!(told.contains("not found"), "{told}");
    assert!(!number.is_empty());
}

/// Our session ended without us knowing, and somebody else has its number.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_spares_the_next_session_with_the_same_number() {
    let Some(profile) = server(DatabaseType::SqlServer) else {
        return;
    };
    let mut ours = sqlly_engines::tds::open_client(&profile)
        .await
        .expect("logs in");
    let sets =
        sqlly_engines::tds::query_rows_on_client(&mut ours, "SELECT CAST(@@SPID AS int)", &[])
            .await
            .expect("answers");
    let sqlly_core::CellValue::I64(number) = sets[0].rows[0][0] else {
        panic!("{:?}", sets[0].rows);
    };
    let name = number_of(&mut ours).await;
    let handle = ours.cached_cancel_handle(&profile).expect("idle");
    ask(&profile, &format!("KILL {number}")).await;
    let mut others = Vec::new();
    let mut next = None;
    for _ in 0..200 {
        let mut other = sqlly_engines::tds::open_client(&profile)
            .await
            .expect("logs in");
        if number_of(&mut other).await == name {
            next = Some(other);
            break;
        }
        others.push(other);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut next = next.expect("the server hands the number out again");
    sqlly_engines::tds::execute_batch_on_client(&mut next, "BEGIN TRANSACTION")
        .await
        .expect("begins");
    let kill = handle.fire().expect("we do not know that it is over");
    let told = kill.send().await.expect_err("not sent").to_string();
    assert!(told.contains("not found"), "{told}");
    let open = sqlly_engines::tds::query_rows_on_client(&mut next, "SELECT @@TRANCOUNT", &[])
        .await
        .expect("still there");
    assert_eq!(format!("{:?}", open[0].rows[0][0]), "I64(1)");
}

/// Without the permission only the connection is closed. How long the server
/// goes on is up to the server; whoever cancelled hears of it.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_without_the_permission_says_that_it_may_go_on() {
    let Some(own) = OwnLogin::create("tx_cancel_nokill", "SELECT 1").await else {
        return;
    };
    ask(
        &own.admin,
        "DROP TABLE IF EXISTS cancel_live_big; \
         SELECT TOP 2000000 CAST(a.object_id AS bigint) AS id, CAST(0 AS bigint) AS n \
         INTO cancel_live_big FROM sys.all_columns a CROSS JOIN sys.all_columns b",
    )
    .await;
    let mut heard = sqlly_services::query::unstopped_statements();
    let queries = DefaultQueryExecutor::new();
    let update =
        "UPDATE cancel_live_big SET n = n + CHECKSUM(REPLICATE(CAST(id AS varchar(20)), 400))";
    let mut running = queries
        .execute_in_session(&own.profile, None, update, 1)
        .await
        .expect("starts");
    tokio::time::sleep(HALF_A_SECOND).await;
    let before = own.running().await;
    let cancelled = std::time::Instant::now();
    queries.cancel(&running.task_id).await.expect("cancels");
    while running.events.recv().await.is_some() {}
    let told_after = cancelled.elapsed();
    let run = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let run = heard.recv().await.expect("open");
            if run.connection == own.profile.name {
                return run;
            }
        }
    });
    let run = run.await;
    while own.running().await > 0 && cancelled.elapsed() < Duration::from_secs(120) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let went_on = cancelled.elapsed();
    let changed = ask(
        &own.admin,
        "SELECT COUNT(*) FROM cancel_live_big WHERE n <> 0",
    )
    .await;
    ask(&own.admin, "DROP TABLE cancel_live_big").await;
    own.drop_it().await;
    eprintln!(
        "MEASURED: running before {before}; cancelled shown after {told_after:?}; \
         the UPDATE was gone from the server after {went_on:?}; rows changed {changed:?}"
    );
    assert_eq!(before, 1, "the UPDATE was still running when cancelled");
    assert!(!run.expect("the person hears of it").in_transaction);
}

/// The server confirmed that the request ended its statement, so the session
/// stays and its transaction can only be rolled back.
async fn goes_on_after_a_rollback(on: &Tab, id: u32) {
    let (profile, session) = (&on.profile, &on.session);
    let queries = &on.queries;
    assert!(!queries.script_session_lost(profile, session));
    let state = queries.script_transaction_state(profile, session, false);
    let state = state.await.expect("answers");
    assert_eq!(state, Some(ScriptTransactionState::Aborted));
    for sql in ["ROLLBACK", "BEGIN", &insert(id), "ROLLBACK"] {
        on.run(sql).await.expect("works again");
    }
    let closed = queries.close_script_session(profile, session, None).await;
    assert!(!closed.expect("closes"), "left something open");
}

/// The time limit fires just as the statement ends. The request must not hit
/// the next statement of the script, nor its COMMIT. The pause of each round
/// follows from the one before, so that the limit fires now and then.
async fn a_late_time_limit_hits_nothing_else(db: DatabaseType, sleep: impl Fn(f64) -> String) {
    const ROUNDS: u32 = 40;
    let Some(tab) = tab(db).await else {
        return;
    };
    // What the line and the server add to a pause.
    let mut added = Vec::new();
    for _ in 0..5 {
        let started = std::time::Instant::now();
        tab.run_as(None, &sleep(0.2)).await.expect("sleeps");
        added.push(started.elapsed().as_secs_f64() - 0.2);
    }
    added.sort_by(f64::total_cmp);
    let added = added[2];
    let (mut pause, mut step, mut fired_before) = (1.0 - added, 0.064, None);
    let (mut kept, mut given_up, mut confirmed, mut timeouts) = (0, 0, 0, 0);
    let mut profile = tab.profile.clone();
    profile.statement_timeout_seconds = Some(1);
    for round in 0..ROUNDS {
        let session = format!("script {round}");
        let on = Tab {
            session: session.clone(),
            queries: DefaultQueryExecutor::new(),
            profile: profile.clone(),
        };
        let opened = on
            .queries
            .open_script_session(&profile, &session, true)
            .await;
        assert!(opened.expect("opens"));
        let fired = on.run(&sleep(pause)).await.is_err();
        timeouts += u32::from(fired);
        if fired_before.is_some_and(|before| before != fired) {
            step = f64::max(step / 2.0, 0.002);
        }
        fired_before = Some(fired);
        pause = (pause + if fired { -step } else { step }).clamp(0.05, 1.5);
        match on.run(&insert(1000 + round)).await {
            Ok(_) => {
                kept += 1;
                let saved = on
                    .queries
                    .close_script_session(&profile, &session, Some(true))
                    .await;
                // `true` would mean that the script had left something open.
                assert!(!saved.expect("commits"), "round {round}");
            }
            Err(told) => {
                assert!(fired, "round {round}: {told}");
                if told.contains("connection was lost") {
                    given_up += 1;
                    assert!(on.queries.script_session_lost(&profile, &session));
                    let _ = on
                        .queries
                        .close_script_session(&profile, &session, None)
                        .await;
                } else if db == DatabaseType::Postgres && told.contains("aborted") {
                    confirmed += 1;
                    goes_on_after_a_rollback(&on, 1000 + round).await;
                } else {
                    panic!("round {round}: {told}");
                }
                // Asked on another connection.
                assert_eq!(tab.saved().await, kept, "round {round}");
            }
        }
    }
    eprintln!(
        "MEASURED {db:?}: {timeouts} time limits, {kept} scripts went on, {given_up} sessions given up, \
         {confirmed} kept with an aborted transaction; \
         line and server add {added:.3} s, last pause {pause:.3} s"
    );
    assert_eq!(tab.saved().await, kept);
    if given_up == 0 {
        eprintln!("NOT EXERCISED {db:?}: no session had to be given up");
    }
    // MySQL can keep the session after a time limit, SQL Server never does.
    let some_stopped =
        given_up + confirmed > 0 || db.connection_kind() == ConnectionKind::MySqlWire;
    assert!(
        kept > 0 && some_stopped && (5..=ROUNDS - 5).contains(&timeouts),
        "NOT EXERCISED: the limit has to fire in some rounds and not in others"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_scripts_survive_a_late_time_limit() {
    a_late_time_limit_hits_nothing_else(DatabaseType::Postgres, |seconds| {
        format!("SELECT pg_sleep({seconds})")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_scripts_survive_a_late_time_limit() {
    a_late_time_limit_hits_nothing_else(DatabaseType::MySql, |seconds| {
        format!("SELECT SLEEP({seconds})")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_server_scripts_survive_a_late_time_limit() {
    a_late_time_limit_hits_nothing_else(DatabaseType::SqlServer, |seconds| {
        format!("WAITFOR DELAY '00:00:{seconds:06.3}'")
    })
    .await;
}

/// A server that switches IMPLICIT_TRANSACTIONS on for every login. The test
/// changes that setting for the whole server, so it wants one of its own, to
/// be thrown away afterwards: it stops at any that holds a database.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_keeps_implicit_transactions_as_the_server_sets_them() {
    if std::env::var("SQLLY_SQL_THROWAWAY").as_deref() != Ok("1") {
        eprintln!("skipping: needs a server of its own");
        return;
    }
    let profile = server(DatabaseType::SqlServer).expect("a server");
    let databases = ask(
        &profile,
        "SELECT name FROM sys.databases WHERE database_id > 4",
    )
    .await;
    assert!(databases.is_empty(), "somebody uses this server");
    let mut admin = sqlly_engines::tds::open_client(&profile)
        .await
        .expect("logs in");
    sqlly_engines::tds::execute_batch_on_client(
        &mut admin,
        "EXEC sp_configure 'user options', 2; RECONFIGURE;",
    )
    .await
    .expect("sets it");
    let mut client = sqlly_engines::tds::open_client(&profile)
        .await
        .expect("logs in");
    let sets = sqlly_engines::tds::query_rows_on_client(
        &mut client,
        "SELECT @@OPTIONS & 2, @@TRANCOUNT",
        &[],
    )
    .await
    .expect("answers");
    assert_eq!(format!("{:?}", sets[0].rows[0]), "[I64(2), I64(0)]");
    // KILL is refused inside a transaction, which the side connection must
    // not begin either.
    let handle = client.cached_cancel_handle(&profile).expect("idle");
    let sent = handle.fire().expect("not over yet").send().await;
    sent.expect("the KILL goes through");
}
