//! Live proof of the warm-pool stale retry contract on SQL Server, PostgreSQL
//! and MySQL:
//!
//! - a statement the server refuses on a warm lane (permission denied after
//!   `SET ROLE` / `EXECUTE AS`, a batch that wrote a row and then failed) is
//!   reported as an error and is never rerun on a fresh connection, where it
//!   would repeat its side effects or run without the lane's session state;
//! - a warm lane whose server session was killed (`KILL`, `KILL CONNECTION`,
//!   `pg_terminate_backend`) still answers the next query, transparently, on
//!   a new connection.
//!
//! What happens to a statement that was already sent when the connection
//! broke is tested in `src/query/producer/resend_tests.rs`, without a server.
//!
//! Gated on `SQLLY_RETRY_LIVE=1` plus, per engine, `SQLLY_RETRY_{MSSQL,PG,
//! MYSQL}_{SERVER,PORT,USER,PASSWORD}` for an administrator login. Each engine
//! test skips with a note when its variables are missing. The tests create
//! their own `sqlly_retry_*` objects and drop them first.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::query::{
    DefaultQueryExecutor, ManualTxState, QueryEvent, QueryExecutor, TransactionEnd,
};

fn profile(engine: &str, db: DatabaseType, database: Option<&str>) -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_RETRY_LIVE").ok().as_deref() != Some("1") {
        eprintln!("skipping: SQLLY_RETRY_LIVE=1 not set");
        return None;
    }
    let var = |name: &str| std::env::var(format!("SQLLY_RETRY_{engine}_{name}")).ok();
    let (Some(server), Some(user), Some(port)) = (var("SERVER"), var("USER"), var("PORT")) else {
        eprintln!("skipping: SQLLY_RETRY_{engine}_* not set");
        return None;
    };
    let mut p = ConnectionProfile::sql_login(
        "stale-retry-live",
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: format!("SQLLY_RETRY_{engine}_PASSWORD"),
        },
    );
    p.port = port.parse().expect("numeric port");
    p.database = database.map(str::to_string);
    p.database_type = db;
    p.encrypt = matches!(db, DatabaseType::SqlServer);
    p.trust_server_certificate = true;
    Some(p)
}

/// One run's first-result-set rows (first column, as text) or its error.
async fn run(
    executor: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    lane: &str,
    sql: &str,
) -> Result<Vec<String>, String> {
    let mut handle = executor
        .execute_in_session(profile, Some(lane), sql, 64)
        .await
        .map_err(|e| e.to_string())?;
    let mut values = Vec::new();
    let mut error = None;
    while let Some(event) = handle.events.recv().await {
        match event {
            QueryEvent::Rows { index: 0, rows } => {
                values.extend(rows.into_iter().filter_map(|row| {
                    row.into_iter().next().map(|cell| match cell {
                        CellValue::String(s) => s,
                        CellValue::I64(n) => n.to_string(),
                        other => format!("{other:?}"),
                    })
                }));
            }
            QueryEvent::Error { message } => error = Some(message),
            QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
            _ => {}
        }
    }
    match error {
        Some(message) => Err(message),
        None => Ok(values),
    }
}

async fn ok(
    executor: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    lane: &str,
    sql: &str,
) -> Vec<String> {
    run(executor, profile, lane, sql)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

async fn scalar(
    executor: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    lane: &str,
    sql: &str,
) -> String {
    ok(executor, profile, lane, sql)
        .await
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("{sql}: no rows"))
}

async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
}

#[tokio::test]
async fn sql_server_refusals_stay_refused_and_killed_sessions_recover() {
    let Some(admin) = profile("MSSQL", DatabaseType::SqlServer, Some("master")) else {
        return;
    };
    let executor = DefaultQueryExecutor::new();
    ok(
        &executor,
        &admin,
        "setup",
        "IF DB_ID('sqlly_retry') IS NULL CREATE DATABASE sqlly_retry",
    )
    .await;
    let mut db = admin.clone();
    db.database = Some("sqlly_retry".into());
    ok(
        &executor,
        &db,
        "setup",
        "DROP TABLE IF EXISTS dbo.sqlly_retry_t;
         CREATE TABLE dbo.sqlly_retry_t (n int);
         IF USER_ID('sqlly_retry_low') IS NULL CREATE USER sqlly_retry_low WITHOUT LOGIN;
         GRANT SELECT ON dbo.sqlly_retry_t TO sqlly_retry_low;",
    )
    .await;

    // EXECUTE AS on the lane, then a denied INSERT: refused, and the lane
    // still runs as the impersonated user afterwards.
    ok(&executor, &db, "tab", "EXECUTE AS USER = 'sqlly_retry_low'").await;
    let denied = run(
        &executor,
        &db,
        "tab",
        "INSERT INTO dbo.sqlly_retry_t VALUES (1)",
    )
    .await;
    assert!(denied.is_err(), "the INSERT must stay denied: {denied:?}");
    assert_eq!(
        scalar(&executor, &db, "tab", "SELECT USER_NAME()").await,
        "sqlly_retry_low"
    );
    ok(&executor, &db, "tab", "REVERT").await;

    // A batch that writes and then fails is not run twice.
    let failed = run(
        &executor,
        &db,
        "tab",
        "INSERT INTO dbo.sqlly_retry_t VALUES (2); SELECT 1/0;",
    )
    .await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(
        scalar(
            &executor,
            &db,
            "check",
            "SELECT COUNT(*) FROM dbo.sqlly_retry_t"
        )
        .await,
        "1"
    );

    // A killed warm session: the next query still succeeds, on a new
    // session (the server may hand out the same spid again, so the proof is
    // a temp table the old session owned).
    let spid = scalar(
        &executor,
        &db,
        "tab",
        "CREATE TABLE #sqlly_retry_marker (n int); SELECT @@SPID;",
    )
    .await;
    ok(&executor, &admin, "admin", &format!("KILL {spid}")).await;
    settle().await;
    assert_eq!(
        scalar(
            &executor,
            &db,
            "tab",
            "SELECT CASE WHEN OBJECT_ID('tempdb..#sqlly_retry_marker') IS NULL \
             THEN 'fresh' ELSE 'same' END",
        )
        .await,
        "fresh",
        "the killed session was replaced"
    );

    ok(&executor, &db, "setup", "DROP TABLE dbo.sqlly_retry_t").await;
}

#[tokio::test]
async fn postgres_refusals_stay_refused_and_terminated_sessions_recover() {
    let Some(admin) = profile("PG", DatabaseType::Postgres, Some("postgres")) else {
        return;
    };
    let executor = DefaultQueryExecutor::new();
    ok(
        &executor,
        &admin,
        "setup",
        "DROP TABLE IF EXISTS sqlly_retry_t;
         CREATE TABLE sqlly_retry_t (n int);
         DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sqlly_retry_low') THEN
             CREATE ROLE sqlly_retry_low NOLOGIN;
           END IF;
         END $$;
         GRANT SELECT ON sqlly_retry_t TO sqlly_retry_low;",
    )
    .await;

    ok(&executor, &admin, "tab", "SET ROLE sqlly_retry_low").await;
    let denied = run(
        &executor,
        &admin,
        "tab",
        "INSERT INTO sqlly_retry_t VALUES (1)",
    )
    .await;
    assert!(denied.is_err(), "the INSERT must stay denied: {denied:?}");
    assert_eq!(
        scalar(
            &executor,
            &admin,
            "check",
            "SELECT count(*) FROM sqlly_retry_t"
        )
        .await,
        "0"
    );

    // A batch that commits a write and then fails is not run twice.
    let failed = run(
        &executor,
        &admin,
        "tab",
        "INSERT INTO sqlly_retry_t VALUES (2); COMMIT; SELECT 1/0;",
    )
    .await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(
        scalar(
            &executor,
            &admin,
            "check",
            "SELECT count(*) FROM sqlly_retry_t"
        )
        .await,
        "1"
    );

    let pid = scalar(&executor, &admin, "tab", "SELECT pg_backend_pid()").await;
    ok(
        &executor,
        &admin,
        "admin",
        &format!("SELECT pg_terminate_backend({pid})"),
    )
    .await;
    settle().await;
    let fresh = scalar(&executor, &admin, "tab", "SELECT pg_backend_pid()").await;
    assert_ne!(pid, fresh, "the terminated session was replaced");

    ok(&executor, &admin, "setup", "DROP TABLE sqlly_retry_t").await;
}

#[tokio::test]
async fn mysql_refusals_stay_refused_and_killed_connections_recover() {
    let Some(admin) = profile("MYSQL", DatabaseType::MySql, None) else {
        return;
    };
    let password = std::env::var("SQLLY_RETRY_MYSQL_PASSWORD").expect("password");
    let executor = DefaultQueryExecutor::new();
    for statement in [
        "CREATE DATABASE IF NOT EXISTS sqlly_retry".to_string(),
        "DROP TABLE IF EXISTS sqlly_retry.t".to_string(),
        "CREATE TABLE sqlly_retry.t (n int)".to_string(),
        "DROP PROCEDURE IF EXISTS sqlly_retry.write_then_fail".to_string(),
        "CREATE PROCEDURE sqlly_retry.write_then_fail() BEGIN \
           INSERT INTO sqlly_retry.t VALUES (2); \
           SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'after the write'; \
         END"
        .to_string(),
        "DROP USER IF EXISTS 'sqlly_retry_u'@'%'".to_string(),
        "DROP ROLE IF EXISTS 'sqlly_retry_reader', 'sqlly_retry_writer'".to_string(),
        "CREATE ROLE 'sqlly_retry_reader', 'sqlly_retry_writer'".to_string(),
        "GRANT SELECT ON sqlly_retry.* TO 'sqlly_retry_reader'".to_string(),
        "GRANT SELECT, INSERT ON sqlly_retry.* TO 'sqlly_retry_writer'".to_string(),
        format!("CREATE USER 'sqlly_retry_u'@'%' IDENTIFIED BY '{password}'"),
        "GRANT 'sqlly_retry_reader', 'sqlly_retry_writer' TO 'sqlly_retry_u'@'%'".to_string(),
        "SET DEFAULT ROLE 'sqlly_retry_writer' TO 'sqlly_retry_u'@'%'".to_string(),
    ] {
        ok(&executor, &admin, "setup", &statement).await;
    }
    let mut user = ConnectionProfile::sql_login(
        "stale-retry-live-user",
        admin.server.clone(),
        "sqlly_retry_u",
        SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_RETRY_MYSQL_PASSWORD".into(),
        },
    );
    user.port = admin.port;
    user.database = Some("sqlly_retry".into());
    user.database_type = DatabaseType::MySql;
    user.encrypt = false;
    user.trust_server_certificate = true;

    // The lane drops to the reader role; the INSERT the server refuses must
    // not come back as success from a fresh connection on the default
    // (writer) role.
    ok(&executor, &user, "tab", "SET ROLE 'sqlly_retry_reader'").await;
    let denied = run(&executor, &user, "tab", "INSERT INTO t VALUES (1)").await;
    assert!(denied.is_err(), "the INSERT must stay denied: {denied:?}");
    assert_eq!(
        scalar(
            &executor,
            &admin,
            "check",
            "SELECT COUNT(*) FROM sqlly_retry.t"
        )
        .await,
        "0"
    );

    // The procedure's INSERT commits before its SIGNAL; the error packet is
    // the server's only answer, so the run has no event. It must not run
    // twice.
    let failed = run(&executor, &admin, "tab-admin", "SELECT 1").await;
    assert!(failed.is_ok());
    let failed = run(
        &executor,
        &admin,
        "tab-admin",
        "CALL sqlly_retry.write_then_fail()",
    )
    .await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(
        scalar(
            &executor,
            &admin,
            "check",
            "SELECT COUNT(*) FROM sqlly_retry.t"
        )
        .await,
        "1"
    );

    let id = scalar(&executor, &user, "tab", "SELECT CONNECTION_ID()").await;
    ok(&executor, &admin, "admin", &format!("KILL CONNECTION {id}")).await;
    settle().await;
    let fresh = scalar(&executor, &user, "tab", "SELECT CONNECTION_ID()").await;
    assert_ne!(id, fresh, "the killed connection was replaced");

    for statement in [
        "DROP USER IF EXISTS 'sqlly_retry_u'@'%'",
        "DROP ROLE IF EXISTS 'sqlly_retry_reader', 'sqlly_retry_writer'",
        "DROP DATABASE sqlly_retry",
    ] {
        ok(&executor, &admin, "setup", statement).await;
    }
}

/// A manual-transaction tab keeps its transaction when the server refuses a
/// statement on it: MySQL answers a failing first statement with an error
/// packet and no event, which used to be read as a dead connection and
/// threw away the open transaction (and its uncommitted work).
#[tokio::test]
async fn mysql_manual_transaction_survives_a_refused_statement() {
    let Some(mut admin) = profile("MYSQL", DatabaseType::MySql, None) else {
        return;
    };
    let executor = DefaultQueryExecutor::new();
    for statement in [
        "CREATE DATABASE IF NOT EXISTS sqlly_retry_tx",
        "DROP TABLE IF EXISTS sqlly_retry_tx.t",
        "CREATE TABLE sqlly_retry_tx.t (n int)",
    ] {
        ok(&executor, &admin, "setup", statement).await;
    }
    admin.database = Some("sqlly_retry_tx".into());
    let tab = "manual-tab";
    executor
        .begin_manual_transaction(&admin, tab)
        .await
        .expect("begin");
    ok(&executor, &admin, tab, "INSERT INTO t VALUES (1)").await;
    let refused = run(
        &executor,
        &admin,
        tab,
        "INSERT INTO sqlly_no_such_table VALUES (1)",
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(
        matches!(
            executor.manual_transaction_state(&admin, tab),
            Some(ManualTxState::Open { .. })
        ),
        "a server error must not drop the transaction"
    );
    assert_eq!(
        scalar(&executor, &admin, tab, "SELECT COUNT(*) FROM t").await,
        "1"
    );
    executor
        .end_manual_transaction(&admin, tab, TransactionEnd::Rollback)
        .await
        .expect("rollback");
    assert_eq!(
        scalar(&executor, &admin, "check", "SELECT COUNT(*) FROM t").await,
        "0",
        "the rollback undid the uncommitted row"
    );
    ok(&executor, &admin, "setup", "DROP DATABASE sqlly_retry_tx").await;
}
