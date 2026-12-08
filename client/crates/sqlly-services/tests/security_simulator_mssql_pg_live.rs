//! Live proof that the SQL Server and PostgreSQL Security Simulator adapters agree with the
//! engines. Each test builds principals, grants, denies, RLS, masks, and modules on a
//! throwaway database, discovers them through the real adapter + `QueryExecutor`, then runs
//! every modelled statement as the principal (EXECUTE AS on SQL Server, a direct login on
//! PostgreSQL) and asserts the simulator's verdict matches what the engine did.
//!
//! Skips unless `SQLLY_SECSIM_LIVE=1` and the engine's variables are set:
//! - SQL Server: `SQLLY_SECSIM_MSSQL_SERVER`, `_PORT`, `_USER` (a sysadmin), `_PASSWORD`
//! - PostgreSQL: `SQLLY_SECSIM_PG_SERVER`, `_PORT`, `_USER` (a superuser), `_PASSWORD`
//!
//! Both tests own a `secsim_live` database (and `sslive_*` logins/roles) they drop and
//! recreate.

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::security_simulator::{
    AccessRequest, CancelToken, DataOutcome, DiscoveryScope, EvidenceCategory,
    ExecutionSecurityMode, NativeId, Outcome, SecuritySnapshot, SessionContext, adapter_for,
};
use sqlly_services::{QueryEvent, Services};

const DB: &str = "secsim_live";

fn env_profile(
    prefix: &str,
    db: DatabaseType,
    default_port: u16,
    database: Option<&str>,
    user_override: Option<&str>,
) -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_SECSIM_LIVE").ok().as_deref() != Some("1") {
        return None;
    }
    let server = std::env::var(format!("{prefix}_SERVER")).ok()?;
    let user = match user_override {
        Some(u) => u.to_string(),
        None => std::env::var(format!("{prefix}_USER")).ok()?,
    };
    std::env::var(format!("{prefix}_PASSWORD")).ok()?;
    let mut p = ConnectionProfile::sql_login(
        "secsim-live",
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: format!("{prefix}_PASSWORD"),
        },
    );
    p.port = std::env::var(format!("{prefix}_PORT"))
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default_port);
    p.database = database.map(str::to_string);
    p.database_type = db;
    p.encrypt = matches!(db, DatabaseType::SqlServer);
    p.trust_server_certificate = true;
    Some(p)
}

/// Runs `sql` and returns every row of every result set; `Err` carries the engine error.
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

fn text(rows: &[Vec<CellValue>]) -> String {
    match rows.last().and_then(|r| r.first()) {
        Some(CellValue::String(s)) => s.clone(),
        Some(CellValue::I64(n)) => n.to_string(),
        Some(other) => format!("{other:?}"),
        None => String::new(),
    }
}

async fn discover(services: &Services, profile: &ConnectionProfile) -> SecuritySnapshot {
    let adapter = adapter_for(profile.database_type);
    adapter
        .discover(
            &*services.queries,
            profile,
            &DiscoveryScope::for_profile(profile),
            &CancelToken::new(),
        )
        .await
}

fn verdict(
    snap: &SecuritySnapshot,
    request: AccessRequest,
) -> sqlly_services::security_simulator::Decision {
    adapter_for(snap.database_type).evaluate(snap, &request)
}

/// The engine's answer for `stmt` (which must set `@r`) run as a user or login.
async fn mssql_as(
    services: &Services,
    profile: &ConnectionProfile,
    as_login: bool,
    who: &str,
    stmt: &str,
) -> String {
    let ctx = if as_login { "LOGIN" } else { "USER" };
    let who = who.replace('\'', "''");
    let sql = format!(
        "SET NOCOUNT ON; DECLARE @r nvarchar(4000), @as bit = 0; \
         BEGIN TRY EXECUTE AS {ctx} = N'{who}'; SET @as = 1; {stmt}; END TRY \
         BEGIN CATCH SET @r = N'ERR ' + ERROR_MESSAGE(); END CATCH; \
         IF @as = 1 REVERT; SELECT @r;"
    );
    text(&run(services, profile, &sql).await.expect("probe batch"))
}

const MSSQL_SETUP: &[&str] = &[
    "IF DB_ID(N'secsim_live') IS NOT NULL BEGIN ALTER DATABASE secsim_live SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE secsim_live; END",
    "DECLARE @s nvarchar(max) = N''; SELECT @s += N'DROP LOGIN ' + QUOTENAME(name) + N'; ' FROM sys.server_principals WHERE name LIKE N'sslive[_]%'; EXEC (@s);",
    "CREATE DATABASE secsim_live",
    "CREATE LOGIN sslive_owner_member WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     CREATE LOGIN sslive_ctrlsrv WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     CREATE LOGIN sslive_ctrlsrv_nouser WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     CREATE LOGIN sslive_sysadm WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     CREATE LOGIN sslive_saus WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     CREATE LOGIN sslive_saus_nouser WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     CREATE LOGIN sslive_nouser WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     CREATE LOGIN sslive_collector WITH PASSWORD = N'Pw!12345678', CHECK_POLICY = OFF; \
     GRANT CONTROL SERVER TO sslive_ctrlsrv; GRANT CONTROL SERVER TO sslive_ctrlsrv_nouser; \
     ALTER SERVER ROLE sysadmin ADD MEMBER sslive_sysadm; \
     GRANT SELECT ALL USER SECURABLES TO sslive_saus; GRANT SELECT ALL USER SECURABLES TO sslive_saus_nouser; \
     GRANT CONNECT ANY DATABASE TO sslive_saus_nouser;",
    "USE secsim_live; \
     CREATE USER u_owner_member FOR LOGIN sslive_owner_member; CREATE USER u_ctrlsrv FOR LOGIN sslive_ctrlsrv; \
     CREATE USER u_sysadm FOR LOGIN sslive_sysadm; CREATE USER u_saus FOR LOGIN sslive_saus; \
     CREATE USER u_collector FOR LOGIN sslive_collector; \
     CREATE USER u_plain WITHOUT LOGIN; CREATE USER u_schemaowner WITHOUT LOGIN; CREATE USER u_rolemember WITHOUT LOGIN; \
     CREATE USER u_colgrant WITHOUT LOGIN; CREATE USER u_cg_same WITHOUT LOGIN; CREATE USER u_denyreader WITHOUT LOGIN; \
     CREATE USER u_schemadeny WITHOUT LOGIN; CREATE USER u_ctrl_deny WITHOUT LOGIN; CREATE USER u_alter WITHOUT LOGIN; \
     CREATE USER u_ctrl_obj WITHOUT LOGIN; CREATE USER u_dbgrant WITHOUT LOGIN; CREATE USER u_coldeny WITHOUT LOGIN; \
     CREATE USER u_unmask_other WITHOUT LOGIN; CREATE USER u_unmask_col WITHOUT LOGIN; CREATE USER u_unmask_db WITHOUT LOGIN; \
     CREATE USER u_unmask_sch WITHOUT LOGIN; CREATE USER u_dbo_member WITHOUT LOGIN; CREATE USER u_caller WITHOUT LOGIN; \
     CREATE USER u_noconnect WITHOUT LOGIN; \
     CREATE ROLE r_deny; CREATE ROLE r_owner; \
     ALTER ROLE db_owner ADD MEMBER u_owner_member; ALTER ROLE db_owner ADD MEMBER u_dbo_member; \
     ALTER ROLE r_deny ADD MEMBER u_colgrant; ALTER ROLE db_denydatareader ADD MEMBER u_denyreader; \
     ALTER ROLE r_owner ADD MEMBER u_rolemember;",
    "USE secsim_live; EXEC (N'CREATE SCHEMA s1 AUTHORIZATION u_schemaowner'); EXEC (N'CREATE SCHEMA s2 AUTHORIZATION r_owner'); EXEC (N'CREATE SCHEMA sec');",
    "USE secsim_live; \
     CREATE TABLE dbo.t (id int, secret nvarchar(50) MASKED WITH (FUNCTION = 'default()'), c2 int); \
     INSERT dbo.t VALUES (1, N'hidden', 2); \
     CREATE TABLE dbo.t_other (id int); CREATE TABLE s1.t (id int); CREATE TABLE s2.t (id int); \
     INSERT s1.t VALUES (1); INSERT s2.t VALUES (1); \
     CREATE TABLE dbo.rls_t (id int); INSERT dbo.rls_t VALUES (1), (99);",
    "USE secsim_live; \
     DENY SELECT ON dbo.t TO u_owner_member; DENY SELECT ON dbo.t TO u_ctrlsrv; DENY SELECT ON dbo.t TO u_sysadm; \
     DENY SELECT ON dbo.t TO r_deny; GRANT SELECT ON dbo.t(id) TO u_colgrant; \
     DENY SELECT ON dbo.t TO u_cg_same; GRANT SELECT ON dbo.t(id) TO u_cg_same; \
     GRANT SELECT ON dbo.t(id) TO u_denyreader; \
     DENY SELECT ON SCHEMA::dbo TO u_schemadeny; GRANT SELECT ON dbo.t(id) TO u_schemadeny; \
     DENY CONTROL ON dbo.t TO u_ctrl_deny; GRANT SELECT ON dbo.t TO u_ctrl_deny; \
     GRANT ALTER ON dbo.t TO u_alter; GRANT CONTROL ON dbo.t TO u_ctrl_obj; GRANT SELECT TO u_dbgrant; \
     GRANT SELECT ON dbo.t TO u_coldeny; DENY SELECT ON dbo.t(secret) TO u_coldeny; \
     GRANT SELECT ON dbo.t TO u_unmask_other; GRANT UNMASK ON dbo.t_other TO u_unmask_other; \
     GRANT SELECT ON dbo.t TO u_unmask_col; GRANT UNMASK ON dbo.t(secret) TO u_unmask_col; \
     GRANT SELECT ON dbo.t TO u_unmask_db; GRANT UNMASK TO u_unmask_db; DENY UNMASK ON dbo.t(secret) TO u_unmask_db; \
     GRANT SELECT ON dbo.t TO u_unmask_sch; GRANT UNMASK ON SCHEMA::dbo TO u_unmask_sch; \
     GRANT SELECT ON dbo.t TO u_noconnect; REVOKE CONNECT FROM u_noconnect;",
    "USE secsim_live; EXEC (N'CREATE VIEW dbo.v_chain AS SELECT id FROM dbo.t'); \
     EXEC (N'CREATE VIEW s1.v_broken AS SELECT id FROM dbo.t'); \
     EXEC (N'CREATE PROCEDURE dbo.p_chain AS SELECT COUNT(*) FROM dbo.t'); \
     EXEC (N'CREATE PROCEDURE dbo.p_dyn AS EXEC sp_executesql N''SELECT COUNT(*) FROM dbo.t'''); \
     EXEC (N'CREATE PROCEDURE dbo.p_dyn_owner WITH EXECUTE AS OWNER AS EXEC (''SELECT COUNT(*) FROM dbo.t'')'); \
     EXEC (N'CREATE PROCEDURE dbo.p_signed AS EXEC sp_executesql N''SELECT COUNT(*) FROM dbo.t'''); \
     EXEC (N'CREATE PROCEDURE dbo.p_cyc1 @n int AS BEGIN DECLARE @m int = @n - 1; IF @n > 0 EXEC dbo.p_cyc2 @m; END'); \
     EXEC (N'CREATE PROCEDURE dbo.p_cyc2 @n int AS BEGIN DECLARE @m int = @n - 1; IF @n > 0 EXEC dbo.p_cyc1 @m; END'); \
     EXEC (N'CREATE FUNCTION sec.fn_pred(@id int) RETURNS TABLE WITH SCHEMABINDING AS RETURN SELECT 1 AS ok WHERE @id = 99');",
    "USE secsim_live; \
     CREATE CERTIFICATE c_sign ENCRYPTION BY PASSWORD = 'Cert!Pw12345' WITH SUBJECT = 'sign'; \
     CREATE USER u_cert FROM CERTIFICATE c_sign; GRANT SELECT ON dbo.t TO u_cert; \
     ADD SIGNATURE TO dbo.p_signed BY CERTIFICATE c_sign WITH PASSWORD = 'Cert!Pw12345'; \
     GRANT SELECT ON dbo.v_chain TO u_caller; GRANT SELECT ON s1.v_broken TO u_caller; \
     GRANT EXECUTE ON dbo.p_chain TO u_caller; GRANT EXECUTE ON dbo.p_dyn TO u_caller; \
     GRANT EXECUTE ON dbo.p_dyn_owner TO u_caller; GRANT EXECUTE ON dbo.p_signed TO u_caller; \
     GRANT EXECUTE ON dbo.p_cyc1 TO u_caller; GRANT EXECUTE ON dbo.p_cyc2 TO u_caller; \
     GRANT SELECT ON dbo.rls_t TO u_plain; GRANT INSERT ON dbo.rls_t TO u_plain;",
    "USE secsim_live; EXEC (N'CREATE SECURITY POLICY sec.pol ADD FILTER PREDICATE sec.fn_pred(id) ON dbo.rls_t, ADD BLOCK PREDICATE sec.fn_pred(id) ON dbo.rls_t WITH (STATE = ON)');",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlserver_simulator_matches_engine() {
    let Some(master) = env_profile(
        "SQLLY_SECSIM_MSSQL",
        DatabaseType::SqlServer,
        1433,
        Some("master"),
        None,
    ) else {
        eprintln!("skipping: SQLLY_SECSIM_LIVE=1 and SQLLY_SECSIM_MSSQL_* env vars not set");
        return;
    };
    let services = Services::new();
    for batch in MSSQL_SETUP {
        exec(&services, &master, batch).await;
    }
    // Fresh profiles (new connection ids) so pooled sessions never cross databases.
    let profile = env_profile(
        "SQLLY_SECSIM_MSSQL",
        DatabaseType::SqlServer,
        1433,
        Some(DB),
        None,
    )
    .expect("profile");
    let snap = discover(&services, &profile).await;
    assert!(snap.partial_errors.is_empty(), "{:?}", snap.partial_errors);
    assert!(snap.engine_version.major.is_some_and(|m| m >= 16));

    // Server scope and module metadata are discovered, not just hand-built.
    assert!(
        snap.principal(&NativeId::new("server:sslive_sysadm"))
            .is_some()
    );
    assert!(snap.memberships.iter().any(
        |m| m.member.as_str() == "server:sslive_sysadm" && m.role.as_str() == "server:sysadmin"
    ));
    assert!(
        snap.grants
            .iter()
            .any(|g| g.subject.as_str() == "server:sslive_ctrlsrv"
                && g.action.as_str() == "CONTROL SERVER")
    );
    assert!(snap.category_complete(EvidenceCategory::ServerPermissions));
    assert!(!snap.config.sqlserver_common_criteria);
    let res = |id: &str| {
        snap.resource(&NativeId::new(id))
            .unwrap_or_else(|| panic!("{id} discovered"))
    };
    assert!(
        res("dbo.p_chain")
            .attributes
            .dependencies
            .contains(&NativeId::new("dbo.t"))
    );
    assert!(res("dbo.p_dyn").attributes.has_dynamic_sql);
    assert!(!res("dbo.p_chain").attributes.has_dynamic_sql);
    assert!(res("dbo.p_signed").attributes.is_signed_module);
    assert_eq!(
        res("dbo.p_signed").attributes.signing_principal,
        Some(NativeId::new("u_cert"))
    );
    assert_eq!(
        res("dbo.p_dyn_owner").attributes.security_mode,
        Some(ExecutionSecurityMode::Definer {
            run_as: NativeId::new("dbo"),
            roles_disabled: false
        })
    );
    assert_eq!(
        res("s1.v_broken").attributes.owner,
        Some(NativeId::new("u_schemaowner"))
    );
    assert!(
        res("dbo.p_cyc1")
            .attributes
            .dependencies
            .contains(&NativeId::new("dbo.p_cyc2"))
    );

    let count_t = "DECLARE @x int; SELECT @x = COUNT(*) FROM dbo.t; SET @r = N'OK'";
    let col =
        |c: &str| format!("DECLARE @x int; SELECT @x = COUNT({c}) FROM dbo.t; SET @r = N'OK'");
    // (evaluated principal, run as login?, engine principal, resource, action, column, statement)
    type MssqlCase<'a> = (
        &'a str,
        bool,
        &'a str,
        &'a str,
        &'a str,
        Option<&'a str>,
        String,
    );
    let cases: Vec<MssqlCase> = vec![
        (
            "u_owner_member",
            false,
            "u_owner_member",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_dbo_member",
            false,
            "u_dbo_member",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_schemaowner",
            false,
            "u_schemaowner",
            "s1.t",
            "SELECT",
            None,
            "DECLARE @x int; SELECT @x = COUNT(*) FROM s1.t; SET @r = N'OK'".into(),
        ),
        (
            "u_rolemember",
            false,
            "u_rolemember",
            "s2.t",
            "SELECT",
            None,
            "DECLARE @x int; SELECT @x = COUNT(*) FROM s2.t; SET @r = N'OK'".into(),
        ),
        (
            "u_colgrant",
            false,
            "u_colgrant",
            "dbo.t",
            "SELECT",
            Some("id"),
            col("id"),
        ),
        (
            "u_cg_same",
            false,
            "u_cg_same",
            "dbo.t",
            "SELECT",
            Some("id"),
            col("id"),
        ),
        (
            "u_cg_same",
            false,
            "u_cg_same",
            "dbo.t",
            "SELECT",
            Some("c2"),
            col("c2"),
        ),
        (
            "u_denyreader",
            false,
            "u_denyreader",
            "dbo.t",
            "SELECT",
            Some("id"),
            col("id"),
        ),
        (
            "u_schemadeny",
            false,
            "u_schemadeny",
            "dbo.t",
            "SELECT",
            Some("id"),
            col("id"),
        ),
        (
            "u_ctrl_deny",
            false,
            "u_ctrl_deny",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_alter",
            false,
            "u_alter",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_ctrl_obj",
            false,
            "u_ctrl_obj",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_dbgrant",
            false,
            "u_dbgrant",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_coldeny",
            false,
            "u_coldeny",
            "dbo.t",
            "SELECT",
            Some("id"),
            col("id"),
        ),
        (
            "u_coldeny",
            false,
            "u_coldeny",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_coldeny",
            false,
            "u_coldeny",
            "dbo.t",
            "SELECT",
            Some("secret"),
            col("secret"),
        ),
        (
            "u_plain",
            false,
            "u_plain",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_caller",
            false,
            "u_caller",
            "dbo.v_chain",
            "SELECT",
            None,
            "DECLARE @x int; SELECT @x = COUNT(*) FROM dbo.v_chain; SET @r = N'OK'".into(),
        ),
        (
            "u_caller",
            false,
            "u_caller",
            "s1.v_broken",
            "SELECT",
            None,
            "DECLARE @x int; SELECT @x = COUNT(*) FROM s1.v_broken; SET @r = N'OK'".into(),
        ),
        (
            "u_caller",
            false,
            "u_caller",
            "dbo.p_chain",
            "EXECUTE",
            None,
            "DECLARE @t TABLE (n int); INSERT @t EXEC dbo.p_chain; SET @r = N'OK'".into(),
        ),
        (
            "u_caller",
            false,
            "u_caller",
            "dbo.p_signed",
            "EXECUTE",
            None,
            "DECLARE @t TABLE (n int); INSERT @t EXEC dbo.p_signed; SET @r = N'OK'".into(),
        ),
        (
            "u_caller",
            false,
            "u_caller",
            "dbo.p_dyn_owner",
            "EXECUTE",
            None,
            "DECLARE @t TABLE (n int); INSERT @t EXEC dbo.p_dyn_owner; SET @r = N'OK'".into(),
        ),
        // Server-level authority only exists on the login token, so these run as LOGIN.
        (
            "u_ctrlsrv",
            true,
            "sslive_ctrlsrv",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "server:sslive_ctrlsrv_nouser",
            true,
            "sslive_ctrlsrv_nouser",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_sysadm",
            true,
            "sslive_sysadm",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "u_saus",
            true,
            "sslive_saus",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "server:sslive_saus_nouser",
            true,
            "sslive_saus_nouser",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
        (
            "server:sslive_nouser",
            true,
            "sslive_nouser",
            "dbo.t",
            "SELECT",
            None,
            count_t.into(),
        ),
    ];
    let mut mismatches = Vec::new();
    for (principal, as_login, engine_who, resource, action, column, stmt) in &cases {
        let mut req = AccessRequest::new(*principal, *resource, *action);
        if let Some(c) = column {
            req = req.with_column(*c);
        }
        let dec = verdict(&snap, req);
        let actual = mssql_as(&services, &profile, *as_login, engine_who, stmt).await;
        let engine_allows = actual == "OK";
        let sim_allows = dec.authorization == Outcome::Allowed;
        eprintln!(
            "mssql {principal} {action} {resource}{}: simulator {:?}, engine {actual}",
            column.map(|c| format!("({c})")).unwrap_or_default(),
            dec.authorization
        );
        if engine_allows != sim_allows
            || !matches!(dec.authorization, Outcome::Allowed | Outcome::Denied)
        {
            mismatches.push(format!(
                "{principal} {action} {resource}{}: simulator {:?}, engine {actual}",
                column.map(|c| format!("({c})")).unwrap_or_default(),
                dec.authorization
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "simulator disagrees with SQL Server:\n{}",
        mismatches.join("\n")
    );

    // Dynamic SQL breaks the chain: the engine refuses, the simulator flags it CONDITIONAL.
    let dyn_dec = verdict(
        &snap,
        AccessRequest::new("u_caller", "dbo.p_dyn", "EXECUTE"),
    );
    assert_eq!(dyn_dec.authorization, Outcome::Conditional);
    let dyn_actual = mssql_as(
        &services,
        &profile,
        false,
        "u_caller",
        "DECLARE @t TABLE (n int); INSERT @t EXEC dbo.p_dyn; SET @r = N'OK'",
    )
    .await;
    assert!(dyn_actual.starts_with("ERR"), "{dyn_actual}");

    // A dependency cycle evaluates without recursing forever.
    let cyc = verdict(
        &snap,
        AccessRequest::new("u_caller", "dbo.p_cyc1", "EXECUTE"),
    );
    assert_eq!(cyc.authorization, Outcome::Unknown);

    // REVOKE CONNECT locks the user out even with an object grant.
    assert_eq!(
        verdict(&snap, AccessRequest::new("u_noconnect", "dbo.t", "SELECT")).authorization,
        Outcome::Denied
    );
    assert!(
        mssql_as(&services, &profile, false, "u_noconnect", count_t)
            .await
            .starts_with("ERR")
    );

    // Dynamic data masking: UNMASK resolves through scope, column, and DENY.
    for who in [
        "u_unmask_other",
        "u_unmask_col",
        "u_unmask_db",
        "u_unmask_sch",
        "u_ctrl_obj",
        "u_dbo_member",
    ] {
        let dec = verdict(
            &snap,
            AccessRequest::new(who, "dbo.t", "SELECT").with_column("secret"),
        );
        let value = mssql_as(
            &services,
            &profile,
            false,
            who,
            "SELECT TOP (1) @r = secret FROM dbo.t",
        )
        .await;
        let engine_masked = value == "xxxx";
        assert_eq!(
            dec.column_access == DataOutcome::Masked,
            engine_masked,
            "{who}: simulator {:?}, engine returned {value}",
            dec.column_access
        );
    }

    // RLS filters even sysadmin; the unscoped BLOCK predicate covers INSERT.
    let sa_rows = text(
        &run(&services, &profile, "SELECT COUNT(*) FROM dbo.rls_t")
            .await
            .expect("rls count"),
    );
    assert_eq!(sa_rows, "1");
    let sa_login = std::env::var("SQLLY_SECSIM_MSSQL_USER").unwrap_or_default();
    let sa_dec = verdict(
        &snap,
        AccessRequest::new(format!("server:{sa_login}"), "dbo.rls_t", "SELECT"),
    );
    assert_eq!(sa_dec.authorization, Outcome::Allowed);
    assert_eq!(sa_dec.row_access, DataOutcome::FilteredRows);
    let ins = verdict(&snap, AccessRequest::new("u_plain", "dbo.rls_t", "INSERT"));
    assert_eq!(ins.write_check_access, DataOutcome::FilteredRows);
    let blocked = mssql_as(
        &services,
        &profile,
        false,
        "u_plain",
        "INSERT dbo.rls_t VALUES (5); SET @r = N'OK'",
    )
    .await;
    assert!(blocked.contains("block predicate"), "{blocked}");

    // A low-privilege collector sees only its own rows, so missing grants are UNKNOWN.
    exec(
        &services,
        &profile,
        "GRANT SELECT ON dbo.t_other TO u_collector",
    )
    .await;
    let collector = env_profile(
        "SQLLY_SECSIM_MSSQL",
        DatabaseType::SqlServer,
        1433,
        Some(DB),
        Some("sslive_collector"),
    )
    .expect("collector profile");
    // The collector login reuses the admin password variable so the profile can sign in.
    let pw = std::env::var("SQLLY_SECSIM_MSSQL_PASSWORD")
        .unwrap_or_default()
        .replace('\'', "''");
    exec(
        &services,
        &master,
        &format!("ALTER LOGIN sslive_collector WITH PASSWORD = N'{pw}'"),
    )
    .await;
    let low = discover(&services, &collector).await;
    assert!(!low.category_complete(EvidenceCategory::ObjectPermissions));
    assert!(!low.category_complete(EvidenceCategory::ServerPermissions));
    assert!(low.principals.iter().all(|p| !p.attributes.is_orphaned));
    let unknown = verdict(&low, AccessRequest::new("u_dbgrant", "dbo.t", "SELECT"));
    assert_ne!(
        unknown.authorization,
        Outcome::Denied,
        "invisible grants must not read as DENIED"
    );

    // Generated change scripts run as-is on the engine.
    use sqlly_services::security_simulator::{HypotheticalChange, NativeAction};
    let adapter = adapter_for(DatabaseType::SqlServer);
    for change in [
        HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("u_plain"),
            resource: NativeId::new("schema:s2"),
            action: NativeAction::new("select"),
            columns: Vec::new(),
            with_grant_option: true,
        },
        HypotheticalChange::DenyPrivilege {
            subject: NativeId::new("u_plain"),
            resource: NativeId::new("database:current"),
            action: NativeAction::new("UNMASK"),
            columns: Vec::new(),
        },
        HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("u_plain"),
            resource: NativeId::new("dbo.t"),
            action: NativeAction::new("UPDATE"),
            columns: vec!["c2".to_string()],
            with_grant_option: false,
        },
        HypotheticalChange::AddRoleMember {
            member: NativeId::new("u_plain"),
            role: NativeId::new("r_deny"),
            options: Default::default(),
        },
    ] {
        let script = adapter.render_change(&change).expect("script");
        for stmt in script
            .forward_sql
            .iter()
            .chain(script.rollback_guidance.iter())
        {
            exec(&services, &profile, stmt).await;
        }
    }

    exec(&services, &master, "ALTER DATABASE secsim_live SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE secsim_live;").await;
    exec(&services, &master, MSSQL_SETUP[1]).await;
}

const PG_ROLES: &[&str] = &[
    "sslive_su_role",
    "sslive_byp_role",
    "sslive_su_member",
    "sslive_su_noset",
    "sslive_byp_member",
    "sslive_reader",
    "sslive_plain",
    "sslive_noinh",
    "sslive_inh_false",
    "sslive_r_data",
    "sslive_owner",
    "sslive_tbl_owner",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_simulator_matches_engine() {
    let Some(admin) = env_profile(
        "SQLLY_SECSIM_PG",
        DatabaseType::Postgres,
        5432,
        Some("postgres"),
        None,
    ) else {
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
        "DROP DATABASE IF EXISTS secsim_live WITH (FORCE)",
    )
    .await;
    for r in PG_ROLES {
        exec(&services, &admin, &format!("DROP ROLE IF EXISTS {r}")).await;
    }
    exec(&services, &admin, "CREATE DATABASE secsim_live").await;
    let profile = env_profile(
        "SQLLY_SECSIM_PG",
        DatabaseType::Postgres,
        5432,
        Some(DB),
        None,
    )
    .expect("profile");
    let setup = format!(
        "CREATE ROLE sslive_su_role SUPERUSER NOLOGIN; CREATE ROLE sslive_byp_role BYPASSRLS NOLOGIN; \
         CREATE ROLE sslive_r_data NOLOGIN; \
         CREATE ROLE sslive_su_member LOGIN PASSWORD '{pw}'; GRANT sslive_su_role TO sslive_su_member; \
         CREATE ROLE sslive_su_noset LOGIN PASSWORD '{pw}'; GRANT sslive_su_role TO sslive_su_noset WITH SET FALSE; \
         CREATE ROLE sslive_byp_member LOGIN PASSWORD '{pw}'; GRANT sslive_byp_role TO sslive_byp_member; \
         CREATE ROLE sslive_reader LOGIN PASSWORD '{pw}'; GRANT pg_read_all_data TO sslive_reader; \
         CREATE ROLE sslive_plain LOGIN PASSWORD '{pw}'; \
         CREATE ROLE sslive_noinh LOGIN NOINHERIT PASSWORD '{pw}'; GRANT sslive_r_data TO sslive_noinh WITH INHERIT TRUE; \
         CREATE ROLE sslive_inh_false LOGIN PASSWORD '{pw}'; GRANT sslive_r_data TO sslive_inh_false WITH INHERIT FALSE; \
         CREATE ROLE sslive_owner LOGIN PASSWORD '{pw}'; CREATE ROLE sslive_tbl_owner LOGIN PASSWORD '{pw}'; \
         CREATE SCHEMA app; CREATE SCHEMA hidden; \
         CREATE TABLE app.t (id int, tenant text, secret text); INSERT INTO app.t VALUES (1, 'a', 'x'), (2, 'b', 'y'); \
         CREATE TABLE hidden.h (id int); \
         GRANT USAGE ON SCHEMA app TO sslive_r_data, sslive_byp_member, sslive_byp_role, sslive_su_member, sslive_su_noset, sslive_plain, sslive_owner, sslive_tbl_owner; \
         GRANT SELECT ON app.t TO sslive_r_data, sslive_byp_member, sslive_byp_role; \
         GRANT SELECT (id) ON app.t TO sslive_plain; \
         ALTER TABLE app.t ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY p_a ON app.t FOR SELECT USING (tenant = 'a'); \
         CREATE TABLE app.owned (id int); ALTER TABLE app.owned OWNER TO sslive_owner; \
         REVOKE SELECT ON app.owned FROM sslive_owner; \
         CREATE TABLE app.rls_owned (id int); INSERT INTO app.rls_owned VALUES (1), (2); \
         ALTER TABLE app.rls_owned OWNER TO sslive_tbl_owner; ALTER TABLE app.rls_owned ENABLE ROW LEVEL SECURITY; \
         CREATE TABLE app.rls_forced (id int); INSERT INTO app.rls_forced VALUES (1), (2); \
         ALTER TABLE app.rls_forced OWNER TO sslive_tbl_owner; ALTER TABLE app.rls_forced ENABLE ROW LEVEL SECURITY; \
         ALTER TABLE app.rls_forced FORCE ROW LEVEL SECURITY; \
         GRANT SELECT ON app.rls_owned TO sslive_plain; \
         CREATE FUNCTION app.f() RETURNS int LANGUAGE sql AS 'SELECT 1';"
    );
    exec(&services, &profile, &setup).await;

    let snap = discover(&services, &profile).await;
    assert!(snap.partial_errors.is_empty(), "{:?}", snap.partial_errors);
    assert!(snap.engine_version.major.is_some_and(|m| m >= 16));
    assert!(
        snap.resource(&NativeId::new("app.f()")).is_some(),
        "functions are discovered"
    );
    assert!(
        snap.memberships
            .iter()
            .any(|m| m.member.as_str() == "sslive_reader" && m.role.as_str() == "pg_read_all_data")
    );
    let noset = snap
        .memberships
        .iter()
        .find(|m| m.member.as_str() == "sslive_su_noset")
        .expect("membership");
    assert!(!noset.options.can_set_role && noset.options.inherit);

    let as_role = |r: &str| {
        env_profile(
            "SQLLY_SECSIM_PG",
            DatabaseType::Postgres,
            5432,
            Some(DB),
            Some(r),
        )
        .expect("role profile")
    };
    // (role, SET ROLE target, resource, action, column, SQL, expected rows when allowed)
    type Case<'a> = (
        &'a str,
        Option<&'a str>,
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
        Option<&'a str>,
    );
    let cases: Vec<Case> = vec![
        (
            "sslive_su_member",
            None,
            "hidden.h",
            "SELECT",
            None,
            "SELECT count(*) FROM hidden.h",
            None,
        ),
        (
            "sslive_su_noset",
            None,
            "hidden.h",
            "SELECT",
            None,
            "SELECT count(*) FROM hidden.h",
            None,
        ),
        (
            "sslive_su_member",
            Some("sslive_su_role"),
            "hidden.h",
            "SELECT",
            None,
            "SET ROLE sslive_su_role; SELECT count(*) FROM hidden.h",
            Some("0"),
        ),
        (
            "sslive_su_noset",
            Some("sslive_su_role"),
            "hidden.h",
            "SELECT",
            None,
            "SET ROLE sslive_su_role; SELECT count(*) FROM hidden.h",
            None,
        ),
        (
            "sslive_byp_member",
            None,
            "app.t",
            "SELECT",
            None,
            "SELECT count(*) FROM app.t",
            Some("1"),
        ),
        (
            "sslive_byp_member",
            Some("sslive_byp_role"),
            "app.t",
            "SELECT",
            None,
            "SET ROLE sslive_byp_role; SELECT count(*) FROM app.t",
            Some("2"),
        ),
        (
            "sslive_reader",
            None,
            "app.t",
            "SELECT",
            None,
            "SELECT count(*) FROM app.t",
            Some("1"),
        ),
        (
            "sslive_reader",
            None,
            "hidden.h",
            "SELECT",
            None,
            "SELECT count(*) FROM hidden.h",
            Some("0"),
        ),
        (
            "sslive_reader",
            None,
            "app.t",
            "INSERT",
            None,
            "INSERT INTO app.t VALUES (3, 'a', 'z')",
            None,
        ),
        (
            "sslive_plain",
            None,
            "hidden.h",
            "SELECT",
            None,
            "SELECT count(*) FROM hidden.h",
            None,
        ),
        (
            "sslive_plain",
            None,
            "app.t",
            "SELECT",
            Some("id"),
            "SELECT count(id) FROM app.t",
            Some("1"),
        ),
        (
            "sslive_plain",
            None,
            "app.t",
            "SELECT",
            Some("secret"),
            "SELECT count(secret) FROM app.t",
            None,
        ),
        (
            "sslive_plain",
            None,
            "app.t",
            "SELECT",
            None,
            "SELECT count(*) FROM (SELECT * FROM app.t) s",
            None,
        ),
        (
            "sslive_plain",
            None,
            "app.f()",
            "EXECUTE",
            None,
            "SELECT app.f()",
            Some("1"),
        ),
        (
            "sslive_plain",
            None,
            "app.rls_owned",
            "SELECT",
            None,
            "SELECT count(*) FROM app.rls_owned",
            Some("0"),
        ),
        (
            "sslive_noinh",
            None,
            "app.t",
            "SELECT",
            None,
            "SELECT count(*) FROM app.t",
            Some("1"),
        ),
        (
            "sslive_inh_false",
            None,
            "app.t",
            "SELECT",
            None,
            "SELECT count(*) FROM app.t",
            None,
        ),
        (
            "sslive_inh_false",
            Some("sslive_r_data"),
            "app.t",
            "SELECT",
            None,
            "SET ROLE sslive_r_data; SELECT count(*) FROM app.t",
            Some("1"),
        ),
        (
            "sslive_owner",
            None,
            "app.owned",
            "SELECT",
            None,
            "SELECT count(*) FROM app.owned",
            None,
        ),
        (
            "sslive_owner",
            None,
            "app.owned",
            "INSERT",
            None,
            "INSERT INTO app.owned VALUES (1)",
            Some(""),
        ),
        (
            "sslive_tbl_owner",
            None,
            "app.rls_owned",
            "SELECT",
            None,
            "SELECT count(*) FROM app.rls_owned",
            Some("2"),
        ),
        (
            "sslive_tbl_owner",
            None,
            "app.rls_forced",
            "SELECT",
            None,
            "SELECT count(*) FROM app.rls_forced",
            Some("0"),
        ),
    ];
    let mut mismatches = Vec::new();
    for (role, set_role, resource, action, column, sql, expected_rows) in &cases {
        let mut req = AccessRequest::new(*role, *resource, *action);
        if let Some(c) = column {
            req = req.with_column(*c);
        }
        if let Some(target) = set_role {
            req = req.with_session(SessionContext {
                activated_roles: Some(vec![NativeId::new(*target)]),
                ..Default::default()
            });
        }
        let dec = verdict(&snap, req);
        let actual = run(&services, &as_role(role), sql).await;
        let label = format!(
            "{role}{} {action} {resource}{}",
            set_role
                .map(|t| format!(" (SET ROLE {t})"))
                .unwrap_or_default(),
            column.map(|c| format!("({c})")).unwrap_or_default()
        );
        eprintln!(
            "pg {label}: simulator {:?}/{:?}, engine {:?}",
            dec.authorization,
            dec.row_access,
            actual.as_ref().map(|r| text(r))
        );
        match (&actual, dec.authorization) {
            (Ok(rows), Outcome::Allowed) => {
                let got = text(rows);
                if let Some(expected) = expected_rows
                    && !expected.is_empty()
                    && got != *expected
                {
                    mismatches.push(format!(
                        "{label}: engine returned {got}, case expects {expected}"
                    ));
                }
                let full = matches!(dec.row_access, DataOutcome::FullRows);
                let filtered_or_none = matches!(
                    dec.row_access,
                    DataOutcome::FilteredRows | DataOutcome::NoRows
                );
                if *resource == "app.t" && *action == "SELECT" && got == "1" && !filtered_or_none {
                    mismatches.push(format!(
                        "{label}: engine filtered rows, simulator said {:?}",
                        dec.row_access
                    ));
                }
                if got == "2" && !full {
                    mismatches.push(format!(
                        "{label}: engine returned every row, simulator said {:?}",
                        dec.row_access
                    ));
                }
                if got == "0" && *resource != "hidden.h" && dec.row_access != DataOutcome::NoRows {
                    mismatches.push(format!(
                        "{label}: engine returned no rows, simulator said {:?}",
                        dec.row_access
                    ));
                }
            }
            (Err(_), Outcome::Denied | Outcome::Conditional) => {}
            (Ok(_), other) => {
                mismatches.push(format!("{label}: engine allowed, simulator {other:?}"))
            }
            (Err(e), other) => mismatches.push(format!(
                "{label}: engine refused ({e}), simulator {other:?}"
            )),
        }
    }
    assert!(
        mismatches.is_empty(),
        "simulator disagrees with PostgreSQL:\n{}",
        mismatches.join("\n")
    );

    // Superuser membership surfaces as CONDITIONAL only when SET ROLE is possible.
    assert_eq!(
        verdict(
            &snap,
            AccessRequest::new("sslive_su_member", "hidden.h", "SELECT")
        )
        .authorization,
        Outcome::Conditional
    );
    assert_eq!(
        verdict(
            &snap,
            AccessRequest::new("sslive_su_noset", "hidden.h", "SELECT")
        )
        .authorization,
        Outcome::Denied
    );

    // Generated change scripts run as-is on the engine.
    let adapter = adapter_for(DatabaseType::Postgres);
    let grant = sqlly_services::security_simulator::HypotheticalChange::GrantPrivilege {
        subject: NativeId::new("sslive_plain"),
        resource: NativeId::new("app.f()"),
        action: sqlly_services::security_simulator::NativeAction::new("execute"),
        columns: Vec::new(),
        with_grant_option: false,
    };
    let script = adapter.render_change(&grant).expect("script");
    for stmt in script
        .forward_sql
        .iter()
        .chain(script.rollback_guidance.iter())
    {
        exec(&services, &profile, stmt).await;
    }

    exec(
        &services,
        &admin,
        "DROP DATABASE IF EXISTS secsim_live WITH (FORCE)",
    )
    .await;
    for r in PG_ROLES {
        exec(&services, &admin, &format!("DROP ROLE IF EXISTS {r}")).await;
    }
}
