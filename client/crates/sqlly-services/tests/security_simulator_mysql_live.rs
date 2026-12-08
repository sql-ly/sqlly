//! Live proof for the MySQL/MariaDB Security Simulator adapter: discovery runs through the
//! real adapter + QueryExecutor path, and every `evaluate()` verdict is checked against what
//! the engine does when the statement is actually run as that account.
//!
//! Gated: set `SQLLY_SECSIM_LIVE=1`, `SQLLY_SECSIM_MYSQL_PASSWORD` (root password, also used
//! for the throwaway test accounts) and at least one of `SQLLY_SECSIM_MYSQL_PORT` (MySQL 8.x),
//! `SQLLY_SECSIM_MARIADB_PORT` (MariaDB 11.x), `SQLLY_SECSIM_MARIADB10_PORT` (MariaDB 10.11).
//! `SQLLY_SECSIM_MYSQL_HOST` defaults to 127.0.0.1. The tests create and drop `ss_*` accounts
//! and the `ss` / `ss_other` databases, and toggle role-activation globals, so point them at
//! disposable containers only.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::query::{DefaultQueryExecutor, QueryEvent, QueryExecutor};
use sqlly_services::security_simulator::adapters::mysql::{
    MySqlLoginResolution, resolve_mysql_login,
};
use sqlly_services::security_simulator::*;

const PASSWORD_ENV: &str = "SQLLY_SECSIM_MYSQL_PASSWORD";

fn live_target(port_var: &str) -> Option<(String, u16)> {
    if std::env::var("SQLLY_SECSIM_LIVE").ok().as_deref() != Some("1") {
        return None;
    }
    std::env::var(PASSWORD_ENV).ok()?;
    let port = std::env::var(port_var).ok()?.parse().ok()?;
    let host = std::env::var("SQLLY_SECSIM_MYSQL_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    Some((host, port))
}

fn profile(server: &str, port: u16, db: DatabaseType, user: &str) -> ConnectionProfile {
    let mut p = ConnectionProfile::sql_login(
        format!("secsim-{user}"),
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: PASSWORD_ENV.into(),
        },
    );
    p.port = port;
    p.database_type = db;
    p.encrypt = false;
    p
}

async fn run(
    ex: &DefaultQueryExecutor,
    p: &ConnectionProfile,
    lane: &str,
    sql: &str,
) -> Result<Vec<Vec<CellValue>>, String> {
    let handle = ex
        .execute_in_session(p, Some(lane), sql, 1_000)
        .await
        .map_err(|e| e.to_string())?;
    let mut events = handle.events;
    let mut rows = Vec::new();
    while let Some(ev) = events.recv().await {
        match ev {
            QueryEvent::Rows { rows: r, .. } => rows.extend(r),
            QueryEvent::Error { message } => return Err(message),
            QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
            _ => {}
        }
    }
    Ok(rows)
}

fn text(cell: &CellValue) -> String {
    match cell {
        CellValue::String(s) => s.clone(),
        CellValue::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
        CellValue::I64(n) => n.to_string(),
        other => format!("{other:?}"),
    }
}

async fn admin_batch(ex: &DefaultQueryExecutor, admin: &ConnectionProfile, stmts: &[String]) {
    for s in stmts {
        run(ex, admin, "admin", s)
            .await
            .unwrap_or_else(|e| panic!("setup statement failed: {s}\n{e}"));
    }
}

async fn discover(
    ex: &DefaultQueryExecutor,
    p: &ConnectionProfile,
    db: DatabaseType,
) -> SecuritySnapshot {
    let adapter = adapter_for(db);
    adapter
        .discover(ex, p, &DiscoveryScope::for_profile(p), &CancelToken::new())
        .await
}

/// Every catalog query must be valid SQL for this engine version when run as an admin.
fn assert_clean_admin_snapshot(db: DatabaseType, snap: &SecuritySnapshot) {
    assert!(
        snap.partial_errors.is_empty(),
        "[{db:?}] admin discovery hit errors: {:?}",
        snap.partial_errors
    );
    for cat in [
        EvidenceCategory::SessionContext,
        EvidenceCategory::Principals,
        EvidenceCategory::RoleMemberships,
        EvidenceCategory::ObjectPermissions,
        EvidenceCategory::ColumnPermissions,
        EvidenceCategory::Ownership,
        EvidenceCategory::RoutinesAndViews,
    ] {
        assert!(snap.category_complete(cat), "[{db:?}] {cat:?} incomplete");
    }
    assert!(
        snap.resources
            .iter()
            .any(|r| r.id.as_str() == "ss.p" && r.kind == ResourceKind::Procedure),
        "[{db:?}] routine resource discovered"
    );
}

/// What the engine must do for the evaluated verdict to be correct.
struct Case {
    label: &'static str,
    user: &'static str,
    /// Session statements run before `sql` (for example SET ROLE).
    prelude: Vec<String>,
    request: AccessRequest,
    expect: Outcome,
    sql: String,
    /// For Conditional: statements that satisfy the condition, then a statement that must succeed.
    then: Vec<String>,
}

fn acct(user: &str) -> NativeId {
    NativeId::new(format!("'{user}'@'%'"))
}

fn req(user: &str, res: &str, action: &str) -> AccessRequest {
    AccessRequest::new(acct(user), res, action)
}

async fn check_cases(
    ex: &DefaultQueryExecutor,
    server: &str,
    port: u16,
    db: DatabaseType,
    snap: &SecuritySnapshot,
    cases: Vec<Case>,
) {
    let adapter = adapter_for(db);
    for (i, case) in cases.into_iter().enumerate() {
        let decision = adapter.evaluate(snap, &case.request);
        assert_eq!(
            decision.authorization, case.expect,
            "[{db:?}] {}: verdict mismatch; limitations: {:?}; rejected: {:?}",
            case.label, decision.limitations, decision.rejected_paths
        );
        let p = profile(server, port, db, case.user);
        let lane = format!("case-{i}");
        // Session statements travel in the same batch as the statement under test: the pooled
        // executor silently retries a failed first statement on a fresh connection, which would
        // drop SET ROLE state.
        let batch = |stmts: &[String]| stmts.join("; ");
        let mut first = case.prelude.clone();
        first.push(case.sql.clone());
        let outcome = run(ex, &p, &lane, &batch(&first)).await;
        match case.expect {
            Outcome::Allowed => assert!(
                outcome.is_ok(),
                "[{db:?}] {}: simulator said ALLOWED but engine refused: {:?}",
                case.label,
                outcome.err()
            ),
            Outcome::Denied => {
                let err = outcome.expect_err(&format!(
                    "[{db:?}] {}: simulator said DENIED but the engine ran it",
                    case.label
                ));
                assert!(
                    err.to_ascii_lowercase().contains("denied"),
                    "[{db:?}] {}: unexpected failure kind: {err}",
                    case.label
                );
            }
            Outcome::Conditional => {
                assert!(
                    outcome.is_err(),
                    "[{db:?}] {}: CONDITIONAL access ran without meeting the condition",
                    case.label
                );
                assert!(!case.then.is_empty(), "conditional case needs `then`");
                run(ex, &p, &format!("{lane}-then"), &batch(&case.then))
                    .await
                    .unwrap_or_else(|e| {
                        panic!(
                            "[{db:?}] {}: condition met but engine still refused {:?}: {e}",
                            case.label, case.then
                        )
                    });
            }
            _ => {}
        }
        eprintln!(
            "[{db:?}] ok: {} -> {:?}",
            case.label, decision.authorization
        );
    }
}

fn s(v: &str) -> String {
    v.to_string()
}

const USERS: &[&str] = &[
    "ss_pr",
    "ss_col",
    "ss_exec",
    "ss_noexec",
    "ss_role",
    "ss_host",
    "ss_low",
    "ss_plain",
    "ss_anon_probe",
];
const ROLES: &[&str] = &["ss_r_base", "ss_r_top", "ss_r_other", "ss_r_mand"];

fn reset_statements(mariadb: bool, client_ip: &str) -> Vec<String> {
    let mut v = vec![
        s("DROP DATABASE IF EXISTS ss"),
        s("DROP DATABASE IF EXISTS ss_other"),
    ];
    for u in USERS {
        v.push(format!("DROP USER IF EXISTS '{u}'@'%'"));
    }
    v.push(format!("DROP USER IF EXISTS 'ss_host'@'{client_ip}'"));
    v.push(format!("DROP USER IF EXISTS ''@'{client_ip}'"));
    v.push(s("DROP USER IF EXISTS 'ss_host'@'10.254.254.%'"));
    for r in ROLES {
        v.push(if mariadb {
            format!("DROP ROLE IF EXISTS {r}")
        } else {
            format!("DROP ROLE IF EXISTS '{r}'")
        });
    }
    v
}

fn common_setup(pw: &str, client_ip: &str) -> Vec<String> {
    let pw = pw.replace('\\', "\\\\").replace('\'', "''");
    let mut v = vec![
        s("CREATE DATABASE ss"),
        s("CREATE DATABASE ss_other"),
        s("CREATE TABLE ss.t (a INT, b INT)"),
        s("INSERT INTO ss.t VALUES (1, 2)"),
        s("CREATE TABLE ss.u (a INT)"),
        s("CREATE TABLE ss.v (a INT)"),
        s("CREATE TABLE ss.w (a INT)"),
        s("CREATE TABLE ss_other.t (a INT)"),
        s("CREATE PROCEDURE ss.p() SELECT 1"),
    ];
    for u in USERS {
        v.push(format!("CREATE USER '{u}'@'%' IDENTIFIED BY '{pw}'"));
    }
    v.push(format!(
        "CREATE USER 'ss_host'@'{client_ip}' IDENTIFIED BY '{pw}'"
    ));
    v.push(format!(
        "CREATE USER 'ss_host'@'10.254.254.%' IDENTIFIED BY '{pw}'"
    ));
    v.extend([
        s("GRANT SELECT (a) ON ss.t TO 'ss_col'@'%'"),
        s("GRANT EXECUTE ON PROCEDURE ss.p TO 'ss_exec'@'%'"),
        s("GRANT SELECT ON ss.u TO 'ss_noexec'@'%'"),
        s("GRANT SELECT ON ss.u TO 'ss_host'@'%'"),
        format!("GRANT SELECT ON ss.t TO 'ss_host'@'{client_ip}'"),
        s("GRANT SELECT ON ss.w TO 'ss_host'@'10.254.254.%'"),
        s("GRANT SELECT ON ss.u TO 'ss_low'@'%'"),
    ]);
    v
}

async fn client_ip(ex: &DefaultQueryExecutor, admin: &ConnectionProfile) -> String {
    let rows = run(
        ex,
        admin,
        "admin",
        "SELECT SUBSTRING_INDEX(USER(), '@', -1)",
    )
    .await
    .expect("USER()");
    text(&rows[0][0])
}

async fn host_matching_cases(
    ex: &DefaultQueryExecutor,
    server: &str,
    port: u16,
    db: DatabaseType,
    snap: &SecuritySnapshot,
    ip: &str,
) {
    let adapter = adapter_for(db);
    // 'ss_host'@'<ip>' is more specific than 'ss_host'@'%', so the login lands there.
    assert_eq!(
        resolve_mysql_login(snap, "ss_host", ip),
        MySqlLoginResolution::Matched(NativeId::new(format!("'ss_host'@'{ip}'")))
    );
    let p = profile(server, port, db, "ss_host");
    let who = run(ex, &p, "host", "SELECT CURRENT_USER()").await.unwrap();
    assert_eq!(text(&who[0][0]), format!("ss_host@{ip}"));

    let as_login = |res: &str| {
        adapter
            .evaluate(
                snap,
                &AccessRequest::new(format!("ss_host@{ip}"), res, "SELECT"),
            )
            .authorization
    };
    assert_eq!(as_login("ss.t"), Outcome::Allowed);
    run(ex, &p, "host", "SELECT * FROM ss.t").await.unwrap();
    // ss.u is granted to 'ss_host'@'%': the server matches table grants by user name and
    // client host against every row, so it reaches this login too.
    assert_eq!(as_login("ss.u"), Outcome::Allowed);
    run(ex, &p, "host", "SELECT * FROM ss.u").await.unwrap();
    // ss.w is granted to 'ss_host'@'10.254.254.%', which does not cover this client.
    assert_eq!(as_login("ss.w"), Outcome::Denied);
    let err = run(ex, &p, "host", "SELECT * FROM ss.w").await.unwrap_err();
    assert!(err.to_ascii_lowercase().contains("denied"), "{err}");

    // The exact '%' account, evaluated for a client at <ip>, is re-routed to the <ip> row.
    let session = SessionContext {
        client_host: Some(ip.to_string()),
        ..Default::default()
    };
    let d = adapter.evaluate(
        snap,
        &AccessRequest::new(acct("ss_host"), "ss.t", "SELECT").with_session(session),
    );
    assert_eq!(d.authorization, Outcome::Allowed);
    assert!(d.limitations.iter().any(|l| l.contains("authenticate as")));
    eprintln!("[{db:?}] ok: host matching ({ip})");
}

/// An anonymous ''@'<ip>' row outranks 'user'@'%' for clients at <ip> (the classic gotcha).
async fn anonymous_account_case(
    ex: &DefaultQueryExecutor,
    admin: &ConnectionProfile,
    server: &str,
    port: u16,
    db: DatabaseType,
    ip: &str,
) {
    let pw = std::env::var(PASSWORD_ENV)
        .unwrap()
        .replace('\\', "\\\\")
        .replace('\'', "''");
    admin_batch(
        ex,
        admin,
        &[format!("CREATE USER ''@'{ip}' IDENTIFIED BY '{pw}'")],
    )
    .await;
    let snap = discover(ex, admin, db).await;
    let resolved = resolve_mysql_login(&snap, "ss_anon_probe", ip);
    let p = profile(server, port, db, "ss_anon_probe");
    let who = run(ex, &p, "anon", "SELECT CURRENT_USER()").await;
    admin_batch(ex, admin, &[format!("DROP USER ''@'{ip}'")]).await;
    assert_eq!(
        resolved,
        MySqlLoginResolution::Matched(NativeId::new(format!("''@'{ip}'")))
    );
    assert_eq!(text(&who.unwrap()[0][0]), format!("@{ip}"));
    eprintln!("[{db:?}] ok: anonymous account outranks 'user'@'%'");
}

/// Discovery by an account that cannot read mysql.* must yield UNKNOWN, never DENIED.
async fn low_privilege_discovery_case(
    ex: &DefaultQueryExecutor,
    server: &str,
    port: u16,
    db: DatabaseType,
) {
    let low = profile(server, port, db, "ss_low");
    let snap = discover(ex, &low, db).await;
    assert!(!snap.category_complete(EvidenceCategory::ObjectPermissions));
    assert!(!snap.category_complete(EvidenceCategory::Principals));
    let adapter = adapter_for(db);
    // Its own grant is still visible through information_schema.
    assert_eq!(
        adapter
            .evaluate(&snap, &req("ss_low", "ss.u", "SELECT"))
            .authorization,
        Outcome::Allowed
    );
    for (who, res) in [("ss_low", "ss.t"), ("ss_role", "ss.t"), ("ss_col", "ss.t")] {
        let d = adapter.evaluate(&snap, &req(who, res, "SELECT"));
        assert_eq!(
            d.authorization,
            Outcome::Unknown,
            "[{db:?}] {who} on {res} must be UNKNOWN from a low-privilege snapshot: {:?}",
            d.limitations
        );
    }
    eprintln!("[{db:?}] ok: low-privilege discovery degrades to UNKNOWN");
}

#[tokio::test]
async fn mysql_live_verdicts_match_engine() {
    let Some((server, port)) = live_target("SQLLY_SECSIM_MYSQL_PORT") else {
        eprintln!("skipping: SQLLY_SECSIM_LIVE=1 + SQLLY_SECSIM_MYSQL_PORT/PASSWORD not set");
        return;
    };
    let db = DatabaseType::MySql;
    let ex = DefaultQueryExecutor::new();
    let admin = profile(&server, port, db, "root");
    let ip = client_ip(&ex, &admin).await;
    let pw = std::env::var(PASSWORD_ENV).unwrap();

    let mut setup = vec![
        s("SET GLOBAL partial_revokes = ON"),
        s("SET GLOBAL activate_all_roles_on_login = OFF"),
        s("SET GLOBAL mandatory_roles = ''"),
    ];
    setup.extend(reset_statements(false, &ip));
    setup.extend(common_setup(&pw, &ip));
    setup.extend([
        // Partial revoke carves ss out of a global SELECT; a table grant re-opens ss.t.
        s("GRANT SELECT ON *.* TO 'ss_pr'@'%'"),
        s("REVOKE SELECT ON ss.* FROM 'ss_pr'@'%'"),
        s("GRANT SELECT ON ss.t TO 'ss_pr'@'%'"),
        // Role chain + default vs non-default roles.
        s("CREATE ROLE 'ss_r_base', 'ss_r_top', 'ss_r_other', 'ss_r_mand'"),
        s("GRANT SELECT ON ss.t TO 'ss_r_base'"),
        s("GRANT 'ss_r_base' TO 'ss_r_top'"),
        s("GRANT UPDATE ON ss.u TO 'ss_r_other'"),
        s("GRANT SELECT ON ss_other.* TO 'ss_r_mand'"),
        s("GRANT 'ss_r_top', 'ss_r_other' TO 'ss_role'@'%'"),
        s("SET DEFAULT ROLE 'ss_r_top' TO 'ss_role'@'%'"),
    ]);
    admin_batch(&ex, &admin, &setup).await;

    let snap = discover(&ex, &admin, db).await;
    assert_clean_admin_snapshot(db, &snap);
    assert!(snap.config.mysql_partial_revokes);
    assert!(
        snap.grants
            .iter()
            .any(|g| g.effect == Effect::Revoke && g.subject == acct("ss_pr")),
        "partial revoke must be discovered from User_attributes"
    );

    let cases = vec![
        Case {
            label: "partial revoke blocks global SELECT inside ss",
            user: "ss_pr",
            prelude: vec![],
            request: req("ss_pr", "ss.u", "SELECT"),
            expect: Outcome::Denied,
            sql: s("SELECT * FROM ss.u"),
            then: vec![],
        },
        Case {
            label: "table grant re-opens ss.t despite partial revoke",
            user: "ss_pr",
            prelude: vec![],
            request: req("ss_pr", "ss.t", "SELECT"),
            expect: Outcome::Allowed,
            sql: s("SELECT * FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "global SELECT still applies outside the revoked database",
            user: "ss_pr",
            prelude: vec![],
            request: req("ss_pr", "ss_other.t", "SELECT"),
            expect: Outcome::Allowed,
            sql: s("SELECT * FROM ss_other.t"),
            then: vec![],
        },
        Case {
            label: "column grant allows the granted column",
            user: "ss_col",
            prelude: vec![],
            request: req("ss_col", "ss.t", "SELECT").with_column("a"),
            expect: Outcome::Allowed,
            sql: s("SELECT a FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "column grant refuses other columns",
            user: "ss_col",
            prelude: vec![],
            request: req("ss_col", "ss.t", "SELECT").with_column("b"),
            expect: Outcome::Denied,
            sql: s("SELECT b FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "column-only grant makes table-level SELECT conditional",
            user: "ss_col",
            prelude: vec![],
            request: req("ss_col", "ss.t", "SELECT"),
            expect: Outcome::Conditional,
            sql: s("SELECT * FROM ss.t"),
            then: vec![s("SELECT a FROM ss.t")],
        },
        Case {
            label: "routine EXECUTE grant",
            user: "ss_exec",
            prelude: vec![],
            request: req("ss_exec", "ss.p", "EXECUTE"),
            expect: Outcome::Allowed,
            sql: s("CALL ss.p()"),
            then: vec![],
        },
        Case {
            label: "no routine grant",
            user: "ss_noexec",
            prelude: vec![],
            request: req("ss_noexec", "ss.p", "EXECUTE"),
            expect: Outcome::Denied,
            sql: s("CALL ss.p()"),
            then: vec![],
        },
        Case {
            label: "default role inherits a nested role",
            user: "ss_role",
            prelude: vec![],
            request: req("ss_role", "ss.t", "SELECT"),
            expect: Outcome::Allowed,
            sql: s("SELECT * FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "non-default role needs SET ROLE",
            user: "ss_role",
            prelude: vec![],
            request: req("ss_role", "ss.u", "UPDATE"),
            expect: Outcome::Conditional,
            sql: s("UPDATE ss.u SET a = 1"),
            then: vec![s("SET ROLE 'ss_r_other'"), s("UPDATE ss.u SET a = 1")],
        },
        Case {
            label: "explicit session with only ss_r_other loses ss_r_top",
            user: "ss_role",
            prelude: vec![s("SET ROLE 'ss_r_other'")],
            request: req("ss_role", "ss.t", "SELECT").with_session(SessionContext {
                activated_roles: Some(vec![NativeId::new("'ss_r_other'@'%'")]),
                ..Default::default()
            }),
            expect: Outcome::Denied,
            sql: s("SELECT * FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "SET ROLE ALL activates every granted role",
            user: "ss_role",
            prelude: vec![s("SET ROLE ALL")],
            request: req("ss_role", "ss.u", "UPDATE").with_session(SessionContext {
                secondary_roles_all: true,
                ..Default::default()
            }),
            expect: Outcome::Allowed,
            sql: s("UPDATE ss.u SET a = 1"),
            then: vec![],
        },
    ];
    check_cases(&ex, &server, port, db, &snap, cases).await;
    host_matching_cases(&ex, &server, port, db, &snap, &ip).await;

    // mandatory_roles: granted to everyone, but inactive unless default / activate_all.
    admin_batch(
        &ex,
        &admin,
        &[s("SET GLOBAL mandatory_roles = 'ss_r_mand'")],
    )
    .await;
    let snap = discover(&ex, &admin, db).await;
    check_cases(
        &ex,
        &server,
        port,
        db,
        &snap,
        vec![Case {
            label: "mandatory role is granted but not active by default",
            user: "ss_noexec",
            prelude: vec![],
            request: req("ss_noexec", "ss_other.t", "SELECT"),
            expect: Outcome::Conditional,
            sql: s("SELECT * FROM ss_other.t"),
            then: vec![s("SET ROLE 'ss_r_mand'"), s("SELECT * FROM ss_other.t")],
        }],
    )
    .await;

    // activate_all_roles_on_login: every granted (and mandatory) role is active at login.
    admin_batch(
        &ex,
        &admin,
        &[s("SET GLOBAL activate_all_roles_on_login = ON")],
    )
    .await;
    let snap = discover(&ex, &admin, db).await;
    let result = std::panic::AssertUnwindSafe(check_cases(
        &ex,
        &server,
        port,
        db,
        &snap,
        vec![
            Case {
                label: "activate_all_roles_on_login activates non-default roles",
                user: "ss_role",
                prelude: vec![],
                request: req("ss_role", "ss.u", "UPDATE"),
                expect: Outcome::Allowed,
                sql: s("UPDATE ss.u SET a = 1"),
                then: vec![],
            },
            Case {
                label: "activate_all_roles_on_login activates mandatory roles",
                user: "ss_noexec",
                prelude: vec![],
                request: req("ss_noexec", "ss_other.t", "SELECT"),
                expect: Outcome::Allowed,
                sql: s("SELECT * FROM ss_other.t"),
                then: vec![],
            },
        ],
    ));
    let outcome = futures_catch(result).await;
    admin_batch(
        &ex,
        &admin,
        &[
            s("SET GLOBAL activate_all_roles_on_login = OFF"),
            s("SET GLOBAL mandatory_roles = ''"),
        ],
    )
    .await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }

    low_privilege_discovery_case(&ex, &server, port, db).await;
    anonymous_account_case(&ex, &admin, &server, port, db, &ip).await;
}

async fn futures_catch<F: std::future::Future<Output = ()>>(
    fut: std::panic::AssertUnwindSafe<F>,
) -> Result<(), Box<dyn std::any::Any + Send>> {
    use futures::FutureExt;
    fut.catch_unwind().await
}

async fn mariadb_live(port_var: &str) {
    let Some((server, port)) = live_target(port_var) else {
        eprintln!("skipping: SQLLY_SECSIM_LIVE=1 + {port_var}/PASSWORD not set");
        return;
    };
    let db = DatabaseType::MariaDb;
    let ex = DefaultQueryExecutor::new();
    let admin = profile(&server, port, db, "root");
    let ip = client_ip(&ex, &admin).await;
    let pw = std::env::var(PASSWORD_ENV).unwrap();

    let mut setup = reset_statements(true, &ip);
    setup.extend(common_setup(&pw, &ip));
    setup.extend([
        s("CREATE ROLE ss_r_base"),
        s("CREATE ROLE ss_r_top"),
        s("CREATE ROLE ss_r_other"),
        s("GRANT SELECT ON ss.t TO ss_r_base"),
        s("GRANT ss_r_base TO ss_r_top"),
        s("GRANT INSERT ON ss.* TO ss_r_top"),
        s("GRANT UPDATE ON ss.u TO ss_r_other"),
        s("GRANT ss_r_top TO 'ss_role'@'%'"),
        s("GRANT ss_r_other TO 'ss_role'@'%'"),
        s("SET DEFAULT ROLE ss_r_top FOR 'ss_role'@'%'"),
        s("GRANT SELECT ON ss.v TO PUBLIC"),
    ]);
    admin_batch(&ex, &admin, &setup).await;

    let snap = discover(&ex, &admin, db).await;
    assert_clean_admin_snapshot(db, &snap);
    assert!(
        snap.memberships
            .iter()
            .any(|m| m.member == NativeId::new("ss_r_top") && m.role == NativeId::new("ss_r_base")),
        "role-to-role edge from mysql.roles_mapping"
    );

    let cases = vec![
        Case {
            label: "default role inherits a nested role",
            user: "ss_role",
            prelude: vec![],
            request: req("ss_role", "ss.t", "SELECT"),
            expect: Outcome::Allowed,
            sql: s("SELECT * FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "database grant on the default role",
            user: "ss_role",
            prelude: vec![],
            request: req("ss_role", "ss.u", "INSERT"),
            expect: Outcome::Allowed,
            sql: s("INSERT INTO ss.u VALUES (1)"),
            then: vec![],
        },
        Case {
            label: "non-default role needs SET ROLE",
            user: "ss_role",
            prelude: vec![],
            request: req("ss_role", "ss.u", "UPDATE"),
            expect: Outcome::Conditional,
            sql: s("UPDATE ss.u SET a = 1"),
            then: vec![s("SET ROLE ss_r_other"), s("UPDATE ss.u SET a = 1")],
        },
        Case {
            label: "single active role: SET ROLE ss_r_other drops ss_r_top",
            user: "ss_role",
            prelude: vec![s("SET ROLE ss_r_other")],
            request: req("ss_role", "ss.t", "SELECT").with_session(SessionContext {
                activated_roles: Some(vec![NativeId::new("ss_r_other")]),
                ..Default::default()
            }),
            expect: Outcome::Denied,
            sql: s("SELECT * FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "PUBLIC grant applies to every account",
            user: "ss_plain",
            prelude: vec![],
            request: req("ss_plain", "ss.v", "SELECT"),
            expect: Outcome::Allowed,
            sql: s("SELECT * FROM ss.v"),
            then: vec![],
        },
        Case {
            label: "no grant at all",
            user: "ss_plain",
            prelude: vec![],
            request: req("ss_plain", "ss.u", "SELECT"),
            expect: Outcome::Denied,
            sql: s("SELECT * FROM ss.u"),
            then: vec![],
        },
        Case {
            label: "column grant allows the granted column",
            user: "ss_col",
            prelude: vec![],
            request: req("ss_col", "ss.t", "SELECT").with_column("a"),
            expect: Outcome::Allowed,
            sql: s("SELECT a FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "column grant refuses other columns",
            user: "ss_col",
            prelude: vec![],
            request: req("ss_col", "ss.t", "SELECT").with_column("b"),
            expect: Outcome::Denied,
            sql: s("SELECT b FROM ss.t"),
            then: vec![],
        },
        Case {
            label: "column-only grant makes table-level SELECT conditional",
            user: "ss_col",
            prelude: vec![],
            request: req("ss_col", "ss.t", "SELECT"),
            expect: Outcome::Conditional,
            sql: s("SELECT * FROM ss.t"),
            then: vec![s("SELECT a FROM ss.t")],
        },
        Case {
            label: "routine EXECUTE grant",
            user: "ss_exec",
            prelude: vec![],
            request: req("ss_exec", "ss.p", "EXECUTE"),
            expect: Outcome::Allowed,
            sql: s("CALL ss.p()"),
            then: vec![],
        },
        Case {
            label: "no routine grant",
            user: "ss_noexec",
            prelude: vec![],
            request: req("ss_noexec", "ss.p", "EXECUTE"),
            expect: Outcome::Denied,
            sql: s("CALL ss.p()"),
            then: vec![],
        },
    ];
    check_cases(&ex, &server, port, db, &snap, cases).await;
    host_matching_cases(&ex, &server, port, db, &snap, &ip).await;
    low_privilege_discovery_case(&ex, &server, port, db).await;
    anonymous_account_case(&ex, &admin, &server, port, db, &ip).await;
}

#[tokio::test]
async fn mariadb_11_live_verdicts_match_engine() {
    mariadb_live("SQLLY_SECSIM_MARIADB_PORT").await;
}

#[tokio::test]
async fn mariadb_10_live_verdicts_match_engine() {
    mariadb_live("SQLLY_SECSIM_MARIADB10_PORT").await;
}
