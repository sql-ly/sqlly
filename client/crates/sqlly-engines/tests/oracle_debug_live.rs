//! The PL/SQL debugger against a real server.
//!
//! Opt-in: every test skips unless `SQLLY_ORACLE_SERVER`,
//! `SQLLY_ORACLE_DEBUG_USER` and `SQLLY_ORACLE_DEBUG_PASSWORD` are set.
//! `SQLLY_ORACLE_PORT` (1521) and `SQLLY_ORACLE_SERVICE` (`FREEPDB1`) are
//! optional. The user needs CREATE SESSION, CREATE PROCEDURE and DEBUG CONNECT
//! SESSION. Each test creates one `SQLLY_LIVE_…` procedure and drops it.

use std::time::Duration;

use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};
use sqlly_engines::oracle::debug::{
    Breakpoint, DebugEvent, DebugLaunch, DebugValue, PlsqlDebugger, Step, VariableRef,
    load_debug_source,
};
use sqlly_engines::oracle::{OracleClient, open_client, query_rows_on_client};
use sqlly_lang::sqlmodel::DatabaseType;
use tokio::sync::mpsc::UnboundedReceiver;

fn profile() -> Option<ConnectionProfile> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let mut p = ConnectionProfile::sql_login(
        "oracle-debug",
        var("SQLLY_ORACLE_SERVER")?,
        var("SQLLY_ORACLE_DEBUG_USER")?,
        SecretRef {
            provider: SecretProvider::InMemory,
            key: var("SQLLY_ORACLE_DEBUG_PASSWORD")?,
        },
    );
    p.port = var("SQLLY_ORACLE_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1521);
    p.database = Some(var("SQLLY_ORACLE_SERVICE").unwrap_or_else(|| "FREEPDB1".into()));
    p.database_type = DatabaseType::Oracle;
    Some(p)
}

async fn run(client: &OracleClient, sql: &str) {
    if let Err(error) = query_rows_on_client(client, sql, &[]).await {
        panic!("{sql}: {error}");
    }
}

async fn next(events: &mut UnboundedReceiver<DebugEvent>) -> DebugEvent {
    tokio::time::timeout(Duration::from_secs(30), events.recv())
        .await
        .expect("the debugger answers in time")
        .expect("the debugger is still there")
}

/// Whether the debugger says `program` ended its own transaction.
async fn ended_its_transaction(profile: &ConnectionProfile, program: &str) -> bool {
    let launch = DebugLaunch {
        program: program.into(),
        breakpoints: Vec::new(),
        stop_at_start: false,
        stop_on_exception: false,
    };
    let (debugger, mut events) = PlsqlDebugger::start(profile, launch).await.unwrap();
    loop {
        match next(&mut events).await {
            DebugEvent::Ended { .. } => debugger.finish(false),
            DebugEvent::Closed {
                transaction_ended, ..
            } => return transaction_ended,
            DebugEvent::Lost(message) => panic!("{message:?}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn dates_come_back_whole() {
    let Some(profile) = profile() else {
        return eprintln!("skipping: SQLLY_ORACLE_DEBUG_* not set");
    };
    const NAME: &str = "SQLLY_LIVE_DATES";
    let client = open_client(&profile).await.unwrap();
    run(
        &client,
        &format!(
            "CREATE OR REPLACE PROCEDURE {NAME} IS\n\
             two DATE := TO_DATE('2026-12-24 13:45:59', 'YYYY-MM-DD HH24:MI:SS');\n\
             one DATE := TO_DATE('2026-01-05', 'YYYY-MM-DD');\n\
             bc DATE := TO_DATE('-0044-03-15 09:08:07', 'SYYYY-MM-DD HH24:MI:SS');\n\
             n NUMBER := 7;\n\
             BEGIN\n\
             n := n + 1;\n\
             n := n + 1;\n\
             END;"
        ),
    )
    .await;
    run(&client, &format!("ALTER PROCEDURE {NAME} COMPILE DEBUG")).await;
    let source = load_debug_source(&profile, None, NAME).await.unwrap();
    let launch = DebugLaunch {
        program: format!("BEGIN {NAME}; END;"),
        breakpoints: vec![Breakpoint {
            unit: source[0].unit.clone(),
            line: 7,
        }],
        stop_at_start: false,
        stop_on_exception: false,
    };
    let (debugger, mut events) = PlsqlDebugger::start(&profile, launch).await.unwrap();
    let stop = loop {
        match next(&mut events).await {
            DebugEvent::Stopped(stop) => break stop,
            DebugEvent::Lost(message) => panic!("{message:?}"),
            DebugEvent::Ended { end, .. } => panic!("never stopped: {end:?}"),
            _ => {}
        }
    };
    let names = ["TWO", "ONE", "BC", "N"].map(|name| VariableRef {
        name: name.into(),
        package: None,
    });
    let values = debugger.values(&stop.frames[0], names.to_vec()).await;
    debugger.step(Step::Run);
    while !matches!(next(&mut events).await, DebugEvent::Ended { .. }) {}
    debugger.finish(false);
    while !matches!(next(&mut events).await, DebugEvent::Closed { .. }) {}
    run(&client, &format!("DROP PROCEDURE {NAME}")).await;
    let text = |text: &str| DebugValue::Text {
        text: text.into(),
        truncated: false,
    };
    assert_eq!(
        values,
        [
            text("2026-12-24 13:45:59"),
            text("2026-01-05 00:00:00"),
            text("-0044-03-15 09:08:07"),
            text("7"),
        ]
    );
}

/// `SET TRANSACTION` begins the program's transaction, it does not end one.
#[tokio::test]
async fn only_a_transaction_that_ended_is_reported_as_ended() {
    let Some(profile) = profile() else {
        return eprintln!("skipping: SQLLY_ORACLE_DEBUG_* not set");
    };
    for (program, ended) in [
        ("BEGIN NULL; END;", false),
        ("BEGIN SET TRANSACTION READ ONLY; END;", false),
        (
            "BEGIN SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; END;",
            false,
        ),
        ("BEGIN SET TRANSACTION NAME 'sqlly live'; END;", false),
        ("BEGIN SAVEPOINT a; ROLLBACK TO a; END;", false),
        ("BEGIN COMMIT; END;", true),
        ("BEGIN ROLLBACK; END;", true),
        ("BEGIN COMMIT; SET TRANSACTION READ ONLY; END;", true),
    ] {
        assert_eq!(
            ended_its_transaction(&profile, program).await,
            ended,
            "{program}"
        );
    }
}
