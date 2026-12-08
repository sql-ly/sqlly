//! Live proof that the PostgreSQL Security Simulator discovers view dependencies and models
//! indirect reads the way the engine does: a plain view reads its base relations with its
//! owner's privileges (and the owner's RLS exemption), a `security_invoker` view (PG 15+) with
//! the caller's, and nested views chain through each owner.
//!
//! Skips unless `SQLLY_SECSIM_LIVE=1` and `SQLLY_SECSIM_PG_SERVER`, `_PORT`, `_USER` (a
//! superuser) and `_PASSWORD` are set. Owns the `secsim_polish` database and `sspol_*` roles,
//! which it drops and recreates.

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::security_simulator::{
    AccessRequest, CancelToken, DataOutcome, DiscoveryScope, NativeId, Outcome, SecuritySnapshot,
    adapter_for,
};
use sqlly_services::{QueryEvent, Services};

const DB: &str = "secsim_polish";
const ROLES: &[&str] = &[
    "sspol_viewer",
    "sspol_viewer2",
    "sspol_owner",
    "sspol_owner2",
    "sspol_noperm",
];

fn env_profile(database: &str, user_override: Option<&str>) -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_SECSIM_LIVE").ok().as_deref() != Some("1") {
        return None;
    }
    let server = std::env::var("SQLLY_SECSIM_PG_SERVER").ok()?;
    let user = match user_override {
        Some(u) => u.to_string(),
        None => std::env::var("SQLLY_SECSIM_PG_USER").ok()?,
    };
    std::env::var("SQLLY_SECSIM_PG_PASSWORD").ok()?;
    let mut p = ConnectionProfile::sql_login(
        "secsim-polish-live",
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_SECSIM_PG_PASSWORD".to_string(),
        },
    );
    p.port = std::env::var("SQLLY_SECSIM_PG_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5432);
    p.database = Some(database.to_string());
    p.database_type = DatabaseType::Postgres;
    p.encrypt = false;
    p.trust_server_certificate = true;
    Some(p)
}

async fn run(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
) -> Result<Vec<Vec<CellValue>>, String> {
    let mut handle = services
        .queries
        .execute(profile, sql, 256)
        .await
        .map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    let mut error = None;
    while let Some(event) = handle.events.recv().await {
        match event {
            QueryEvent::Rows { rows: batch, .. } => rows.extend(batch),
            QueryEvent::Error { message } => error = Some(message),
            _ => {}
        }
    }
    match error {
        Some(message) => Err(message),
        None => Ok(rows),
    }
}

async fn exec(services: &Services, profile: &ConnectionProfile, sql: &str) {
    if let Err(e) = run(services, profile, sql).await {
        panic!("setup statement failed: {e}\n{sql}");
    }
}

fn count(rows: &[Vec<CellValue>]) -> i64 {
    match rows.first().and_then(|r| r.first()) {
        Some(CellValue::I64(n)) => *n,
        other => panic!("expected a count, got {other:?}"),
    }
}

async fn discover(services: &Services, profile: &ConnectionProfile) -> SecuritySnapshot {
    adapter_for(DatabaseType::Postgres)
        .discover(
            &*services.queries,
            profile,
            &DiscoveryScope::for_profile(profile),
            &CancelToken::new(),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_view_dependencies_match_engine() {
    let Some(admin) = env_profile("postgres", None) else {
        eprintln!("skipping: SQLLY_SECSIM_LIVE=1 and SQLLY_SECSIM_PG_* env vars not set");
        return;
    };
    let services = Services::new();
    let pw = std::env::var("SQLLY_SECSIM_PG_PASSWORD")
        .unwrap_or_default()
        .replace('\'', "''");
    exec(
        &services,
        &admin,
        &format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)"),
    )
    .await;
    for r in ROLES {
        exec(&services, &admin, &format!("DROP ROLE IF EXISTS {r}")).await;
    }
    exec(&services, &admin, &format!("CREATE DATABASE {DB}")).await;
    let profile = env_profile(DB, None).expect("profile");
    let mut setup = String::new();
    for r in ROLES {
        setup.push_str(&format!("CREATE ROLE {r} LOGIN PASSWORD '{pw}'; "));
    }
    setup.push_str(
        "CREATE SCHEMA base; CREATE SCHEMA app; \
         CREATE TABLE base.events (id int, tenant text); \
         INSERT INTO base.events VALUES (1, 'a'), (2, 'b'), (3, 'b'); \
         ALTER TABLE base.events OWNER TO sspol_owner; \
         ALTER TABLE base.events ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p_a ON base.events FOR SELECT USING (tenant = 'a'); \
         GRANT USAGE ON SCHEMA app TO sspol_viewer, sspol_viewer2, sspol_owner, sspol_owner2, sspol_noperm; \
         GRANT USAGE ON SCHEMA base TO sspol_owner, sspol_viewer2; \
         GRANT SELECT ON base.events TO sspol_viewer2; \
         CREATE VIEW app.v_owner AS SELECT id, tenant FROM base.events; \
         ALTER VIEW app.v_owner OWNER TO sspol_owner; \
         CREATE VIEW app.v_broken AS SELECT id FROM base.events; \
         ALTER VIEW app.v_broken OWNER TO sspol_noperm; \
         CREATE VIEW app.v_invoker WITH (security_invoker = true) AS SELECT id, tenant FROM base.events; \
         ALTER VIEW app.v_invoker OWNER TO sspol_owner; \
         CREATE VIEW app.v_nested AS SELECT id FROM app.v_owner; \
         ALTER VIEW app.v_nested OWNER TO sspol_owner2; \
         GRANT SELECT ON app.v_owner TO sspol_owner2; \
         GRANT SELECT ON app.v_owner, app.v_broken, app.v_invoker, app.v_nested TO sspol_viewer, sspol_viewer2;",
    );
    exec(&services, &profile, &setup).await;

    let snap = discover(&services, &profile).await;
    assert!(snap.partial_errors.is_empty(), "{:?}", snap.partial_errors);
    let deps = |view: &str| {
        snap.resource(&NativeId::new(view))
            .map(|r| r.attributes.dependencies.clone())
            .unwrap_or_default()
    };
    assert_eq!(deps("app.v_owner"), vec![NativeId::new("base.events")]);
    assert_eq!(deps("app.v_invoker"), vec![NativeId::new("base.events")]);
    assert_eq!(deps("app.v_nested"), vec![NativeId::new("app.v_owner")]);

    let adapter = adapter_for(DatabaseType::Postgres);
    let mut mismatches = Vec::new();
    let mut seen = Vec::new();
    for viewer in ["sspol_viewer", "sspol_viewer2"] {
        let as_viewer = env_profile(DB, Some(viewer)).expect("viewer profile");
        for view in [
            "app.v_owner",
            "app.v_broken",
            "app.v_invoker",
            "app.v_nested",
        ] {
            let decision = adapter.evaluate(&snap, &AccessRequest::new(viewer, view, "SELECT"));
            let engine = run(
                &services,
                &as_viewer,
                &format!("SELECT count(*) FROM {view}"),
            )
            .await;
            let engine_outcome = match &engine {
                Ok(_) => Outcome::Allowed,
                Err(_) => Outcome::Denied,
            };
            seen.push((viewer, view, engine_outcome, decision.row_access));
            if decision.authorization != engine_outcome {
                mismatches.push(format!(
                    "{viewer} SELECT {view}: simulator {:?}, engine {engine:?}",
                    decision.authorization
                ));
                continue;
            }
            // Row outcome: owner-rights views skip RLS (owner, no FORCE); invoker views
            // filter by the caller's policies.
            if let Ok(rows) = &engine {
                let n = count(rows);
                let expected_rows = if n == 3 {
                    DataOutcome::FullRows
                } else {
                    DataOutcome::FilteredRows
                };
                if decision.row_access != expected_rows {
                    mismatches.push(format!(
                        "{viewer} SELECT {view}: {n} rows, simulator row_access {:?}",
                        decision.row_access
                    ));
                }
            }
        }
    }

    exec(
        &services,
        &admin,
        &format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)"),
    )
    .await;
    for r in ROLES {
        exec(&services, &admin, &format!("DROP ROLE IF EXISTS {r}")).await;
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    // The engine itself must have exercised every branch: an owner without base privileges,
    // an invoker view without a base grant, and RLS filtering only through the invoker view.
    let outcome = |viewer: &str, view: &str| {
        seen.iter()
            .find(|(w, v, _, _)| *w == viewer && *v == view)
            .map(|(_, _, o, rows)| (*o, *rows))
    };
    assert_eq!(
        outcome("sspol_viewer", "app.v_broken").map(|o| o.0),
        Some(Outcome::Denied)
    );
    assert_eq!(
        outcome("sspol_viewer", "app.v_invoker").map(|o| o.0),
        Some(Outcome::Denied)
    );
    assert_eq!(
        outcome("sspol_viewer", "app.v_nested"),
        Some((Outcome::Allowed, DataOutcome::FullRows))
    );
    assert_eq!(
        outcome("sspol_viewer2", "app.v_invoker"),
        Some((Outcome::Allowed, DataOutcome::FilteredRows))
    );
}
