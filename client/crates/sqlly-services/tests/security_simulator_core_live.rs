//! Live SQL Server check of Security Simulator probe isolation: impersonated probes run on an
//! ephemeral lane, cleanup runs as its own step, a failing EXECUTE AS still returns cleanly, and
//! the caller's identity on an ordinary lane is unchanged afterwards.
//!
//! Skips unless `SQLLY_SECSIM_LIVE=1` and `SQLLY_SECSIM_CORE_MSSQL_PORT` (plus
//! `SQLLY_SECSIM_CORE_MSSQL_PASSWORD`) point at a disposable SQL Server whose `sa` may create a
//! database. Never point it at a shared server.

use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::security_simulator::*;
use sqlly_services::{DefaultQueryExecutor, QueryEvent, QueryExecutor};

fn live_profile() -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_SECSIM_LIVE").ok().as_deref() != Some("1") {
        return None;
    }
    let port: u16 = std::env::var("SQLLY_SECSIM_CORE_MSSQL_PORT")
        .ok()?
        .parse()
        .ok()?;
    let password = std::env::var("SQLLY_SECSIM_CORE_MSSQL_PASSWORD").ok()?;
    let mut profile = ConnectionProfile::sql_login(
        "secsim-core-live",
        "127.0.0.1",
        "sa",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: password,
        },
    );
    profile.database_type = DatabaseType::SqlServer;
    profile.port = port;
    profile.trust_server_certificate = true;
    Some(profile)
}

async fn run(exec: &DefaultQueryExecutor, profile: &ConnectionProfile, sql: &str) -> Vec<String> {
    let mut handle = exec.execute(profile, sql, 100).await.expect("execute");
    let mut cells = Vec::new();
    while let Some(ev) = handle.events.recv().await {
        match ev {
            QueryEvent::Rows { rows, .. } => {
                for r in rows {
                    cells.extend(r.iter().map(|c| format!("{c:?}")));
                }
            }
            QueryEvent::Error { message } => panic!("{sql}: {message}"),
            QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }
    cells
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlserver_probe_isolation_and_cleanup() {
    let Some(mut profile) = live_profile() else {
        eprintln!("skipping: SQLLY_SECSIM_LIVE / SQLLY_SECSIM_CORE_MSSQL_* not set");
        return;
    };
    let exec = DefaultQueryExecutor::new();
    run(
        &exec,
        &profile,
        "IF DB_ID('secsim_core_live') IS NULL CREATE DATABASE secsim_core_live",
    )
    .await;
    profile.database = Some("secsim_core_live".to_string());
    run(
        &exec,
        &profile,
        "IF USER_ID('probe_alice') IS NULL CREATE USER probe_alice WITHOUT LOGIN;
         IF USER_ID('probe_bob') IS NULL CREATE USER probe_bob WITHOUT LOGIN;
         IF OBJECT_ID('dbo.probe_t') IS NULL CREATE TABLE dbo.probe_t (id int);
         GRANT SELECT ON dbo.probe_t TO probe_alice;",
    )
    .await;

    let mut snap = SecuritySnapshot::empty(
        "live",
        profile.id.0.to_string(),
        "live",
        DatabaseType::SqlServer,
        ScopeId::database(profile.id.0.to_string(), "secsim_core_live"),
    );
    snap.collector_identity = "sa".to_string();
    let adapter = adapter_for(DatabaseType::SqlServer);
    let approval = ProbeApproval {
        approved_by_user: true,
        allow_impersonation: true,
        isolated_sandbox_confirmed_for_writes: false,
        is_production_connection: false,
    };
    let probe = |principal: &'static str| {
        let snap = snap.clone();
        let adapter = adapter.as_ref();
        let exec = &exec;
        let profile = &profile;
        let approval = &approval;
        async move {
            execute_authorized_probe(
                adapter,
                exec,
                profile,
                &snap,
                &AccessRequest::new(principal, "dbo.probe_t", "SELECT"),
                ProbeKind::BoundedRead,
                approval,
                None,
                &CancelToken::new(),
            )
            .await
        }
    };

    let alice = probe("probe_alice").await.expect("alice probe");
    assert_eq!(alice.authorization_outcome, Outcome::Allowed);
    assert!(alice.audit.ephemeral_lane.starts_with(PROBE_LANE_PREFIX));

    let bob = probe("probe_bob").await.expect("bob probe");
    assert_eq!(bob.authorization_outcome, Outcome::Denied);

    match probe("probe_ghost").await {
        Err(ProbeError::ExecutionFailed { detail }) => {
            eprintln!("ghost impersonation failed as expected: {detail}")
        }
        other => panic!("EXECUTE AS a missing user must fail cleanly, got {other:?}"),
    }

    // Nothing impersonated leaked into an ordinary lane.
    let who = run(&exec, &profile, "SELECT SUSER_SNAME(), USER_NAME()").await;
    eprintln!("identity after probes: {who:?}");
    assert!(who[0].contains("sa") && who[1].contains("dbo"), "{who:?}");
}
