//! Whether a row that is opened for editing is one row of the table, as real
//! servers describe the statement. Only on objects of its own: the schemas
//! `sqlly_one_row` and `sqlly_one_row_other`, or on MySQL a database.
//!
//! Connections come from `SQLLY_PG_*`, `SQLLY_MYSQL_*` and the live SQL Server
//! config. Ignored by default; a missing connection fails the test.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, MaterializedResultSet, SecretProvider, SecretRef,
};
use sqlly_services::row_editing::{
    DefaultRowEditingService, RowEditOpenOutcome, RowEditOpenRequest, RowEditingService,
};

fn profile(prefix: &str, db: DatabaseType, port: u16) -> ConnectionProfile {
    let var = |name: &str| std::env::var(format!("{prefix}_{name}"));
    let secret = SecretRef {
        provider: SecretProvider::Environment,
        key: format!("{prefix}_PASSWORD"),
    };
    let server = var("SERVER").expect("the server");
    let user = var("USER").expect("the user");
    let mut profile = ConnectionProfile::sql_login("one-row-live", server, user, secret);
    profile.port = var("PORT").map_or(port, |port| port.parse().expect("a port"));
    profile.database = var("DATABASE").ok();
    profile.database_type = db;
    profile.encrypt = false;
    profile
}

/// Runs `sql` in a new session, as a new tab does.
async fn run(profile: &ConnectionProfile, sql: &str) -> Vec<MaterializedResultSet> {
    let ran = match profile.database_type {
        DatabaseType::Postgres => {
            let client = sqlly_engines::pg::open_client(profile).await.unwrap();
            sqlly_engines::pg::query_rows_on_client(&client, sql, &[]).await
        }
        DatabaseType::MySql => {
            let client = sqlly_engines::mysql::open_client(profile).await.unwrap();
            sqlly_engines::mysql::query_rows_on_client(&client, sql, &[]).await
        }
        _ => {
            let mut client = sqlly_engines::tds::open_client(profile).await.unwrap();
            sqlly_engines::tds::query_rows_on_client(&mut client, sql, &[]).await
        }
    };
    ran.unwrap_or_else(|error| panic!("{sql}: {error}"))
}

/// Runs `sql` as a batch of its own, which `CREATE SCHEMA`, `CREATE VIEW` and
/// `CREATE PROCEDURE` need on SQL Server.
async fn run_batch(profile: &ConnectionProfile, sql: &str) {
    let mut client = sqlly_engines::tds::open_client(profile).await.unwrap();
    let ran = sqlly_engines::tds::execute_batch_on_client(&mut client, sql).await;
    ran.unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// The table and the values the first row of `sql` is opened with, or why it
/// is not.
async fn opened(
    profile: &ConnectionProfile,
    sql: &str,
) -> Result<(String, String, Vec<CellValue>), String> {
    let set = run(profile, sql).await.into_iter().next().expect("rows");
    let request = RowEditOpenRequest {
        sql: sql.into(),
        result_set_index: 0,
        columns: set.columns,
        row: set.rows.into_iter().next().expect("a row"),
        chosen_keys: Vec::new(),
    };
    let service = DefaultRowEditingService::default();
    match service.open_session(profile, request).await.unwrap() {
        RowEditOpenOutcome::Editable(session) => Ok((
            session.target.schema,
            session.target.table,
            session.original_row,
        )),
        RowEditOpenOutcome::NotEditable { reason, .. } => Err(reason),
    }
}

/// `emp` and `old`, two views of `emp`, and an `emp` in another schema.
fn tables(own: &str, other: &str) -> Vec<String> {
    vec![
        format!("CREATE TABLE {own}.emp (id int PRIMARY KEY, name varchar(20), boss int)"),
        format!("INSERT INTO {own}.emp VALUES (1, 'Ada', 2), (2, 'Grace', 2)"),
        format!("CREATE TABLE {own}.old (id int PRIMARY KEY, name varchar(20))"),
        format!("INSERT INTO {own}.old VALUES (1, 'Old'), (2, 'Older')"),
        format!("CREATE VIEW {own}.plain AS SELECT id, name FROM {own}.emp"),
        format!(
            "CREATE VIEW {own}.bosses AS SELECT a.id, b.name \
             FROM {own}.emp a JOIN {own}.emp b ON b.id = a.boss"
        ),
        format!("CREATE TABLE {other}.emp (id int PRIMARY KEY, name varchar(20), boss int)"),
        format!("INSERT INTO {other}.emp VALUES (1, 'Other', 1)"),
    ]
}

const REFUSED: [&str; 8] = [
    "SELECT a.id, b.name FROM {s}.emp a JOIN {s}.emp b ON b.id = a.boss",
    "SELECT a.id, b.name FROM {s}.emp a, {s}.emp b WHERE b.id = a.boss",
    "WITH c AS (SELECT id, name, boss FROM {s}.emp) \
     SELECT a.id, b.name FROM c a JOIN c b ON b.id = a.boss",
    "SELECT a.id, b.name FROM {s}.emp a \
     JOIN (SELECT id, name FROM {s}.emp) b ON b.id = a.boss",
    "SELECT id, name FROM {s}.emp UNION SELECT id, name FROM {s}.old",
    "SELECT id, name FROM {s}.emp UNION ALL SELECT id, name FROM {s}.old",
    "SELECT * FROM {s}.bosses",
    "SELECT a.id, b.name FROM {s}.emp a JOIN {s}.plain b ON b.id = a.boss",
];

const EDITABLE: [&str; 5] = [
    "SELECT * FROM {s}.emp",
    "SELECT e.id, e.name FROM {s}.emp AS e WHERE e.id > 0 ORDER BY e.id",
    "SELECT id, name FROM {s}.emp WHERE id IN (SELECT boss FROM {s}.emp)",
    "SELECT id, name FROM {s}.emp e \
     WHERE EXISTS (SELECT 1 FROM {s}.emp b WHERE b.boss = e.id)",
    "SELECT e.id, e.name FROM {s}.emp e JOIN {s}.old o ON o.id = e.id",
];

/// What is wrong, so that one run shows everything.
async fn wrong(profile: &ConnectionProfile, own: &str) -> Vec<String> {
    let mut wrong = Vec::new();
    for sql in REFUSED {
        let sql = sql.replace("{s}", own);
        match opened(profile, &sql).await {
            Ok(session) => wrong.push(format!("opened: {sql}: {session:?}")),
            Err(reason) => eprintln!("refused: {sql}: {reason}"),
        }
    }
    for sql in EDITABLE {
        let sql = sql.replace("{s}", own);
        match opened(profile, &sql).await {
            Ok((schema, table, _)) if schema == own && table == "emp" => {}
            other => wrong.push(format!("not opened: {sql}: {other:?}")),
        }
    }
    wrong
}

fn is_named(row: &[CellValue], name: &str) -> bool {
    row.contains(&CellValue::String(name.into()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a disposable PostgreSQL"]
async fn postgres_opens_only_one_row_of_a_table_live() {
    let mut profile = profile("SQLLY_PG", DatabaseType::Postgres, 5432);
    let (own, other) = ("sqlly_one_row", "sqlly_one_row_other");
    let drop = [own, other].map(|schema| format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    for sql in &drop {
        run(&profile, sql).await;
    }
    for schema in [own, other] {
        run(&profile, &format!("CREATE SCHEMA {schema}")).await;
    }
    for sql in tables(own, other) {
        run(&profile, &sql).await;
    }

    let mut wrong = wrong(&profile, own).await;
    // PostgreSQL names the view itself, which is not a table.
    if let Ok(session) = opened(&profile, &format!("SELECT * FROM {own}.plain")).await {
        wrong.push(format!("a view was opened: {session:?}"));
    }
    // The tab and the edit both start with the startup SQL.
    for (schema, name) in [(own, "Ada"), (other, "Other")] {
        profile.startup_sql = Some(format!("SET search_path TO {schema}"));
        match opened(&profile, "SELECT * FROM emp WHERE id = 1").await {
            Ok((found, _, row)) if found == schema && is_named(&row, name) => {}
            other => wrong.push(format!("startup SQL for {schema}: {other:?}")),
        }
    }
    profile.startup_sql = None;
    for sql in &drop {
        run(&profile, sql).await;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a disposable MySQL where databases can be created"]
async fn mysql_opens_only_one_row_of_a_table_live() {
    let mut profile = profile("SQLLY_MYSQL", DatabaseType::MySql, 3306);
    let (own, other) = ("sqlly_one_row", "sqlly_one_row_other");
    let drop = [own, other].map(|name| format!("DROP DATABASE IF EXISTS {name}"));
    for sql in &drop {
        run(&profile, sql).await;
    }
    for name in [own, other] {
        run(&profile, &format!("CREATE DATABASE {name}")).await;
    }
    for sql in tables(own, other) {
        run(&profile, &sql).await;
    }

    let home = profile.database.replace(own.into());
    let mut wrong = wrong(&profile, own).await;
    match opened(&profile, "SELECT * FROM emp WHERE id = 1").await {
        Ok((schema, _, row)) if schema == own && is_named(&row, "Ada") => {}
        other => wrong.push(format!("without the database: {other:?}")),
    }
    // Which table the server names here is not known for certain: `emp` would
    // be the wrong one.
    let renamed = "SELECT * FROM (SELECT id, name FROM old AS emp) d";
    match opened(&profile, renamed).await {
        Ok((_, table, _)) if table != "old" => wrong.push(format!("{renamed}: {table}")),
        other => eprintln!("alias in a derived table: {other:?}"),
    }
    let plain = opened(&profile, "SELECT * FROM plain").await;
    eprintln!("a plain view: {plain:?}");
    if plain.is_ok_and(|(_, table, _)| table != "emp") {
        wrong.push("a plain view: another table".into());
    }
    profile.database = home;
    for sql in &drop {
        run(&profile, sql).await;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a disposable SQL Server"]
async fn sql_server_opens_only_one_row_of_a_table_live() {
    let config = sqlly_testkit::LiveSqlConfig::load().expect("a live SQL config");
    let profile = config.to_profile("one-row-live");
    let (own, other) = ("sqlly_one_row", "sqlly_one_row_other");
    let mut drop = vec![format!("DROP PROCEDURE IF EXISTS {own}.rows_of_emp")];
    drop.extend(["plain", "bosses", "hidden"].map(|v| format!("DROP VIEW IF EXISTS {own}.{v}")));
    drop.push(format!("DROP SYNONYM IF EXISTS {own}.same"));
    drop.push(format!(
        "DROP TABLE IF EXISTS {own}.emp, {own}.old, {other}.emp"
    ));
    drop.extend([own, other].map(|schema| format!("DROP SCHEMA IF EXISTS {schema}")));
    for sql in &drop {
        run_batch(&profile, sql).await;
    }
    for schema in [own, other] {
        run_batch(&profile, &format!("CREATE SCHEMA {schema}")).await;
    }
    for sql in tables(own, other) {
        run_batch(&profile, &sql).await;
    }
    for sql in [
        format!("CREATE VIEW {own}.hidden WITH ENCRYPTION AS SELECT id, name FROM {own}.emp"),
        format!("CREATE SYNONYM {own}.same FOR {own}.emp"),
        format!("CREATE PROCEDURE {own}.rows_of_emp AS SELECT id, name FROM {own}.emp"),
    ] {
        run_batch(&profile, &sql).await;
    }

    let mut wrong = wrong(&profile, own).await;
    for name in ["plain", "same"] {
        match opened(&profile, &format!("SELECT * FROM {own}.{name}")).await {
            Ok((schema, table, _)) if schema == own && table == "emp" => {}
            other => wrong.push(format!("{name}: {other:?}")),
        }
    }
    let emp = format!("{own}.emp");
    for sql in [
        format!(
            "SELECT id, (SELECT TOP (1) name FROM {emp} b WHERE b.id = a.boss) AS n FROM {emp} a"
        ),
        format!(
            "SELECT id, (SELECT DISTINCT (name) FROM {emp} b WHERE b.id = a.boss) AS n FROM {emp} a"
        ),
        format!("SELECT id, n = (SELECT name FROM {emp} b WHERE b.id = a.boss) FROM {emp} a"),
        format!("SELECT id, ((SELECT name FROM {emp} b WHERE b.id = a.boss)) AS n FROM {emp} a"),
        format!("SELECT * FROM {own}.hidden"),
        format!("EXEC {own}.rows_of_emp"),
        format!("EXEC sp_executesql N'SELECT id, name FROM {own}.emp'"),
    ] {
        match opened(&profile, &sql).await {
            Ok(session) => wrong.push(format!("opened: {sql}: {session:?}")),
            Err(reason) => eprintln!("refused: {sql}: {reason}"),
        }
    }
    for sql in &drop {
        run_batch(&profile, sql).await;
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
