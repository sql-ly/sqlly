//! Security Simulator verdicts for Oracle and ClickHouse checked against the
//! engines themselves: each test builds users, roles, grants and policies,
//! runs discovery through the real adapter and `DefaultQueryExecutor`, then
//! runs the statement as each user and requires `evaluate()` to agree with
//! what the engine allowed.
//!
//! Opt-in: `SQLLY_SECSIM_LIVE=1` plus, per engine,
//!
//! - Oracle: `SQLLY_SECSIM_ORACLE_SERVER`, `SQLLY_SECSIM_ORACLE_PASSWORD`
//!   (optional `SQLLY_SECSIM_ORACLE_PORT` default 1521,
//!   `SQLLY_SECSIM_ORACLE_SERVICE` default `FREEPDB1`,
//!   `SQLLY_SECSIM_ORACLE_USER` default `system`). The login needs DBA. The
//!   Instant Client library must be loadable (`DYLD_LIBRARY_PATH` on macOS).
//!   Example: `docker run -d -p 60110:1521 -e ORACLE_PASSWORD=pw
//!   gvenzl/oracle-free:23-slim-faststart`.
//! - ClickHouse: `SQLLY_SECSIM_CLICKHOUSE_URLS`, comma-separated
//!   `http://admin:pw@127.0.0.1:8123` URLs of logins with access management
//!   (one per server version to cover). Example: `docker run -d -p
//!   60111:8123 -e CLICKHOUSE_USER=admin -e CLICKHOUSE_PASSWORD=pw -e
//!   CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1
//!   clickhouse/clickhouse-server:24.8`.
//!
//! Every test returns early with a note when its variables are missing.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::DefaultQueryExecutor;
use sqlly_services::security_simulator::*;

fn live_enabled() -> bool {
    std::env::var("SQLLY_SECSIM_LIVE").is_ok_and(|v| v == "1")
}

async fn discover(profile: &ConnectionProfile) -> SecuritySnapshot {
    let executor = DefaultQueryExecutor::new();
    let adapter = adapter_for(profile.database_type);
    adapter
        .discover(
            &executor,
            profile,
            &DiscoveryScope::for_profile(profile),
            &CancelToken::new(),
        )
        .await
}

fn count_of(rows: &[Vec<CellValue>]) -> i64 {
    match rows.first().and_then(|r| r.first()) {
        Some(CellValue::I64(n)) => *n,
        Some(CellValue::String(s)) => s.trim().parse().unwrap_or(-1),
        Some(CellValue::F64(f)) => *f as i64,
        other => panic!("unexpected count cell {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Oracle
// ---------------------------------------------------------------------------

mod oracle_live {
    use super::*;
    use sqlly_engines::oracle::{execute_batch_on_client, open_client, query_rows_on_client};

    const PW: &str = "Secsim_Pw_1";

    /// (user, resource, action, column, statement run as the user, expected verdict)
    type OracleCase = (
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
        &'static str,
        Outcome,
    );

    fn profile(user: &str, password: &str) -> Option<ConnectionProfile> {
        let server = std::env::var("SQLLY_SECSIM_ORACLE_SERVER").ok()?;
        let mut p = ConnectionProfile::sql_login(
            format!("secsim-oracle-{user}"),
            server,
            user.to_string(),
            SecretRef {
                provider: SecretProvider::InMemory,
                key: password.to_string(),
            },
        );
        p.port = std::env::var("SQLLY_SECSIM_ORACLE_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1521);
        p.database = Some(
            std::env::var("SQLLY_SECSIM_ORACLE_SERVICE").unwrap_or_else(|_| "FREEPDB1".into()),
        );
        p.database_type = DatabaseType::Oracle;
        p.encrypt = false;
        Some(p)
    }

    fn admin_profile() -> Option<ConnectionProfile> {
        let password = std::env::var("SQLLY_SECSIM_ORACLE_PASSWORD").ok()?;
        let user = std::env::var("SQLLY_SECSIM_ORACLE_USER").unwrap_or_else(|_| "system".into());
        profile(&user, &password)
    }

    const DROPS: &[&str] = &[
        "DROP USER secsim_own CASCADE",
        "DROP USER secsim_oth CASCADE",
        "DROP USER secsim_u1 CASCADE",
        "DROP USER secsim_any CASCADE",
        "DROP USER secsim_col CASCADE",
        "DROP USER secsim_sch CASCADE",
        "DROP USER secsim_pub CASCADE",
        "DROP USER secsim_lock CASCADE",
        "DROP ROLE secsim_nested",
        "DROP ROLE secsim_parent",
        "DROP ROLE secsim_pw",
        "DROP ROLE secsim_nd",
        "DROP ROLE secsim_app",
        "DROP ROLE secsim_deptr",
    ];

    fn setup() -> Vec<String> {
        [
            "CREATE USER secsim_own IDENTIFIED BY \"PW\" QUOTA UNLIMITED ON users",
            "GRANT CREATE SESSION, CREATE TABLE, CREATE VIEW, CREATE PROCEDURE TO secsim_own",
            "CREATE USER secsim_oth IDENTIFIED BY \"PW\" QUOTA UNLIMITED ON users",
            "CREATE TABLE secsim_own.emp (id NUMBER PRIMARY KEY, name VARCHAR2(30), ssn VARCHAR2(11), tenant NUMBER)",
            "INSERT INTO secsim_own.emp VALUES (1, 'a', '111', 1)",
            "INSERT INTO secsim_own.emp VALUES (2, 'b', '222', 2)",
            "CREATE TABLE secsim_own.\"lower_t\" (id NUMBER)",
            "INSERT INTO secsim_own.\"lower_t\" VALUES (7)",
            "CREATE TABLE secsim_own.emp2 (id NUMBER)",
            "INSERT INTO secsim_own.emp2 VALUES (1)",
            "CREATE TABLE secsim_own.secret (id NUMBER)",
            "INSERT INTO secsim_own.secret VALUES (1)",
            "CREATE TABLE secsim_oth.dept (id NUMBER)",
            "COMMIT",
            // Nested default role, non-default role, password role, secure application role.
            "CREATE ROLE secsim_nested",
            "CREATE ROLE secsim_parent",
            "GRANT secsim_nested TO secsim_parent",
            "GRANT SELECT ON secsim_own.emp TO secsim_nested",
            "CREATE ROLE secsim_pw IDENTIFIED BY \"RolePw_1\"",
            "GRANT UPDATE ON secsim_own.emp TO secsim_pw",
            "CREATE ROLE secsim_nd",
            "GRANT DELETE ON secsim_own.emp TO secsim_nd",
            "CREATE OR REPLACE PROCEDURE secsim_own.set_app AUTHID CURRENT_USER AS BEGIN DBMS_SESSION.SET_ROLE('SECSIM_APP'); END;",
            "CREATE ROLE secsim_app IDENTIFIED USING secsim_own.set_app",
            "GRANT INSERT ON secsim_own.emp TO secsim_app",
            "CREATE USER secsim_u1 IDENTIFIED BY \"PW\"",
            "GRANT CREATE SESSION TO secsim_u1",
            "GRANT secsim_parent TO secsim_u1",
            "GRANT secsim_nd TO secsim_u1",
            "GRANT secsim_pw TO secsim_u1",
            "GRANT secsim_app TO secsim_u1",
            "ALTER USER secsim_u1 DEFAULT ROLE ALL EXCEPT secsim_nd, secsim_pw",
            // ANY privilege, schema privilege (23ai), column privileges, PUBLIC, locked.
            "CREATE USER secsim_any IDENTIFIED BY \"PW\"",
            "GRANT CREATE SESSION, SELECT ANY TABLE TO secsim_any",
            "CREATE USER secsim_sch IDENTIFIED BY \"PW\"",
            "GRANT CREATE SESSION TO secsim_sch",
            "GRANT SELECT ANY TABLE ON SCHEMA secsim_own TO secsim_sch",
            "CREATE USER secsim_col IDENTIFIED BY \"PW\"",
            "GRANT CREATE SESSION TO secsim_col",
            "GRANT UPDATE (name) ON secsim_own.emp TO secsim_col",
            "CREATE USER secsim_pub IDENTIFIED BY \"PW\"",
            "GRANT CREATE SESSION TO secsim_pub",
            "GRANT SELECT ON secsim_own.emp TO PUBLIC",
            "CREATE USER secsim_lock IDENTIFIED BY \"PW\" ACCOUNT LOCK",
            "GRANT CREATE SESSION TO secsim_lock",
            // Definer view whose owner reaches the base table only through a role.
            "CREATE ROLE secsim_deptr",
            "GRANT SELECT ON secsim_oth.dept TO secsim_deptr",
            "GRANT secsim_deptr TO secsim_own",
            "CREATE OR REPLACE FORCE VIEW secsim_own.v_dept AS SELECT id FROM secsim_oth.dept",
            // Invoker-rights procedure reading a table the caller cannot see.
            "CREATE OR REPLACE PROCEDURE secsim_own.inv_proc AUTHID CURRENT_USER AS n NUMBER; BEGIN SELECT COUNT(*) INTO n FROM secsim_own.\"lower_t\"; END;",
            "GRANT EXECUTE ON secsim_own.inv_proc TO secsim_pub",
            // VPD: UPDATE/DELETE-only policy on EMP2, SELECT policy on SECRET.
            "CREATE OR REPLACE FUNCTION secsim_own.vpd_none(s VARCHAR2, o VARCHAR2) RETURN VARCHAR2 AS BEGIN RETURN '1=0'; END;",
            "BEGIN DBMS_RLS.ADD_POLICY(object_schema => 'SECSIM_OWN', object_name => 'EMP2', policy_name => 'SECSIM_UD_ONLY', function_schema => 'SECSIM_OWN', policy_function => 'VPD_NONE', statement_types => 'UPDATE,DELETE'); END;",
            "BEGIN DBMS_RLS.ADD_POLICY(object_schema => 'SECSIM_OWN', object_name => 'SECRET', policy_name => 'SECSIM_SEL', function_schema => 'SECSIM_OWN', policy_function => 'VPD_NONE', statement_types => 'SELECT'); END;",
            "GRANT SELECT, UPDATE, DELETE ON secsim_own.emp2 TO secsim_pub",
        ]
        .iter()
        .map(|s| s.replace("\"PW\"", &format!("\"{PW}\"")))
        .collect()
    }

    /// Runs `statements` in one session as `user`; `Ok` when all succeed.
    async fn run_as(user: &str, password: &str, statements: &[&str]) -> Result<(), String> {
        let p = profile(user, password).expect("profile");
        let client = open_client(&p).await.map_err(|e| e.to_string())?;
        for sql in statements {
            execute_batch_on_client(&client, sql)
                .await
                .map_err(|e| format!("{sql}: {e}"))?;
        }
        Ok(())
    }

    async fn count_as(user: &str, sql: &str) -> i64 {
        let p = profile(user, PW).expect("profile");
        let client = open_client(&p).await.expect("connect");
        let sets = query_rows_on_client(&client, sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
        count_of(&sets[0].rows)
    }

    fn decide(
        snap: &SecuritySnapshot,
        user: &str,
        resource: &str,
        action: &str,
        column: Option<&str>,
    ) -> Decision {
        let mut req = AccessRequest::new(user, resource, action);
        if let Some(c) = column {
            req = req.with_column(c);
        }
        adapter_for(DatabaseType::Oracle).evaluate(snap, &req)
    }

    #[tokio::test]
    async fn oracle_verdicts_match_engine() {
        if !live_enabled() {
            eprintln!("skipping: set SQLLY_SECSIM_LIVE=1 to run");
            return;
        }
        let Some(admin) = admin_profile() else {
            eprintln!("skipping: SQLLY_SECSIM_ORACLE_SERVER / _PASSWORD not set");
            return;
        };
        let client = open_client(&admin).await.expect("admin connect");
        for sql in DROPS {
            let _ = execute_batch_on_client(&client, sql).await;
        }
        for sql in setup() {
            execute_batch_on_client(&client, &sql)
                .await
                .unwrap_or_else(|e| panic!("setup failed: {sql}\n{e}"));
        }

        let snap = discover(&admin).await;
        eprintln!(
            "Oracle {} partial errors: {:?}",
            snap.engine_version.raw, snap.partial_errors
        );
        for cat in [
            EvidenceCategory::Principals,
            EvidenceCategory::RoleMemberships,
            EvidenceCategory::ServerPermissions,
            EvidenceCategory::ObjectPermissions,
            EvidenceCategory::ColumnPermissions,
            EvidenceCategory::Ownership,
            EvidenceCategory::RoutinesAndViews,
            EvidenceCategory::RowPolicies,
        ] {
            assert!(
                snap.category_complete(cat),
                "{cat:?} incomplete: {:?}",
                snap.completeness.get(&cat)
            );
        }
        let m = snap
            .memberships
            .iter()
            .find(|m| m.member.as_str() == "SECSIM_U1" && m.role.as_str() == "SECSIM_ND")
            .expect("membership discovered");
        assert!(!m.options.default_active);
        let app = snap
            .memberships
            .iter()
            .find(|m| m.member.as_str() == "SECSIM_U1" && m.role.as_str() == "SECSIM_APP")
            .expect("app role membership");
        assert!(!app.options.can_set_role);

        let emp = "SECSIM_OWN.EMP";
        let cases: &[OracleCase] = &[
            (
                "SECSIM_U1",
                emp,
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.emp",
                Outcome::Allowed,
            ),
            (
                "SECSIM_U1",
                emp,
                "DELETE",
                None,
                "DELETE FROM secsim_own.emp WHERE 1 = 0",
                Outcome::Conditional,
            ),
            (
                "SECSIM_U1",
                emp,
                "UPDATE",
                None,
                "UPDATE secsim_own.emp SET name = name WHERE 1 = 0",
                Outcome::Conditional,
            ),
            (
                "SECSIM_U1",
                emp,
                "INSERT",
                None,
                "INSERT INTO secsim_own.emp (id) SELECT 9 FROM dual WHERE 1 = 0",
                Outcome::Conditional,
            ),
            (
                "SECSIM_ANY",
                emp,
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.emp",
                Outcome::Allowed,
            ),
            (
                "SECSIM_ANY",
                emp,
                "UPDATE",
                None,
                "UPDATE secsim_own.emp SET name = name WHERE 1 = 0",
                Outcome::Denied,
            ),
            (
                "SECSIM_SCH",
                emp,
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.emp",
                Outcome::Allowed,
            ),
            (
                "SECSIM_SCH",
                "SECSIM_OTH.DEPT",
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_oth.dept",
                Outcome::Denied,
            ),
            (
                "SECSIM_COL",
                emp,
                "UPDATE",
                Some("NAME"),
                "UPDATE secsim_own.emp SET name = name WHERE 1 = 0",
                Outcome::Allowed,
            ),
            (
                "SECSIM_COL",
                emp,
                "UPDATE",
                Some("SSN"),
                "UPDATE secsim_own.emp SET ssn = ssn WHERE 1 = 0",
                Outcome::Denied,
            ),
            (
                "SECSIM_PUB",
                emp,
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.emp",
                Outcome::Allowed,
            ),
            (
                "SECSIM_PUB",
                emp,
                "DELETE",
                None,
                "DELETE FROM secsim_own.emp WHERE 1 = 0",
                Outcome::Denied,
            ),
            (
                "SECSIM_PUB",
                "SECSIM_OWN.SECRET",
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.secret",
                Outcome::Denied,
            ),
            (
                "SECSIM_PUB",
                "SECSIM_OWN.INV_PROC",
                "EXECUTE",
                None,
                "BEGIN secsim_own.inv_proc; END;",
                Outcome::Denied,
            ),
            (
                "SECSIM_OWN",
                "SECSIM_OWN.V_DEPT",
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.v_dept",
                Outcome::Denied,
            ),
            (
                "SECSIM_OWN",
                "SECSIM_OWN.lower_t",
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.\"lower_t\"",
                Outcome::Allowed,
            ),
            // Lower-case typed names resolve to the stored upper-case catalog names.
            (
                "secsim_any",
                "secsim_own.emp",
                "SELECT",
                None,
                "SELECT COUNT(*) FROM secsim_own.emp",
                Outcome::Allowed,
            ),
        ];
        for (user, resource, action, column, sql, expected) in cases {
            let d = decide(&snap, user, resource, action, *column);
            assert_eq!(
                d.authorization, *expected,
                "{user} {action} {resource} {column:?}: {:?} / {:?}",
                d.limitations, d.winning_paths
            );
            let engine = run_as(&user.to_ascii_uppercase(), PW, &[sql]).await;
            let engine_allowed = engine.is_ok();
            assert_eq!(
                engine_allowed,
                *expected == Outcome::Allowed,
                "engine disagrees for {user} {action} {resource}: {engine:?}"
            );
        }

        // Locked account: simulator denies, login fails.
        assert_eq!(
            decide(&snap, "SECSIM_LOCK", "SYSTEM", "CREATE SESSION", None).authorization,
            Outcome::Denied
        );
        assert!(
            run_as("SECSIM_LOCK", PW, &["SELECT 1 FROM dual"])
                .await
                .is_err()
        );

        // CONDITIONAL roles really are one activation away (and the application role is not SET-able).
        run_as(
            "SECSIM_U1",
            PW,
            &[
                "SET ROLE secsim_nd",
                "DELETE FROM secsim_own.emp WHERE 1 = 0",
            ],
        )
        .await
        .expect("SET ROLE secsim_nd enables DELETE");
        run_as(
            "SECSIM_U1",
            PW,
            &[
                "SET ROLE secsim_pw IDENTIFIED BY \"RolePw_1\"",
                "UPDATE secsim_own.emp SET name = name WHERE 1 = 0",
            ],
        )
        .await
        .expect("password role enables UPDATE");
        assert!(
            run_as("SECSIM_U1", PW, &["SET ROLE secsim_app"])
                .await
                .is_err()
        );
        let session = SessionContext {
            activated_roles: Some(vec![NativeId::new("SECSIM_ND")]),
            ..Default::default()
        };
        let d = adapter_for(DatabaseType::Oracle).evaluate(
            &snap,
            &AccessRequest::new("SECSIM_U1", emp, "DELETE").with_session(session),
        );
        assert_eq!(d.authorization, Outcome::Allowed);

        // Column grant without a column is column-scoped, not whole-table.
        assert_eq!(
            decide(&snap, "SECSIM_COL", emp, "UPDATE", None).authorization,
            Outcome::Conditional
        );

        // VPD statement types: the UPDATE/DELETE policy leaves SELECT untouched.
        let sel = decide(&snap, "SECSIM_PUB", "SECSIM_OWN.EMP2", "SELECT", None);
        assert_eq!(sel.authorization, Outcome::Allowed);
        assert!(
            sel.applied_policies.is_empty(),
            "{:?}",
            sel.applied_policies
        );
        assert_eq!(sel.row_access, DataOutcome::FullRows);
        assert_eq!(
            count_as("SECSIM_PUB", "SELECT COUNT(*) FROM secsim_own.emp2").await,
            1
        );
        let del = decide(&snap, "SECSIM_PUB", "SECSIM_OWN.EMP2", "DELETE", None);
        assert_eq!(del.applied_policies, vec!["SECSIM_UD_ONLY".to_string()]);
        assert_ne!(del.row_access, DataOutcome::FullRows);
        // SELECT policy on SECRET hides every row from the owner too.
        let secret = decide(&snap, "SECSIM_OWN", "SECSIM_OWN.SECRET", "SELECT", None);
        assert_eq!(secret.authorization, Outcome::Allowed);
        assert_eq!(secret.applied_policies, vec!["SECSIM_SEL".to_string()]);
        assert_eq!(
            count_as("SECSIM_OWN", "SELECT COUNT(*) FROM secsim_own.secret").await,
            0
        );

        // Bounded-read probe on a typed lower-case name runs as written.
        let plan = adapter_for(DatabaseType::Oracle)
            .plan_probe(
                &snap,
                &AccessRequest::new("SECSIM_ANY", "secsim_own.emp", "SELECT"),
                ProbeKind::BoundedRead,
            )
            .expect("probe plan");
        run_as("SECSIM_ANY", PW, &[plan.statements[0].as_str()])
            .await
            .expect("probe SQL valid");
        let plan = adapter_for(DatabaseType::Oracle)
            .plan_probe(
                &snap,
                &AccessRequest::new("SECSIM_OWN", "SECSIM_OWN.lower_t", "SELECT"),
                ProbeKind::BoundedRead,
            )
            .expect("probe plan");
        run_as("SECSIM_OWN", PW, &[plan.statements[0].as_str()])
            .await
            .expect("quoted lower-case probe SQL valid");

        // Rendered change scripts run as written.
        let script = adapter_for(DatabaseType::Oracle)
            .render_change(&HypotheticalChange::GrantPrivilege {
                subject: NativeId::new("secsim_pub"),
                resource: NativeId::new("secsim_own.emp"),
                action: NativeAction::new("delete"),
                columns: Vec::new(),
                with_grant_option: false,
            })
            .expect("script");
        for sql in script.forward_sql.iter().chain(&script.rollback_guidance) {
            execute_batch_on_client(&client, sql.trim_end_matches(';'))
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }

        // A non-DBA collector falls back to USER_/ALL_ views: other users' access is UNKNOWN, not DENIED.
        let limited = discover(&profile("SECSIM_PUB", PW).unwrap()).await;
        assert!(!limited.category_complete(EvidenceCategory::ObjectPermissions));
        assert!(!limited.partial_errors.is_empty());
        let other = decide(&limited, "SECSIM_ANY", emp, "UPDATE", None);
        assert_eq!(
            other.authorization,
            Outcome::Unknown,
            "{:?}",
            other.limitations
        );
        let own = decide(&limited, "SECSIM_PUB", emp, "SELECT", None);
        assert_eq!(own.authorization, Outcome::Allowed);

        for sql in DROPS {
            let _ = execute_batch_on_client(&client, sql).await;
        }
    }
}

// ---------------------------------------------------------------------------
// ClickHouse
// ---------------------------------------------------------------------------

mod clickhouse_live {
    use super::*;
    use sqlly_engines::clickhouse::{
        execute_batch_on_client, open_client, profile_from_url, query_rows_on_client,
    };

    const USERS: &[&str] = &[
        "u_col", "u_rev", "u_glob", "u_mix", "u_role", "u_nodef", "x1", "x2", "x3",
    ];

    fn drops() -> Vec<String> {
        let mut s = vec![
            "DROP ROW POLICY IF EXISTS pa ON secsim.a".to_string(),
            "DROP ROW POLICY IF EXISTS pb ON secsim.b".to_string(),
            "DROP ROW POLICY IF EXISTS pc1 ON secsim.c".to_string(),
            "DROP ROW POLICY IF EXISTS pc2 ON secsim.c".to_string(),
            "DROP DATABASE IF EXISTS secsim".to_string(),
        ];
        for u in USERS {
            s.push(format!("DROP USER IF EXISTS secsim_{u}"));
        }
        for r in ["r_read", "r_nested", "r_all", "rr"] {
            s.push(format!("DROP ROLE IF EXISTS secsim_{r}"));
        }
        s
    }

    fn setup() -> Vec<String> {
        let mut s = drops();
        s.extend(
            [
                "CREATE DATABASE secsim",
                "CREATE TABLE secsim.t (id UInt32, a String, ssn String) ENGINE = MergeTree ORDER BY id",
                "INSERT INTO secsim.t VALUES (1, 'x', '111'), (2, 'y', '222')",
                "CREATE TABLE secsim.t2 (id UInt32) ENGINE = MergeTree ORDER BY id",
                "CREATE TABLE secsim.a (id UInt32, tenant UInt32) ENGINE = MergeTree ORDER BY id",
                "INSERT INTO secsim.a VALUES (1, 1), (2, 2), (3, 3)",
                "CREATE TABLE secsim.b AS secsim.a",
                "INSERT INTO secsim.b VALUES (1, 1), (2, 2), (3, 3)",
                "CREATE TABLE secsim.c AS secsim.a",
                "INSERT INTO secsim.c VALUES (1, 1), (2, 2), (3, 3)",
                "CREATE ROLE secsim_r_read",
                "CREATE ROLE secsim_r_nested",
                "CREATE ROLE secsim_r_all",
                "CREATE ROLE secsim_rr",
                "GRANT SELECT ON secsim.t TO secsim_r_nested",
                "GRANT secsim_r_nested TO secsim_r_read",
                "GRANT SELECT ON secsim.* TO secsim_r_all",
            ]
            .map(str::to_string),
        );
        for u in USERS {
            s.push(format!("CREATE USER secsim_{u} IDENTIFIED BY 'p'"));
        }
        s.extend(
            [
                "GRANT SELECT(a) ON secsim.t TO secsim_u_col",
                "GRANT SELECT ON secsim.* TO secsim_u_rev",
                "REVOKE SELECT(ssn) ON secsim.t FROM secsim_u_rev",
                "GRANT SELECT ON *.* TO secsim_u_glob",
                "REVOKE SELECT ON secsim.* FROM secsim_u_glob",
                "GRANT SELECT ON secsim.t2 TO secsim_u_glob",
                "GRANT SELECT ON secsim.* TO secsim_u_mix",
                "REVOKE SELECT ON secsim.t FROM secsim_u_mix",
                "GRANT secsim_r_all TO secsim_u_mix",
                "GRANT secsim_r_read TO secsim_u_role",
                "GRANT secsim_r_read TO secsim_u_nodef",
                "SET DEFAULT ROLE NONE TO secsim_u_nodef",
                "GRANT SELECT ON secsim.* TO secsim_x1, secsim_x2, secsim_x3",
                "GRANT secsim_rr TO secsim_x2",
                "CREATE ROW POLICY pa ON secsim.a USING tenant = 1 TO secsim_x1",
                "CREATE ROW POLICY pb ON secsim.b AS RESTRICTIVE USING tenant < 3 TO ALL EXCEPT secsim_x3",
                "CREATE ROW POLICY pc1 ON secsim.c USING tenant = 1 TO secsim_rr",
                "CREATE ROW POLICY pc2 ON secsim.c AS RESTRICTIVE USING id >= 2 TO secsim_x1",
            ]
            .map(str::to_string),
        );
        s
    }

    fn user_url(admin_url: &str, user: &str) -> String {
        let mut u = url::Url::parse(admin_url).expect("url");
        u.set_username(user).expect("user");
        u.set_password(Some("p")).expect("pw");
        u.to_string()
    }

    async fn run_as(
        admin_url: &str,
        user: &str,
        statements: &[&str],
    ) -> Result<Vec<Vec<CellValue>>, String> {
        let p = profile_from_url("secsim-user", &user_url(admin_url, user))
            .map_err(|e| e.to_string())?;
        let client = open_client(&p).await.map_err(|e| e.to_string())?;
        let (last, init) = statements.split_last().expect("statement");
        for sql in init {
            execute_batch_on_client(&client, sql)
                .await
                .map_err(|e| e.to_string())?;
        }
        query_rows_on_client(&client, last)
            .await
            .map(|rs| rs.rows)
            .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn clickhouse_verdicts_match_engine() {
        if !live_enabled() {
            eprintln!("skipping: set SQLLY_SECSIM_LIVE=1 to run");
            return;
        }
        let Ok(urls) = std::env::var("SQLLY_SECSIM_CLICKHOUSE_URLS") else {
            eprintln!("skipping: SQLLY_SECSIM_CLICKHOUSE_URLS not set");
            return;
        };
        for admin_url in urls.split(',').map(str::trim).filter(|u| !u.is_empty()) {
            let admin = profile_from_url("secsim-admin", admin_url).expect("admin url");
            let client = open_client(&admin).await.expect("admin connect");
            for sql in setup() {
                execute_batch_on_client(&client, &sql)
                    .await
                    .unwrap_or_else(|e| panic!("setup failed: {sql}\n{e}"));
            }

            let snap = discover(&admin).await;
            let version = snap.engine_version.raw.clone();
            eprintln!(
                "ClickHouse {version} partial errors: {:?}",
                snap.partial_errors
            );
            assert!(
                snap.partial_errors.is_empty(),
                "{version}: {:?}",
                snap.partial_errors
            );
            assert!(
                snap.category_complete(EvidenceCategory::RoleMemberships),
                "{version}"
            );
            assert!(
                snap.memberships
                    .iter()
                    .any(|m| m.member.as_str() == "secsim_u_role" && m.options.default_active),
                "{version}: role_grants not loaded"
            );
            assert!(
                snap.memberships
                    .iter()
                    .any(|m| m.member.as_str() == "secsim_u_nodef" && !m.options.default_active),
                "{version}: non-default role grant not loaded"
            );

            let adapter = adapter_for(DatabaseType::ClickHouse);
            let cases: &[(&str, &str, Option<&str>, &str, Outcome)] = &[
                (
                    "u_col",
                    "secsim.t",
                    Some("a"),
                    "SELECT a FROM secsim.t",
                    Outcome::Allowed,
                ),
                (
                    "u_col",
                    "secsim.t",
                    Some("ssn"),
                    "SELECT ssn FROM secsim.t",
                    Outcome::Denied,
                ),
                (
                    "u_col",
                    "secsim.t",
                    None,
                    "SELECT * FROM secsim.t",
                    Outcome::Conditional,
                ),
                (
                    "u_rev",
                    "secsim.t",
                    Some("a"),
                    "SELECT a FROM secsim.t",
                    Outcome::Allowed,
                ),
                (
                    "u_rev",
                    "secsim.t",
                    Some("ssn"),
                    "SELECT ssn FROM secsim.t",
                    Outcome::Denied,
                ),
                (
                    "u_rev",
                    "secsim.t",
                    None,
                    "SELECT * FROM secsim.t",
                    Outcome::Conditional,
                ),
                (
                    "u_rev",
                    "secsim.t2",
                    None,
                    "SELECT * FROM secsim.t2",
                    Outcome::Allowed,
                ),
                (
                    "u_glob",
                    "secsim.t",
                    None,
                    "SELECT * FROM secsim.t",
                    Outcome::Denied,
                ),
                (
                    "u_glob",
                    "secsim.t2",
                    None,
                    "SELECT * FROM secsim.t2",
                    Outcome::Allowed,
                ),
                (
                    "u_mix",
                    "secsim.t",
                    None,
                    "SELECT * FROM secsim.t",
                    Outcome::Allowed,
                ),
                (
                    "u_role",
                    "secsim.t",
                    None,
                    "SELECT * FROM secsim.t",
                    Outcome::Allowed,
                ),
                (
                    "u_nodef",
                    "secsim.t",
                    None,
                    "SELECT * FROM secsim.t",
                    Outcome::Conditional,
                ),
                (
                    "u_role",
                    "secsim.t",
                    None,
                    "INSERT INTO secsim.t SELECT * FROM secsim.t WHERE 0",
                    Outcome::Denied,
                ),
            ];
            for (user, resource, column, sql, expected) in cases {
                let principal = format!("secsim_{user}");
                let action = if sql.starts_with("INSERT") {
                    "INSERT"
                } else {
                    "SELECT"
                };
                let mut req = AccessRequest::new(principal.as_str(), *resource, action);
                if let Some(c) = column {
                    req = req.with_column(*c);
                }
                let d = adapter.evaluate(&snap, &req);
                assert_eq!(
                    d.authorization, *expected,
                    "{version} {principal} {resource} {column:?}: {:?} {:?}",
                    d.limitations, d.winning_paths
                );
                let engine = run_as(admin_url, &principal, &[sql]).await;
                assert_eq!(
                    engine.is_ok(),
                    *expected == Outcome::Allowed,
                    "{version}: engine disagrees for {principal} {sql}: {engine:?}"
                );
            }

            // CONDITIONAL is one step away: column-free reads work, SET ROLE enables the role.
            for user in ["u_col", "u_rev"] {
                run_as(
                    admin_url,
                    &format!("secsim_{user}"),
                    &["SELECT count() FROM secsim.t"],
                )
                .await
                .expect("column-free read allowed");
            }
            run_as(
                admin_url,
                "secsim_u_nodef",
                &["SET ROLE secsim_r_read", "SELECT * FROM secsim.t"],
            )
            .await
            .expect("SET ROLE enables the non-default role");

            // Row policies: targeting, EXCEPT, permissive OR / restrictive AND.
            for user in ["x1", "x2", "x3"] {
                let principal = format!("secsim_{user}");
                for table in ["a", "b", "c"] {
                    let resource = format!("secsim.{table}");
                    let d = adapter.evaluate(
                        &snap,
                        &AccessRequest::new(principal.as_str(), resource.as_str(), "SELECT"),
                    );
                    assert_eq!(d.authorization, Outcome::Allowed);
                    let rows = run_as(
                        admin_url,
                        &principal,
                        &[&format!("SELECT count() FROM {resource}")],
                    )
                    .await
                    .expect("select");
                    let visible = count_of(&rows);
                    assert_eq!(
                        d.row_access == DataOutcome::FilteredRows,
                        visible < 3,
                        "{version} {principal} {resource}: simulator {:?} {:?}, engine sees {visible} of 3",
                        d.row_access,
                        d.applied_policies
                    );
                }
            }

            // Rendered scripts and CHECK GRANT probes are valid on this server.
            let script = adapter
                .render_change(&HypotheticalChange::DenyPrivilege {
                    subject: NativeId::new("secsim_u_rev"),
                    resource: NativeId::new("secsim.t"),
                    action: NativeAction::new("select"),
                    columns: vec!["a".to_string()],
                })
                .expect("script");
            for sql in script.forward_sql.iter().chain(&script.rollback_guidance) {
                execute_batch_on_client(&client, sql.trim_end_matches(';'))
                    .await
                    .unwrap_or_else(|e| panic!("{version} {sql}: {e}"));
            }
            // CHECK GRANT exists from 24.11; older servers get an Unsupported plan instead of bad SQL.
            let probe = adapter.plan_probe(
                &snap,
                &AccessRequest::new("secsim_u_col", "secsim.t", "SELECT").with_column("a"),
                ProbeKind::NativePermissionCheck,
            );
            let (major, minor) = (
                snap.engine_version.major.unwrap_or(0),
                snap.engine_version.minor.unwrap_or(0),
            );
            if major > 24 || (major == 24 && minor >= 11) {
                let probe = probe.expect("probe");
                let rows = run_as(admin_url, "secsim_u_col", &[probe.statements[0].as_str()])
                    .await
                    .unwrap_or_else(|e| panic!("{version} CHECK GRANT: {e}"));
                assert_eq!(count_of(&rows), 1, "{version} CHECK GRANT result");
            } else {
                assert!(
                    matches!(probe, Err(ProbeError::Unsupported { .. })),
                    "{version}"
                );
                assert!(
                    run_as(
                        admin_url,
                        "secsim_u_col",
                        &["CHECK GRANT SELECT(a) ON secsim.t"]
                    )
                    .await
                    .is_err(),
                    "{version} unexpectedly supports CHECK GRANT"
                );
            }

            for sql in drops() {
                let _ = execute_batch_on_client(&client, &sql).await;
            }
        }
    }
}
