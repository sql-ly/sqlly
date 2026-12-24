//! Live tests of the Oracle connection options (role, proxy user, edition,
//! session tags, the connection's own TNS_ADMIN folder, TLS with a wallet,
//! external sign-in). Opt-in; every test skips silently without its variables.
//!
//! `SQLLY_ORACLE_SERVER`, `SQLLY_ORACLE_PORT` (default 1521) and
//! `SQLLY_ORACLE_SERVICE` (default `FREEPDB1`) name the server.
//! `SQLLY_ORACLE_ADMIN_PASSWORD` is the password of `SYSTEM` and `SYS`, which
//! create the throwaway users and edition and drop them again.
//!
//! TLS: `SQLLY_ORACLE_TCPS_PORT` answers TCPS on the same server with a
//! certificate for `SQLLY_ORACLE_SERVER`, and `SQLLY_ORACLE_WALLET` is a folder
//! with a `cwallet.sso` that trusts it.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, OracleConnectionOptions, OracleSessionRole,
    SecretProvider, SecretRef, StudioError,
};
use sqlly_engines::oracle::{OracleClient, open_client, query_rows_on_client};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn profile(user: &str, password: &str) -> Option<ConnectionProfile> {
    let mut p = ConnectionProfile::sql_login(
        "oracle-options",
        var("SQLLY_ORACLE_SERVER")?,
        user,
        SecretRef {
            provider: SecretProvider::InMemory,
            key: password.into(),
        },
    );
    p.port = var("SQLLY_ORACLE_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1521);
    p.database = Some(var("SQLLY_ORACLE_SERVICE").unwrap_or_else(|| "FREEPDB1".into()));
    p.database_type = DatabaseType::Oracle;
    Some(p)
}

fn with(mut p: ConnectionProfile, options: OracleConnectionOptions) -> ConnectionProfile {
    p.oracle_options = Some(options);
    p
}

async fn open(p: &ConnectionProfile) -> OracleClient {
    open_client(p).await.unwrap_or_else(|e| panic!("{e}"))
}

async fn text(client: &OracleClient, sql: &str) -> String {
    let sets = query_rows_on_client(client, sql, &[]).await.unwrap();
    match sets.first().and_then(|set| set.rows.first()?.first()) {
        Some(CellValue::String(text)) => text.to_string(),
        other => format!("{other:?}"),
    }
}

async fn context(client: &OracleClient, name: &str) -> String {
    text(
        client,
        &format!("SELECT sys_context('USERENV', '{name}') FROM dual"),
    )
    .await
}

async fn run(client: &OracleClient, statements: &[String]) {
    for sql in statements {
        if let Err(error) = query_rows_on_client(client, sql, &[]).await {
            panic!("{}: {error}", sql.split(" IDENTIFIED").next().unwrap());
        }
    }
}

#[tokio::test]
async fn options_reach_the_session() {
    let Some(admin_password) = var("SQLLY_ORACLE_ADMIN_PASSWORD") else {
        eprintln!("skipping: SQLLY_ORACLE_ADMIN_PASSWORD not set");
        return;
    };
    let Some(system) = profile("system", &admin_password) else {
        return;
    };
    let tag = uuid::Uuid::new_v4().simple().to_string()[..8].to_uppercase();
    let (login, target, edition) = (
        format!("SQLLY_OPT_L_{tag}"),
        format!("SQLLY_OPT_T_{tag}"),
        format!("SQLLY_OPT_E_{tag}"),
    );
    let password = format!("Pw_{tag}_x1");
    let sys = open(&with(
        profile("sys", &admin_password).unwrap(),
        OracleConnectionOptions {
            session_role: OracleSessionRole::Sysdba,
            ..Default::default()
        },
    ))
    .await;
    assert_eq!(context(&sys, "ISDBA").await, "TRUE");
    let admin = open(&system).await;
    run(
        &admin,
        &[
            format!("CREATE USER {login} IDENTIFIED BY \"{password}\""),
            format!("CREATE USER {target} IDENTIFIED BY \"{password}t\""),
            format!("GRANT CREATE SESSION TO {login}"),
            format!("GRANT CREATE SESSION TO {target}"),
            format!("ALTER USER {target} GRANT CONNECT THROUGH {login}"),
        ],
    )
    .await;
    run(
        &sys,
        &[
            format!("CREATE EDITION {edition}"),
            format!("GRANT USE ON EDITION {edition} TO {target}"),
        ],
    )
    .await;

    // Asserted after the clean-up, so a failure leaves nothing behind.
    let outcome = tokio::spawn({
        let (login, target, edition) = (login.clone(), target.clone(), edition.clone());
        async move {
            let base = profile(&login, &password).unwrap();
            let options = OracleConnectionOptions {
                proxy_user: Some(target.clone()),
                edition: Some(edition.clone()),
                client_identifier: Some("sqlly-client".into()),
                module: Some("sqlly-module".into()),
                action: Some("sqlly-action".into()),
                ..Default::default()
            };
            let client = open(&with(base.clone(), options)).await;
            assert_eq!(context(&client, "SESSION_USER").await, target);
            assert_eq!(context(&client, "PROXY_USER").await, login);
            assert_eq!(context(&client, "CURRENT_EDITION_NAME").await, edition);
            assert_eq!(context(&client, "CLIENT_IDENTIFIER").await, "sqlly-client");
            assert_eq!(context(&client, "MODULE").await, "sqlly-module");
            assert_eq!(context(&client, "ACTION").await, "sqlly-action");

            // The shortcut in the user name.
            let shortcut = profile(&format!("{login}[{target}]"), &password).unwrap();
            assert_eq!(context(&open(&shortcut).await, "SESSION_USER").await, target);

            // An alias in the connection's own folder.
            let folder = std::env::temp_dir().join(format!("sqlly-tns-{login}"));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("tnsnames.ora"),
                format!(
                    "SQLLY_ALIAS = (DESCRIPTION = (ADDRESS = (PROTOCOL = TCP)(HOST = {})(PORT = {}))\n (CONNECT_DATA = (SERVICE_NAME = {})))\n",
                    base.server,
                    base.port,
                    base.database.as_deref().unwrap()
                ),
            )
            .unwrap();
            let mut alias = with(
                base,
                OracleConnectionOptions {
                    tns_admin: Some(folder.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            );
            alias.server = "sqlly_alias".into();
            alias.database = None;
            assert_eq!(context(&open(&alias).await, "SESSION_USER").await, login);
            std::fs::remove_dir_all(&folder).unwrap();
        }
    })
    .await;

    run(&sys, &[format!("DROP EDITION {edition} CASCADE")]).await;
    run(
        &admin,
        &[
            format!("DROP USER {login} CASCADE"),
            format!("DROP USER {target} CASCADE"),
        ],
    )
    .await;
    outcome.unwrap();
}

#[tokio::test]
async fn tcps_uses_the_connections_wallet_and_name_check() {
    let (Some(password), Some(port), Some(wallet)) = (
        var("SQLLY_ORACLE_ADMIN_PASSWORD"),
        var("SQLLY_ORACLE_TCPS_PORT").and_then(|v| v.parse::<u16>().ok()),
        var("SQLLY_ORACLE_WALLET"),
    ) else {
        eprintln!("skipping: SQLLY_ORACLE_TCPS_PORT/WALLET not set");
        return;
    };
    let Some(mut base) = profile("system", &password) else {
        return;
    };
    base.port = port;
    let options = OracleConnectionOptions {
        use_tcps: true,
        ssl_server_dn_match: true,
        wallet_dir: Some(wallet.clone()),
        ..Default::default()
    };
    let client = open(&with(base.clone(), options.clone())).await;
    assert_eq!(context(&client, "SESSION_USER").await, "SYSTEM");

    // The certificate does not name this address.
    let mut other_name = with(base.clone(), options.clone());
    other_name.server = "127.0.0.1".into();
    let refused = open_client(&other_name).await;
    assert!(
        matches!(refused, Err(StudioError::Connection(_))),
        "the name check must refuse 127.0.0.1"
    );
    let unchecked = OracleConnectionOptions {
        ssl_server_dn_match: false,
        ..options
    };
    other_name.oracle_options = Some(unchecked);
    let client = open(&other_name).await;
    assert_eq!(context(&client, "SESSION_USER").await, "SYSTEM");

    // A wallet beside tnsnames.ora is found without naming it.
    let folder = std::env::temp_dir().join(format!("sqlly tns {}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::copy(
        std::path::Path::new(&wallet).join("cwallet.sso"),
        folder.join("cwallet.sso"),
    )
    .unwrap();
    std::fs::write(
        folder.join("tnsnames.ora"),
        format!(
            "db_high = (description=(address=(protocol=tcps)(host={})(port={port}))(connect_data=(service_name={}))(security=(ssl_server_dn_match=yes)))",
            base.server,
            base.database.as_deref().unwrap()
        ),
    )
    .unwrap();
    let mut alias = with(
        base,
        OracleConnectionOptions {
            tns_admin: Some(folder.to_string_lossy().into_owned()),
            ..Default::default()
        },
    );
    alias.server = "db_high".into();
    alias.database = None;
    let opened = open_client(&alias).await;
    std::fs::remove_dir_all(&folder).unwrap();
    let client = opened.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(context(&client, "SESSION_USER").await, "SYSTEM");
}

/// The server here trusts no operating system account, so the sign-in is
/// refused. Getting that far shows the client accepted the request without a
/// user name, with and without a proxy target.
#[tokio::test]
async fn external_sign_in_is_sent_without_credentials() {
    let Some(base) = profile("", "") else {
        eprintln!("skipping: SQLLY_ORACLE_SERVER not set");
        return;
    };
    for proxy_user in [None, Some("SYSTEM".to_string())] {
        let external = with(
            base.clone(),
            OracleConnectionOptions {
                external_auth: true,
                proxy_user,
                ..Default::default()
            },
        );
        match open_client(&external).await {
            Err(StudioError::Authentication(text)) => {
                assert!(text.contains("ORA-01017"), "{text}");
            }
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("signed in without credentials"),
        }
    }
}
