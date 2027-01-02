//! The Security Simulator's live read on PostgreSQL: what it does to the
//! server, and how it ends when it fails, is cancelled, runs out of time or
//! loses its connection.
//!
//! The tests against a server need `SQLLY_SECSIM_LIVE=1` and
//! `SQLLY_SECSIM_PG_SERVER`, `_PORT`, `_USER` (a superuser) and `_PASSWORD`.
//! They own the database `secsim_read` and the roles `ssread_*`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::security_simulator::probes::execute_authorized_probe;
use sqlly_services::security_simulator::{
    AccessRequest, CancelToken, DataOutcome, NativeId, Outcome, ProbeApproval, ProbeError,
    ProbeExecutionResult, ProbeKind, ScopeId, SecuritySnapshot, adapter_for,
};
use sqlly_services::{DefaultQueryExecutor, QueryEvent, QueryExecutor};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DB: &str = "secsim_read";

fn profile(server: &str, port: u16, user: &str, secret: SecretRef) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login("secsim-read", server, user, secret);
    profile.port = port;
    profile.database_type = DatabaseType::Postgres;
    profile.encrypt = false;
    profile.trust_server_certificate = true;
    profile
}

fn live_profile() -> Option<ConnectionProfile> {
    let var = |name: &str| std::env::var(format!("SQLLY_SECSIM_PG_{name}")).ok();
    if std::env::var("SQLLY_SECSIM_LIVE").ok().as_deref() != Some("1") {
        return None;
    }
    var("PASSWORD")?;
    let secret = SecretRef {
        provider: SecretProvider::Environment,
        key: "SQLLY_SECSIM_PG_PASSWORD".into(),
    };
    Some(profile(
        &var("SERVER")?,
        var("PORT")?.parse().ok()?,
        &var("USER")?,
        secret,
    ))
}

/// Runs `sql` in the tab `lane` and returns all rows.
async fn run(
    queries: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    lane: &str,
    sql: &str,
) -> Result<Vec<Vec<String>>, String> {
    let mut handle = queries
        .execute_in_session(profile, Some(lane), sql, 64)
        .await
        .map_err(|e| e.to_string())?;
    let (mut all, mut error) = (Vec::new(), None);
    while let Some(event) = handle.events.recv().await {
        match event {
            QueryEvent::Rows { rows, .. } => {
                all.extend(rows.iter().map(|row| {
                    row.iter()
                        .map(|cell| match cell {
                            CellValue::String(s) => s.to_string(),
                            CellValue::I64(n) => n.to_string(),
                            CellValue::Null => String::new(),
                            other => format!("{other:?}"),
                        })
                        .collect::<Vec<_>>()
                }));
            }
            QueryEvent::Error { message } => error = Some(message),
            _ => {}
        }
    }
    error.map_or(Ok(all), Err)
}

async fn read(
    queries: &DefaultQueryExecutor,
    profile: &ConnectionProfile,
    role: &str,
    table: &str,
    cancel: &CancelToken,
) -> Result<ProbeExecutionResult, ProbeError> {
    let id = profile.id.0.to_string();
    let mut snapshot = SecuritySnapshot::empty(
        "s",
        id.clone(),
        "c",
        DatabaseType::Postgres,
        ScopeId::database(id, DB),
    );
    snapshot.collector_identity = "postgres".into();
    let mut request = AccessRequest::new(NativeId::new(role), NativeId::new(table), "SELECT");
    if role != "postgres" {
        request
            .session
            .attributes
            .insert("app.tenant".into(), "a".into());
    }
    execute_authorized_probe(
        adapter_for(DatabaseType::Postgres).as_ref(),
        queries,
        profile,
        &snapshot,
        &request,
        ProbeKind::BoundedRead,
        &ProbeApproval {
            approved_by_user: true,
            allow_impersonation: true,
            isolated_sandbox_confirmed_for_writes: false,
            is_production_connection: false,
        },
        None,
        cancel,
    )
    .await
}

const SETUP: &str = "
CREATE ROLE ssread_reader;
CREATE ROLE ssread_other;
CREATE SCHEMA app;
GRANT USAGE ON SCHEMA app TO ssread_reader, ssread_other;
CREATE TABLE app.log (id int);
GRANT INSERT, SELECT ON app.log TO ssread_reader;
CREATE FUNCTION app.noted() RETURNS boolean LANGUAGE plpgsql AS
  'BEGIN INSERT INTO app.log VALUES (1); RETURN true; END';
CREATE FUNCTION app.slow() RETURNS boolean LANGUAGE plpgsql AS
  'BEGIN PERFORM pg_sleep(60); RETURN true; END';
CREATE VIEW app.noting_view AS SELECT id FROM app.log WHERE false UNION ALL SELECT 1 WHERE app.noted();
CREATE TABLE app.plain (tenant text);
CREATE TABLE app.noting (tenant text);
CREATE TABLE app.slowly (tenant text);
CREATE TABLE app.pausing (tenant text);
CREATE TABLE app.checked (tenant text);
INSERT INTO app.plain VALUES ('a'), ('b');
INSERT INTO app.noting VALUES ('a');
INSERT INTO app.slowly VALUES ('a');
INSERT INTO app.pausing VALUES ('a');
ALTER TABLE app.pausing ENABLE ROW LEVEL SECURITY;
GRANT SELECT ON app.pausing TO ssread_reader;
CREATE FUNCTION app.pause() RETURNS boolean LANGUAGE plpgsql AS
  'BEGIN PERFORM pg_sleep(3); RETURN true; END';
CREATE POLICY p ON app.pausing USING (app.pause());
INSERT INTO app.checked VALUES ('a');
GRANT SELECT ON app.plain, app.noting, app.slowly, app.checked TO ssread_reader;
ALTER TABLE app.plain ENABLE ROW LEVEL SECURITY;
ALTER TABLE app.noting ENABLE ROW LEVEL SECURITY;
ALTER TABLE app.slowly ENABLE ROW LEVEL SECURITY;
ALTER TABLE app.checked ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON app.plain USING (tenant = current_setting('app.tenant'));
CREATE POLICY p ON app.noting USING (app.noted());
CREATE POLICY p ON app.slowly USING (app.slow());
CREATE POLICY p ON app.checked WITH CHECK (tenant = 'a');
";

const WHO: &str = "SELECT current_user::text, coalesce(current_setting('app.tenant', true), ''), \
                   current_setting('transaction_read_only'), pg_backend_pid()::text";
/// Sessions of this database that hold a transaction or still run a read.
const LEFT: &str = "SELECT count(*)::text FROM pg_stat_activity WHERE datname = 'secsim_read' \
                    AND pid <> pg_backend_pid() AND backend_type = 'client backend' \
                    AND state <> 'idle'";
const SLOW: &str = "FROM pg_stat_activity WHERE datname = 'secsim_read' \
                    AND pid <> pg_backend_pid() AND query LIKE '%slowly%' AND state = 'active'";

#[tokio::test(flavor = "multi_thread")]
async fn a_live_read_ends_cleanly_on_every_way_out() {
    let Some(mut admin) = live_profile() else {
        eprintln!("skipped: no PostgreSQL server given");
        return;
    };
    let queries = Arc::new(DefaultQueryExecutor::new());
    for sql in [
        "DROP DATABASE IF EXISTS secsim_read WITH (FORCE)",
        "DROP ROLE IF EXISTS ssread_reader, ssread_other",
        "CREATE DATABASE secsim_read",
    ] {
        run(&queries, &admin, "setup", sql).await.expect(sql);
    }
    let server = admin.clone();
    admin.database = Some(DB.into());
    run(&queries, &admin, "setup", SETUP).await.expect("setup");

    let before = run(&queries, &admin, "tab", WHO).await.expect("who");
    assert_eq!(before[0][1..3], ["", "off"], "{before:?}");
    // After each read: the tab is the same session with its own role, and no
    // other session holds a transaction.
    let unchanged = async |step: &str| {
        let now = run(&queries, &admin, "tab", WHO).await.expect("who");
        assert_eq!(now, before, "{step}");
        for _ in 0..50 {
            if run(&queries, &admin, "tab", LEFT).await.expect("left")[0][0] == "0" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{step}: a session still holds a transaction");
    };
    let go = CancelToken::new();

    let seen = read(&queries, &admin, "ssread_reader", "app.plain", &go)
        .await
        .expect("read");
    assert_eq!(seen.authorization_outcome, Outcome::Allowed);
    assert_eq!(seen.row_outcome, DataOutcome::FilteredRows);
    assert_eq!(seen.observed_row_count, 1);
    unchanged("a read").await;

    let none = read(&queries, &admin, "ssread_reader", "app.checked", &go)
        .await
        .expect("read");
    assert_eq!(none.row_outcome, DataOutcome::NoRows);
    unchanged("no rows").await;

    // The same text on a session that is kept.
    let text = seen.plan.statements.join(";\n");
    run(&queries, &admin, "tab", &text).await.expect("text");
    unchanged("a kept session").await;

    // Refused in the middle.
    let denied = read(&queries, &admin, "ssread_other", "app.plain", &go)
        .await
        .expect("an answer");
    assert_eq!(denied.authorization_outcome, Outcome::Denied);
    unchanged("refused").await;
    match read(&queries, &admin, "ssread_nobody", "app.plain", &go).await {
        Err(ProbeError::ExecutionFailed { detail }) => {
            assert!(detail.contains("ssread_nobody"), "{detail}")
        }
        other => panic!("no such role: {other:?}"),
    }
    unchanged("no such role").await;
    match read(&queries, &admin, "ssread_reader", "app.noting", &go).await {
        Err(ProbeError::ExecutionFailed { detail }) => {
            assert!(detail.contains("read-only transaction"), "{detail}")
        }
        other => panic!("expected the server's refusal: {other:?}"),
    }
    let kept = run(
        &queries,
        &admin,
        "tab",
        "SELECT count(*)::text FROM app.log",
    )
    .await
    .expect("log");
    assert_eq!(kept[0][0], "0");
    unchanged("refused by the server").await;

    // Also where the connection wraps every text, lets only SELECT through,
    // or runs everything in the server's read-only mode.
    let strict = |wrap: bool, selects: bool, mode: bool| {
        let mut strict = admin.clone();
        strict.auto_wrap_rollback = wrap;
        strict.block_all_but_select = selects;
        strict.enforce_read_only = mode;
        strict
    };
    let count = "SELECT count(*)::text FROM app.log";
    let wrapped = strict(true, false, false);
    let seen = read(&queries, &wrapped, "ssread_reader", "app.plain", &go)
        .await
        .expect("a wrapped read");
    assert_eq!(seen.observed_row_count, 1);
    match read(&queries, &wrapped, "ssread_reader", "app.noting", &go).await {
        Err(ProbeError::ExecutionFailed { detail }) => {
            assert!(detail.contains("read-only transaction"), "{detail}")
        }
        other => panic!("expected the server's refusal: {other:?}"),
    }
    unchanged("a wrapped read").await;
    for strict in [
        strict(false, true, false),
        strict(true, true, false),
        strict(false, false, true),
        strict(true, true, true),
    ] {
        // The setting does not let the role be taken on, and that says
        // nothing about what the role may read.
        match read(&queries, &strict, "ssread_reader", "app.plain", &go).await {
            Err(ProbeError::Unsupported { .. }) => {}
            other => panic!("expected the refusal of the connection: {other:?}"),
        }
        let own = read(&queries, &strict, "postgres", "app.plain", &go)
            .await
            .expect("a read as the connection's own role");
        assert_eq!(own.observed_row_count, 1);
        match read(&queries, &strict, "postgres", "app.noting_view", &go).await {
            Err(ProbeError::ExecutionFailed { detail }) => {
                assert!(detail.contains("read-only transaction"), "{detail}")
            }
            other => panic!("expected the server's refusal: {other:?}"),
        }
        unchanged("a stricter connection").await;
    }
    let kept = run(&queries, &admin, "tab", count).await.expect("log");
    assert_eq!(kept[0][0], "0");
    unchanged("the strictest connection").await;

    // Out of time.
    match read(&queries, &admin, "ssread_reader", "app.slowly", &go).await {
        Err(ProbeError::TimedOut { .. }) => {}
        other => panic!("expected the time limit: {other:?}"),
    }
    unchanged("out of time").await;

    // Dropped halfway, then the connection ended by the server.
    for lost in [false, true] {
        let (q, p) = (queries.clone(), admin.clone());
        let slow = tokio::spawn(async move {
            read(&q, &p, "ssread_reader", "app.slowly", &CancelToken::new()).await
        });
        let count = format!("SELECT count(*)::text {SLOW}");
        for _ in 0..40 {
            if run(&queries, &admin, "tab", &count).await.expect("active")[0][0] == "1" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if lost {
            let end = format!("SELECT pg_terminate_backend(pid)::text {SLOW}");
            let ended = run(&queries, &admin, "tab", &end).await.expect("end");
            assert_eq!(ended.len(), 1, "one read was running");
            match slow.await.expect("task") {
                Err(ProbeError::ExecutionFailed { .. }) => {}
                other => panic!("expected a lost connection: {other:?}"),
            }
        } else {
            slow.abort();
            let _ = slow.await;
            let end = format!("SELECT pg_cancel_backend(pid)::text {SLOW}");
            run(&queries, &admin, "tab", &end).await.expect("end");
        }
        unchanged(if lost { "lost" } else { "dropped" }).await;
    }

    // Cancelled while the server works on it.
    let stop = CancelToken::new();
    let later = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let running = "SELECT count(*)::text FROM pg_stat_activity WHERE datname = 'secsim_read' \
                       AND pid <> pg_backend_pid() AND query LIKE '%pausing%' AND state = 'active'";
        let running = run(&queries, &admin, "tab", running).await.expect("active");
        assert_eq!(running[0][0], "1");
        stop.cancel();
    };
    let (stopped, ()) = tokio::join!(
        read(&queries, &admin, "ssread_reader", "app.pausing", &stop),
        later
    );
    match stopped {
        Err(ProbeError::Cancelled) => {}
        other => panic!("expected a cancel: {other:?}"),
    }
    unchanged("cancelled while running").await;

    // Cancelled by the person.
    let stop = CancelToken::new();
    stop.cancel();
    match read(&queries, &admin, "ssread_reader", "app.plain", &stop).await {
        Err(ProbeError::Cancelled) => {}
        other => panic!("expected a cancel: {other:?}"),
    }
    unchanged("cancelled").await;

    for sql in [
        "DROP DATABASE secsim_read WITH (FORCE)",
        "DROP ROLE ssread_reader, ssread_other",
    ] {
        run(&queries, &server, "setup", sql).await.expect(sql);
    }
}

/// A server that speaks the protocol and refuses the first statement.
#[tokio::test]
async fn a_server_that_refuses_the_transaction_runs_nothing() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let port = listener.local_addr().expect("address").port();
    let texts = Arc::new(Mutex::new(Vec::<String>::new()));
    let heard = texts.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let heard = heard.clone();
            tokio::spawn(async move {
                let message = |kind: u8, body: &[u8]| {
                    let mut out = vec![kind];
                    out.extend((body.len() as u32 + 4).to_be_bytes());
                    out.extend(body);
                    out
                };
                let size = socket.read_u32().await.unwrap_or(4) as usize;
                let mut start = vec![0; size.saturating_sub(4)];
                if socket.read_exact(&mut start).await.is_err() {
                    return;
                }
                let mut hello = message(b'R', &0u32.to_be_bytes());
                hello.extend(message(b'S', b"server_version\x0016.0\0"));
                hello.extend(message(b'S', b"client_encoding\0UTF8\0"));
                hello.extend(message(b'K', &[0, 0, 0, 1, 0, 0, 0, 2]));
                hello.extend(message(b'Z', b"I"));
                if socket.write_all(&hello).await.is_err() {
                    return;
                }
                while let (Ok(kind), Ok(size)) = (socket.read_u8().await, socket.read_u32().await) {
                    let mut body = vec![0; (size as usize).saturating_sub(4)];
                    if socket.read_exact(&mut body).await.is_err() || kind != b'Q' {
                        return;
                    }
                    body.pop();
                    heard
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&body).into_owned());
                    let mut answer = message(
                        b'E',
                        b"SERROR\0VERROR\0C0A000\0MBEGIN READ ONLY is not supported here\0\0",
                    );
                    answer.extend(message(b'Z', b"I"));
                    if socket.write_all(&answer).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let mut admin = profile(
        "127.0.0.1",
        port,
        "postgres",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "made-up".into(),
        },
    );
    admin.database = Some(DB.into());
    let queries = DefaultQueryExecutor::new();
    match read(&queries, &admin, "reader", "app.plain", &CancelToken::new()).await {
        Err(ProbeError::ExecutionFailed { detail }) => assert!(
            detail.contains("BEGIN READ ONLY is not supported here"),
            "{detail}"
        ),
        other => panic!("expected the server's refusal: {other:?}"),
    }
    // The table is only ever named in a text that opens the transaction first.
    let texts = texts.lock().unwrap().clone();
    let reads: Vec<_> = texts.iter().filter(|t| t.contains("plain")).collect();
    assert_eq!(reads.len(), 1, "{texts:?}");
    assert!(reads[0].starts_with("BEGIN READ ONLY;\n"), "{texts:?}");
    assert!(
        !texts.iter().any(|t| t.starts_with("SET ROLE")),
        "{texts:?}"
    );
    server.abort();
}
