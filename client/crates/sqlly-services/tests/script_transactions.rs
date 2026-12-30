//! Run SQL File against real SQLite and DuckDB files: one connection for the
//! whole script, and an outcome that says what really happened. A scripted
//! executor plays the servers a test cannot start.

use std::sync::Mutex;

use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType, SecretRef, StudioError, StudioResult};
use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle, ScriptTransactionState};
use sqlly_services::{
    ChunkReader, DefaultQueryExecutor, ErrorDecision, OnError, ScriptCancel, ScriptOutcome,
    ScriptRunOptions, ScriptTransaction, TransactionMode, run_script,
};
use tokio::sync::mpsc;

fn profile(db: DatabaseType, path: &std::path::Path) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "t",
        path.to_string_lossy(),
        "",
        SecretRef::empty_in_memory(),
    );
    profile.database_type = db;
    profile
}

fn options(db: DatabaseType, transaction: TransactionMode, on_error: OnError) -> ScriptRunOptions {
    ScriptRunOptions {
        dialect: db.family(),
        on_error,
        transaction,
        coalesce_inserts: false,
        session_key: "run-file:test".into(),
        coalesce_max_rows: 500,
        coalesce_max_bytes: 1024 * 1024,
        definer: None,
    }
}

async fn run_with(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    options: &ScriptRunOptions,
    sql: &str,
    cancel: ScriptCancel,
    answer: ErrorDecision,
) -> Result<ScriptOutcome, StudioError> {
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    run_script(
        queries,
        profile,
        ChunkReader::new(std::io::Cursor::new(sql.as_bytes().to_vec())),
        sql.len() as u64,
        options,
        tx,
        cancel,
        |_| Box::pin(async move { answer }),
    )
    .await
}

struct File {
    db: DatabaseType,
    profile: ConnectionProfile,
    _dir: tempfile::TempDir,
}

impl File {
    fn new(db: DatabaseType) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        Self {
            db,
            profile: profile(db, &dir.path().join("a.db")),
            _dir: dir,
        }
    }

    async fn run(&self, mode: TransactionMode, on_error: OnError, sql: &str) -> ScriptOutcome {
        self.try_run(mode, on_error, sql).await.expect("runs")
    }

    async fn try_run(
        &self,
        mode: TransactionMode,
        on_error: OnError,
        sql: &str,
    ) -> Result<ScriptOutcome, StudioError> {
        run_with(
            &DefaultQueryExecutor::new(),
            &self.profile,
            &options(self.db, mode, on_error),
            sql,
            ScriptCancel::new(),
            ErrorDecision::Stop,
        )
        .await
    }

    /// The rows of a query, one string per row, over a connection of its own.
    async fn read(&self, sql: &str) -> Vec<String> {
        let queries = DefaultQueryExecutor::new();
        let mut events = queries
            .execute(&self.profile, sql, 16)
            .await
            .expect("starts")
            .events;
        let mut out = Vec::new();
        while let Some(event) = events.recv().await {
            match event {
                QueryEvent::Rows { rows, .. } => {
                    out.extend(rows.iter().map(|row| format!("{row:?}")));
                }
                QueryEvent::Error { message } => panic!("{sql}: {message}"),
                _ => {}
            }
        }
        out
    }

    async fn count(&self, table: &str) -> usize {
        self.read(&format!("SELECT * FROM {table}")).await.len()
    }
}

const ENGINES: [DatabaseType; 2] = [DatabaseType::Sqlite, DatabaseType::DuckDb];

fn notices(outcome: &ScriptOutcome) -> String {
    let texts: Vec<_> = outcome.notices.iter().map(|n| n.fallback()).collect();
    texts.join("\n")
}

#[tokio::test]
async fn a_failed_script_leaves_nothing_behind() {
    for db in ENGINES {
        let file = File::new(db);
        file.run(
            TransactionMode::None,
            OnError::Stop,
            "CREATE TABLE t(a INT);",
        )
        .await;
        let outcome = file
            .run(
                TransactionMode::Single,
                OnError::Stop,
                "INSERT INTO t VALUES (1);\nCREATE TABLE extra(a INT);\nINSERT INTO missing VALUES (1);\nINSERT INTO t VALUES (2);",
            )
            .await;
        assert!(outcome.stopped_on_error, "{db:?}");
        assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
        assert!(notices(&outcome).contains("rolled back"));
        assert_eq!(file.count("t").await, 0, "{db:?}");
        // The table is gone too, so it can be created again.
        let again = file
            .run(
                TransactionMode::Single,
                OnError::Stop,
                "CREATE TABLE extra(a INT); INSERT INTO t VALUES (1);",
            )
            .await;
        assert_eq!(again.transaction, ScriptTransaction::Committed, "{again:?}");
        assert!(!again.stopped_on_error && again.notices.is_empty());
        assert_eq!(file.count("t").await, 1, "{db:?}");
    }
}

#[tokio::test]
async fn a_script_keeps_its_own_transaction_and_session() {
    for db in ENGINES {
        let file = File::new(db);
        let outcome = file
            .run(
                TransactionMode::None,
                OnError::Stop,
                "CREATE TABLE t(a INT);\nCREATE TEMP TABLE scratch(a INT);\nBEGIN;\nINSERT INTO scratch VALUES (7);\nINSERT INTO t SELECT a FROM scratch;\nCOMMIT;\nBEGIN;\nDELETE FROM t;\nROLLBACK;",
            )
            .await;
        assert_eq!(outcome.units_failed, 0, "{db:?} {outcome:?}");
        assert_eq!(outcome.transaction, ScriptTransaction::None);
        assert_eq!(file.count("t").await, 1, "{db:?}");
    }
    let file = File::new(DatabaseType::Sqlite);
    file.run(
        TransactionMode::None,
        OnError::Stop,
        "PRAGMA foreign_keys=OFF;\nCREATE TABLE p(id INTEGER PRIMARY KEY);\nCREATE TABLE c(id INT REFERENCES p(id));\nINSERT INTO c VALUES (9);\nPRAGMA foreign_keys=ON;\nINSERT INTO c VALUES (10);",
    )
    .await;
    assert_eq!(file.count("c").await, 1, "both settings held");
}

#[tokio::test]
async fn a_transaction_left_open_is_rolled_back_and_reported() {
    for db in ENGINES {
        let file = File::new(db);
        let outcome = file
            .run(
                TransactionMode::None,
                OnError::Stop,
                "CREATE TABLE t(a INT);\nBEGIN;\nINSERT INTO t VALUES (1);",
            )
            .await;
        assert!(outcome.stopped_on_error, "{db:?}");
        assert!(notices(&outcome).contains("left a transaction open"));
        assert_eq!(file.count("t").await, 0);
    }
}

#[tokio::test]
async fn scripts_that_cannot_be_rolled_back_run_nothing() {
    for (db, sql) in [
        (
            DatabaseType::Sqlite,
            "CREATE TABLE t(a);\nBEGIN;\nINSERT INTO t VALUES (1);\nCOMMIT;",
        ),
        (
            DatabaseType::Sqlite,
            "CREATE TABLE t(a);\nPRAGMA foreign_keys=OFF;",
        ),
        (DatabaseType::DuckDb, "CREATE TABLE t(a INT);\nCOMMIT;"),
    ] {
        let file = File::new(db);
        let error = file
            .try_run(TransactionMode::Single, OnError::Stop, sql)
            .await
            .expect_err(sql);
        assert!(error.to_string().contains("line 2"), "{error}");
        // `t` was not created: creating it still works.
        file.run(
            TransactionMode::Single,
            OnError::Stop,
            "CREATE TABLE t(a INT);",
        )
        .await;
        assert_eq!(file.count("t").await, 0);
    }
}

#[tokio::test]
async fn cancel_stops_a_running_statement_and_rolls_back() {
    for (db, slow) in [
        (
            DatabaseType::Sqlite,
            "INSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n;",
        ),
        (
            DatabaseType::DuckDb,
            "INSERT INTO t SELECT count(*) FROM range(1000000) a, range(1000000) b WHERE a.range + b.range = 7;",
        ),
    ] {
        let file = File::new(db);
        file.run(
            TransactionMode::None,
            OnError::Stop,
            "CREATE TABLE t(a BIGINT);",
        )
        .await;
        let cancel = ScriptCancel::new();
        let press = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            press.cancel();
        });
        let started = std::time::Instant::now();
        let outcome = run_with(
            &DefaultQueryExecutor::new(),
            &file.profile,
            // A cancel is not an error to ask about.
            &options(db, TransactionMode::Single, OnError::Ask),
            &format!("INSERT INTO t VALUES (1);\n{slow}\nINSERT INTO t VALUES (3);"),
            cancel,
            ErrorDecision::Skip,
        )
        .await
        .expect("runs");
        assert!(started.elapsed().as_secs() < 20, "{db:?}");
        assert!(outcome.cancelled);
        assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
        assert_eq!(file.count("t").await, 0, "{db:?}");
    }
}

#[tokio::test]
async fn a_timeout_does_not_let_the_rest_run_outside_the_transaction() {
    let mut file = File::new(DatabaseType::Sqlite);
    file.run(TransactionMode::None, OnError::Stop, "CREATE TABLE t(a);")
        .await;
    file.profile.statement_timeout_seconds = Some(1);
    let outcome = file
        .run(
            TransactionMode::Single,
            OnError::Continue,
            "INSERT INTO t VALUES (1);\nINSERT INTO t WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n;\nINSERT INTO t VALUES (3);",
        )
        .await;
    // SQLite rolls the transaction back when it interrupts a write: the
    // third statement must not run on its own.
    assert!(outcome.stopped_on_error, "{outcome:?}");
    assert_ne!(outcome.transaction, ScriptTransaction::Committed);
    assert_eq!(file.count("t").await, 0);
}

#[tokio::test]
async fn a_trigger_that_ends_the_transaction_stops_the_run() {
    let file = File::new(DatabaseType::Sqlite);
    file.run(
        TransactionMode::None,
        OnError::Stop,
        "CREATE TABLE t(a);\nCREATE TRIGGER no BEFORE INSERT ON t WHEN new.a = 2 BEGIN SELECT RAISE(ROLLBACK, 'no'); END;",
    )
    .await;
    let outcome = file
        .run(
            TransactionMode::Single,
            OnError::Continue,
            "INSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2);\nINSERT INTO t VALUES (3);",
        )
        .await;
    assert!(outcome.stopped_on_error);
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert!(notices(&outcome).contains("line 2"), "{outcome:?}");
    assert_eq!(file.count("t").await, 0, "statement 3 did not run");
}

#[tokio::test]
async fn a_refused_commit_is_a_rollback_not_a_success() {
    let file = File::new(DatabaseType::Sqlite);
    file.run(
        TransactionMode::None,
        OnError::Stop,
        "CREATE TABLE p(id INTEGER PRIMARY KEY);\nCREATE TABLE c(id INT REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED);",
    )
    .await;
    file.run(
        TransactionMode::None,
        OnError::Stop,
        "PRAGMA foreign_keys=ON;",
    )
    .await;
    let mut profile = file.profile.clone();
    profile.startup_sql = Some("PRAGMA foreign_keys=ON".into());
    let outcome = run_with(
        &DefaultQueryExecutor::new(),
        &profile,
        &options(DatabaseType::Sqlite, TransactionMode::Single, OnError::Stop),
        "INSERT INTO c VALUES (5);",
        ScriptCancel::new(),
        ErrorDecision::Stop,
    )
    .await
    .expect("runs");
    assert!(outcome.stopped_on_error, "{outcome:?}");
    assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
    assert_eq!(file.count("c").await, 0);
}

#[tokio::test]
async fn trigger_bodies_arrive_whole_and_unfinished_ones_run_nothing() {
    let file = File::new(DatabaseType::Sqlite);
    let outcome = file
        .run(
            TransactionMode::Single,
            OnError::Stop,
            "CREATE TABLE t(a);\r\nCREATE TABLE log(m);\r\nCREATE TRIGGER tr AFTER INSERT ON t BEGIN\r\n  INSERT INTO log VALUES (CASE WHEN new.a > 1 THEN 'end;' ELSE 'x' END);\r\n  INSERT INTO log VALUES ('b');\r\nEND;\r\nINSERT INTO t VALUES (2);",
        )
        .await;
    assert_eq!(outcome.units_total, 4, "{outcome:?}");
    assert_eq!(outcome.units_failed, 0, "{outcome:?}");
    assert_eq!(file.count("log").await, 2);

    let error = file
        .try_run(
            TransactionMode::None,
            OnError::Continue,
            "INSERT INTO t VALUES (3);\nCREATE TRIGGER tr2 AFTER INSERT ON t BEGIN INSERT INTO log VALUES (1);",
        )
        .await
        .expect_err("the body has no END");
    assert!(error.to_string().contains("CREATE TRIGGER"), "{error}");
    assert_eq!(file.count("t").await, 1, "nothing ran");
}

/// Plays a server: every statement is recorded, `/*FAIL*/` fails, and the
/// session answers as `state` and `close` say.
struct Server {
    pins: bool,
    state: ScriptTransactionState,
    lost_after: Option<&'static str>,
    let_go: bool,
    close: fn(Option<bool>) -> StudioResult<bool>,
    ran: Mutex<Vec<String>>,
    lost: std::sync::atomic::AtomicBool,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            pins: true,
            state: ScriptTransactionState::Open,
            lost_after: None,
            let_go: false,
            close: |_| Ok(false),
            ran: Mutex::default(),
            lost: false.into(),
        }
    }
}

#[async_trait]
impl QueryExecutor for Server {
    async fn execute(
        &self,
        _profile: &ConnectionProfile,
        sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.ran.lock().unwrap().push(sql.to_string());
        if self.lost_after.is_some_and(|mark| sql.contains(mark)) {
            self.lost.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let (tx, events) = mpsc::channel(4);
        let event = if sql.contains("/*FAIL*/") {
            QueryEvent::Error {
                message: "boom".into(),
            }
        } else {
            QueryEvent::Completed { elapsed_ms: 1 }
        };
        tx.send(event).await.ok();
        Ok(QueryHandle {
            task_id: "t".into(),
            events,
        })
    }

    async fn open_script_session(
        &self,
        _profile: &ConnectionProfile,
        _session: &str,
        _begin: bool,
    ) -> StudioResult<bool> {
        Ok(self.pins)
    }

    fn script_session_lost(&self, _profile: &ConnectionProfile, _session: &str) -> bool {
        self.lost.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn script_session_let_go(&self, _profile: &ConnectionProfile, _session: &str) -> bool {
        self.let_go
    }

    async fn script_transaction_state(
        &self,
        _profile: &ConnectionProfile,
        _session: &str,
        _ending: bool,
    ) -> StudioResult<Option<ScriptTransactionState>> {
        Ok(Some(self.state))
    }

    async fn close_script_session(
        &self,
        _profile: &ConnectionProfile,
        _session: &str,
        commit: Option<bool>,
    ) -> StudioResult<bool> {
        self.ran.lock().unwrap().push(format!("close {commit:?}"));
        (self.close)(commit)
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        Ok(())
    }
}

impl Server {
    async fn run(
        &self,
        db: DatabaseType,
        on_error: OnError,
        sql: &str,
    ) -> Result<ScriptOutcome, StudioError> {
        run_with(
            self,
            &profile(db, std::path::Path::new("localhost")),
            &options(db, TransactionMode::Single, on_error),
            sql,
            ScriptCancel::new(),
            ErrorDecision::Retry,
        )
        .await
    }

    async fn run_plain(&self, db: DatabaseType, sql: &str) -> ScriptOutcome {
        run_with(
            self,
            &profile(db, std::path::Path::new("localhost")),
            &options(db, TransactionMode::None, OnError::Stop),
            sql,
            ScriptCancel::new(),
            ErrorDecision::Stop,
        )
        .await
        .expect("runs")
    }

    fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }
}

/// In the middle of the script and at its last statement.
#[tokio::test]
async fn a_script_stopped_at_its_time_limit_says_so_and_runs_nothing_more() {
    for sql in [
        "SELECT 1 /*GONE*/; SELECT 2;",
        "SELECT 1; SELECT 2 /*GONE*/;",
    ] {
        for let_go in [true, false] {
            let server = Server {
                lost_after: Some("/*GONE*/"),
                let_go,
                ..Server::default()
            };
            let outcome = server.run_plain(DatabaseType::Postgres, sql).await;
            let told: Vec<String> = outcome.notices.iter().map(ToString::to_string).collect();
            let of = |text: &str| told.iter().filter(|told| told.contains(text)).count();
            assert_eq!(
                of("may have been carried out"),
                usize::from(let_go),
                "{told:?}"
            );
            assert_eq!(
                of("connection to the server was lost"),
                usize::from(!let_go),
                "{told:?}"
            );
            let ran = server.ran();
            let last = ran.iter().rfind(|sql| sql.starts_with("SELECT"));
            assert!(last.is_some_and(|sql| sql.contains("/*GONE*/")), "{ran:?}");
        }
    }
}

#[tokio::test]
async fn an_aborted_transaction_is_not_reported_as_committed() {
    let server = Server {
        state: ScriptTransactionState::Aborted,
        ..Server::default()
    };
    let outcome = server
        .run(
            DatabaseType::Postgres,
            OnError::Continue,
            "SELECT 1; /*FAIL*/ SELECT 2; SELECT 3;",
        )
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
    assert!(outcome.stopped_on_error);
    assert_eq!(server.ran().last().unwrap(), "close Some(false)");
}

#[tokio::test]
async fn a_hidden_commit_stops_the_run() {
    let server = Server {
        state: ScriptTransactionState::Ended,
        ..Server::default()
    };
    let outcome = server
        .run(
            DatabaseType::MySql,
            OnError::Stop,
            "INSERT INTO t VALUES (1);\nCALL p();\nINSERT INTO t VALUES (2);",
        )
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert!(outcome.stopped_on_error && notices(&outcome).contains("line 2"));
    assert_eq!(server.ran().len(), 3, "two statements and the close");
}

#[tokio::test]
async fn a_retry_never_runs_on_another_connection() {
    let server = Server {
        lost_after: Some("/*FAIL*/"),
        ..Server::default()
    };
    let outcome = server
        .run(
            DatabaseType::Postgres,
            OnError::Ask,
            "SELECT 1; /*FAIL*/ SELECT 2; SELECT 3;",
        )
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
    assert!(notices(&outcome).contains("connection to the server was lost"));
    assert_eq!(server.ran().len(), 3, "{:?}", server.ran());
}

#[tokio::test]
async fn a_commit_without_an_answer_is_unknown() {
    let server = Server {
        close: |_| Err(StudioError::Connection("gone".into())),
        ..Server::default()
    };
    let outcome = server
        .run(DatabaseType::Postgres, OnError::Stop, "SELECT 1;")
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert!(outcome.stopped_on_error);
    assert!(notices(&outcome).contains("cannot tell"));
}

#[tokio::test]
async fn an_executor_that_cannot_pin_runs_single_only_where_it_holds() {
    let server = Server {
        pins: false,
        ..Server::default()
    };
    for db in [
        DatabaseType::SqlServer,
        DatabaseType::Sqlite,
        DatabaseType::Oracle,
    ] {
        let error = server.run(db, OnError::Stop, "SELECT 1").await;
        assert!(error.is_err(), "{db:?}");
    }
    assert!(server.ran().is_empty());
    let outcome = server
        .run(
            DatabaseType::MySql,
            OnError::Continue,
            "SELECT 1; /*FAIL*/ SELECT 2; SELECT 3;",
        )
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
    assert_eq!(server.ran().last().unwrap(), "ROLLBACK");
    assert!(!server.ran().iter().any(|sql| sql.contains("SELECT 3")));
}

#[tokio::test]
async fn an_interrupted_statement_that_can_commit_is_not_called_rolled_back() {
    for (db, sql, expected) in [
        (DatabaseType::MySql, "CALL p()", ScriptTransaction::Unknown),
        (
            DatabaseType::SqlServer,
            "EXEC p",
            ScriptTransaction::Unknown,
        ),
        (DatabaseType::SqlServer, "p 1", ScriptTransaction::Unknown),
        (
            DatabaseType::Oracle,
            "BEGIN p; END;",
            ScriptTransaction::Unknown,
        ),
        (
            DatabaseType::SqlServer,
            "INSERT INTO t VALUES (1)",
            ScriptTransaction::RolledBack,
        ),
    ] {
        let server = Server {
            lost_after: Some("/*FAIL*/"),
            ..Server::default()
        };
        let outcome = server
            .run(db, OnError::Stop, &format!("/*FAIL*/ {sql}"))
            .await
            .expect("runs");
        assert_eq!(outcome.transaction, expected, "{db:?} {sql}");
        assert_eq!(
            notices(&outcome).contains("may have committed by itself"),
            expected == ScriptTransaction::Unknown,
            "{db:?} {sql}"
        );
    }
}

/// MyISAM keeps its changes through a rollback, and nobody is left to say so
/// once the connection is gone.
#[tokio::test]
async fn an_unseen_rollback_is_trusted_only_after_plain_reads() {
    use ScriptTransaction::{RolledBack, Unknown};
    let gone = |_| Err(StudioError::QueryExecution("gone".into()));
    for (db, lost_after, close, sql, expected) in [
        (
            DatabaseType::MySql,
            Some("/*GONE*/"),
            None,
            "INSERT INTO t VALUES (1); SELECT /*GONE*/ 1;",
            Unknown,
        ),
        // The function may write.
        (
            DatabaseType::MariaDb,
            Some("/*GONE*/"),
            None,
            "SELECT f(); SELECT /*GONE*/ 1;",
            Unknown,
        ),
        (
            DatabaseType::MySql,
            Some("/*GONE*/"),
            None,
            "SELECT @@version; SELECT /*GONE*/ 1;",
            RolledBack,
        ),
        // `v` may be a view that calls a function that writes.
        (
            DatabaseType::MySql,
            Some("/*GONE*/"),
            None,
            "SELECT a FROM v; SELECT /*GONE*/ 1;",
            Unknown,
        ),
        // Lost between the error and the ROLLBACK.
        (
            DatabaseType::MySql,
            None,
            Some(gone as fn(Option<bool>) -> StudioResult<bool>),
            "INSERT INTO t VALUES (1); SELECT /*FAIL*/ 1;",
            Unknown,
        ),
        (
            DatabaseType::Postgres,
            Some("/*GONE*/"),
            None,
            "INSERT INTO t VALUES (1); SELECT /*GONE*/ 1;",
            RolledBack,
        ),
    ] {
        let mut server = Server {
            lost_after,
            ..Server::default()
        };
        if let Some(close) = close {
            server.close = close;
        }
        let outcome = server.run(db, OnError::Stop, sql).await.expect("runs");
        assert_eq!(outcome.transaction, expected, "{db:?} {sql}");
        assert_eq!(
            notices(&outcome).contains("SHOW TABLE STATUS"),
            expected == Unknown
        );
    }
}

/// SQL Server 2014 and older cannot say whether the open transaction is still
/// the one the run began.
#[tokio::test]
async fn a_commit_nobody_can_trace_is_not_called_rolled_back() {
    let server = || Server {
        state: ScriptTransactionState::Untraceable,
        ..Server::default()
    };
    let hidden = "INSERT INTO t VALUES (1)\nGO\nCOMMIT\nBEGIN TRAN\nGO\nSELECT /*FAIL*/ 1\n";
    let outcome = server()
        .run(DatabaseType::SqlServer, OnError::Stop, hidden)
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert!(
        notices(&outcome).contains("line 3"),
        "{}",
        notices(&outcome)
    );
    let outcome = server()
        .run(
            DatabaseType::SqlServer,
            OnError::Stop,
            "INSERT INTO t VALUES (1)\nGO\nSELECT /*FAIL*/ 1\n",
        )
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::RolledBack);
}

/// The script's own ROLLBACK took the first INSERT with it.
#[tokio::test]
async fn a_rollback_nobody_can_trace_is_not_called_committed() {
    let server = Server {
        state: ScriptTransactionState::Untraceable,
        ..Server::default()
    };
    let sql = "INSERT INTO t VALUES (1)\nGO\nROLLBACK\nBEGIN TRAN\nGO\nINSERT INTO t VALUES (2)\n";
    let outcome = server
        .run(DatabaseType::SqlServer, OnError::Stop, sql)
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
    assert!(notices(&outcome).contains("line 3"));
    assert!(!notices(&outcome).contains("none of the script's changes"));
}

/// With autocommit off, MySQL opens a transaction for the last SELECT too.
/// Everywhere else a transaction left open stays a failure.
#[tokio::test]
async fn a_left_open_transaction_is_fine_only_after_plain_reads_on_mysql() {
    use DatabaseType::{MariaDb, MySql, Postgres, Sqlite};
    let off = "SET autocommit=0; INSERT INTO t VALUES (1);";
    for (db, sql, failed) in [
        (
            MySql,
            format!("{off} COMMIT; SELECT COUNT(*) FROM t;"),
            false,
        ),
        (
            MariaDb,
            format!("{off} COMMIT; WITH x (a) AS (SELECT 1) SELECT * FROM x;"),
            false,
        ),
        (MySql, off.to_string(), true),
        (
            MySql,
            format!("{off} COMMIT; SELECT archive_orders();"),
            false,
        ),
        (
            MySql,
            format!("{off} COMMIT; SELECT 1 FROM t FOR UPDATE;"),
            true,
        ),
        // The server says that the INSERT still waits.
        (
            MySql,
            "BEGIN; INSERT INTO t VALUES (1); SET autocommit=0; SELECT 1;".into(),
            true,
        ),
        (Postgres, "BEGIN; SELECT archive_orders();".into(), true),
        (Postgres, "BEGIN; SELECT 1;".into(), true),
        (Sqlite, "BEGIN; PRAGMA user_version=3;".into(), true),
    ] {
        let server = Server {
            close: |_| Ok(true),
            ..Server::default()
        };
        let outcome = server.run_plain(db, &sql).await;
        assert_eq!(outcome.stopped_on_error, failed, "{sql}");
        assert_eq!(notices(&outcome).contains("nothing in it was kept"), failed);
        assert_eq!(notices(&outcome).contains("a view or function"), !failed);
    }
    // Here it says that nothing waits: the INSERT kept itself.
    let server = Server {
        state: ScriptTransactionState::Ended,
        close: |_| Ok(true),
        ..Server::default()
    };
    let sql = "INSERT INTO t VALUES (1); SET autocommit=0; SELECT 1;";
    assert!(!server.run_plain(MySql, sql).await.stopped_on_error);
}

/// Redshift rolls back when the session closes and cannot say whether there
/// was anything to roll back. The script's text can.
#[tokio::test]
async fn a_transaction_left_open_on_redshift_is_not_a_success() {
    for (sql, failed, transaction) in [
        (
            "BEGIN; INSERT INTO t VALUES (1);",
            true,
            ScriptTransaction::None,
        ),
        (
            "BEGIN; INSERT INTO t VALUES (1); COMMIT;",
            false,
            ScriptTransaction::None,
        ),
        (
            "INSERT INTO t VALUES (1); CALL p();",
            false,
            ScriptTransaction::None,
        ),
        (
            "BEGIN; INSERT INTO t VALUES (1); CALL p();",
            true,
            ScriptTransaction::Unknown,
        ),
        ("BEGIN; CALL p(); COMMIT;", false, ScriptTransaction::None),
    ] {
        let outcome = Server::default()
            .run_plain(DatabaseType::Redshift, sql)
            .await;
        assert_eq!(outcome.stopped_on_error, failed, "{sql}");
        assert_eq!(outcome.transaction, transaction, "{sql}");
        let unclear = transaction == ScriptTransaction::Unknown;
        let said = notices(&outcome);
        assert_eq!(said.contains("cannot tell whether"), unclear, "{said}");
        assert_eq!(
            said.contains("left a transaction open, so"),
            failed && !unclear,
            "{said}"
        );
    }
}

/// With NO_BACKSLASH_ESCAPES the string ends at the backslash and a DELETE
/// follows it.
#[tokio::test]
async fn a_backslash_in_a_string_may_hide_a_change() {
    let server = Server {
        lost_after: Some("/*GONE*/"),
        ..Server::default()
    };
    let sql = r"SELECT 'a\'; DELETE FROM t; -- '; SELECT /*GONE*/ 1;";
    let outcome = server
        .run(DatabaseType::MariaDb, OnError::Stop, sql)
        .await
        .expect("runs");
    assert_eq!(outcome.transaction, ScriptTransaction::Unknown);
}

/// MariaDB's anonymous block commits nothing, so the INSERT still waits.
#[tokio::test]
async fn a_mariadb_block_does_not_save_what_came_before_it() {
    let server = Server {
        close: |_| Ok(true),
        ..Server::default()
    };
    let sql = "SET autocommit=0; INSERT INTO t VALUES (1);\nDELIMITER //\nBEGIN NOT ATOMIC SELECT 1; END//\nDELIMITER ;\nSELECT 1;";
    let outcome = server.run_plain(DatabaseType::MariaDb, sql).await;
    assert_eq!(outcome.units_done, 4);
    assert!(outcome.stopped_on_error);
    assert!(notices(&outcome).contains("nothing in it was kept"));
}

/// ClickHouse and BigQuery borrow the MySQL grammar but read every `--` as a
/// comment. MySQL does not: it rejects `--DELETE`, and that stops the run.
#[tokio::test]
async fn nothing_commented_out_runs() {
    use DatabaseType::{BigQuery, ClickHouse, MariaDb, MySql};
    let rejected = "--DELETE /*FAIL*/ FROM a; DELETE FROM b;";
    for db in [MySql, MariaDb] {
        let server = Server::default();
        let outcome = server.run_plain(db, rejected).await;
        assert!(outcome.stopped_on_error, "{db:?}");
        assert_eq!(server.ran(), ["--DELETE /*FAIL*/ FROM a", "close None"]);
    }
    for db in [ClickHouse, BigQuery] {
        let server = Server::default();
        let outcome = server.run_plain(db, rejected).await;
        assert_eq!(outcome.units_total, 0, "{db:?}");
        assert_eq!(server.ran(), ["close None"], "{db:?}");
        let server = Server::default();
        server.run_plain(db, "--don't\nSELECT 1;").await;
        assert_eq!(server.ran(), ["--don't\nSELECT 1", "close None"], "{db:?}");
    }
}
