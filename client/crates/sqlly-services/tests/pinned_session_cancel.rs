//! What becomes of a session kept for a transaction when the statement that
//! holds it is cancelled. SQLite stands in for the servers: the session is
//! kept the same way for every engine.

use std::time::Duration;

use sqlly_core::{ConnectionProfile, DatabaseType, SecretRef};
use sqlly_services::DefaultQueryExecutor;
use sqlly_services::query::{ManualTxState, QueryEvent, QueryExecutor};

const ENDLESS: &str =
    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT COUNT(*) FROM n";

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_statement_does_not_leave_its_session_running_forever() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut profile = ConnectionProfile::sql_login(
        "t",
        dir.path().join("a.db").to_string_lossy(),
        "",
        SecretRef::empty_in_memory(),
    );
    profile.database_type = DatabaseType::Sqlite;
    let queries = DefaultQueryExecutor::new();
    assert!(
        queries
            .open_script_session(&profile, "tab", true)
            .await
            .expect("opens")
    );
    let mut running = queries
        .execute_in_session(&profile, Some("tab"), ENDLESS, 16)
        .await
        .expect("starts");
    let state = || queries.manual_transaction_state(&profile, "tab");
    let wait_for = async |wanted: fn(Option<ManualTxState>) -> bool| {
        for _ in 0..200 {
            if wanted(state()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("still {:?}", state());
    };
    wait_for(|state| matches!(state, Some(ManualTxState::Busy { .. }))).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    queries.cancel(&running.task_id).await.expect("cancels");
    // A statement that ends before the producer is stopped gives its session
    // back. Otherwise the session goes with it.
    wait_for(|state| !matches!(state, Some(ManualTxState::Busy { .. }))).await;
    let mut last = None;
    while let Some(event) = running.events.recv().await {
        last = Some(event);
    }
    assert!(
        matches!(last, Some(QueryEvent::Cancelled | QueryEvent::Error { .. })),
        "{last:?}"
    );
}

/// A run meant for a transaction that is not there must not be given another
/// connection, where it would be committed at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_without_its_transaction_reaches_no_server() {
    for db in [
        sqlly_core::DatabaseType::MySql,
        sqlly_core::DatabaseType::Postgres,
        sqlly_core::DatabaseType::SqlServer,
    ] {
        let mut profile = sqlly_core::ConnectionProfile::sql_login(
            "t",
            "127.0.0.1",
            "u",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.port = 1;
        profile.database_type = db;
        let queries = sqlly_services::DefaultQueryExecutor::new();
        let session = sqlly_services::query::transaction_session("tab-1");
        let mut events = queries
            .execute_in_session(&profile, Some(&session), "INSERT INTO t VALUES (1)", 1)
            .await
            .expect("starts")
            .events;
        let mut error = String::new();
        while let Some(event) = events.recv().await {
            if let QueryEvent::Error { message } = event {
                error = message;
            }
        }
        assert!(error.contains("has already ended"), "{db:?}: {error}");
    }
}
