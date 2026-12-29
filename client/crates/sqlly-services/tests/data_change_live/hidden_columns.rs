//! Columns the server does not list to a login: a deleted row must come back
//! with all of them, or not be deleted at all.

use super::*;
use sqlly_core::CellValue;

/// Every value of the table, as the administrator sees it.
async fn all(live: &Live, admin: &ConnectionProfile, sql: &str) -> Vec<Vec<CellValue>> {
    assert_eq!(live.profile.database, admin.database);
    let mut session = ProfileConnector(admin.clone()).open().await.unwrap();
    session.query(sql, &[]).await.unwrap()
}

/// Runs `sql` and undoes it. The error at the first step that fails.
async fn there_and_back(live: &Live, sql: &str) -> Result<(), String> {
    let step = |name: &'static str| move |e: ChangeError| format!("{name}: {e}");
    let found = live.preview(sql).await.map_err(step("preview"))?;
    let report = live.run(&live.request(&found, false)).await;
    let report = report.map_err(step("run"))?;
    if report.outcome != RunOutcome::Committed {
        return Err(format!("run: {:?}", report.outcome));
    }
    let images = live.store.images(report.run).unwrap();
    let back = undo_preview(&live.profile, &images, &PreviewOptions::default()).await;
    let back = back.map_err(step("undo preview"))?;
    let report = live.run(&live.request(&back, false)).await;
    match report.map_err(step("undo"))?.outcome {
        RunOutcome::Committed => Ok(()),
        other => Err(format!("undo: {other:?}")),
    }
}

/// A login without rights on an alias type is not shown the type.
#[tokio::test]
#[ignore = "needs a disposable SQL Server"]
async fn mssql_columns_of_an_alias_type() {
    let database = "safe_data_changes_ms_alias";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    let admin = live.profile.clone();
    live.sql(
        "CREATE TYPE PhoneNumber FROM varchar(20);; CREATE TYPE Rate FROM decimal(12,8);; \
         CREATE TABLE people (id int PRIMARY KEY, name nvarchar(20), phone PhoneNumber NULL, rate Rate);; \
         CREATE TABLE strict (id int PRIMARY KEY, name nvarchar(20), phone PhoneNumber NOT NULL);; \
         CREATE USER exact WITHOUT LOGIN;; CREATE USER roles WITHOUT LOGIN;; \
         GRANT SELECT, INSERT, UPDATE, DELETE ON people TO exact;; \
         GRANT SELECT, INSERT, UPDATE, DELETE ON strict TO exact;; \
         ALTER ROLE db_datareader ADD MEMBER roles;; ALTER ROLE db_datawriter ADD MEMBER roles",
    )
    .await;
    let mut wrong = Vec::new();
    for user in ["exact", "roles"] {
        live.profile = admin.clone();
        live.profile.startup_sql = Some(format!("EXECUTE AS USER = '{user}'"));
        let mut session = live.session().await;
        let seen = "SELECT c.name, CONVERT(int, COUNT(t.name)) FROM sys.columns c \
             LEFT JOIN sys.types t ON t.user_type_id = c.user_type_id \
             WHERE c.object_id = OBJECT_ID('people') GROUP BY c.name";
        let seen = session.query(seen, &[]).await.unwrap();
        println!("· {user}: column, type listed: {seen:?}");
        drop(session);
        for (table, rest) in [("people", ", rate"), ("strict", "")] {
            let read = format!("SELECT id, name, phone{rest} FROM {table}");
            for sql in [
                format!("DELETE FROM {table} WHERE id = 1"),
                format!("UPDATE {table} SET phone = '+41 99' WHERE id = 1"),
            ] {
                let value = if rest.is_empty() {
                    ""
                } else {
                    ", 1234.12345678"
                };
                let seed = format!(
                    "DELETE FROM {table};; INSERT INTO {table} VALUES (1, N'日本', '+41 00'{value})"
                );
                let user_profile = std::mem::replace(&mut live.profile, admin.clone());
                live.sql(&seed).await;
                live.profile = user_profile;
                let before = all(&live, &admin, &read).await;
                let done = there_and_back(&live, &sql).await;
                let after = all(&live, &admin, &read).await;
                println!("· {user} · {sql}: {done:?}, {after:?}");
                if done.is_err() || before != after {
                    wrong.push(format!("{user} · {sql}: {done:?}, {after:?}"));
                }
            }
        }
    }
    live.profile = admin;
    close(live).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Rights on some columns only: whatever the server lists then, no row may be
/// deleted that could not be put back in full.
async fn some_columns(live: &mut Live, users: &[(&str, ConnectionProfile)]) {
    let admin = live.profile.clone();
    let db = admin.database_type;
    let read = "SELECT id, name, phone FROM people";
    let before = all(live, &admin, read).await;
    let mut wrong = Vec::new();
    for (user, profile) in users {
        live.profile = profile.clone();
        let done = there_and_back(live, "DELETE FROM people WHERE id = 1").await;
        let after = all(live, &admin, read).await;
        println!("· {db:?} · {user}: {done:?}, {after:?}");
        if done.is_ok() || before != after {
            wrong.push(format!("{user}: {done:?}, {after:?}"));
        }
    }
    live.profile = admin;
    assert!(wrong.is_empty(), "{db:?}: {wrong:#?}");
}

const PEOPLE: &str = "CREATE TABLE people (id int PRIMARY KEY, name varchar(20), phone varchar(20));; \
     INSERT INTO people VALUES (1, 'Ada', '+41 00')";

#[tokio::test]
#[ignore = "needs a disposable SQL Server"]
async fn mssql_rights_on_some_columns() {
    let database = "safe_data_changes_ms_columns";
    let Some(mut live) = open(DatabaseType::SqlServer, "MSSQL", "master", database).await else {
        return;
    };
    live.sql(PEOPLE).await;
    live.sql(
        "CREATE USER granted WITHOUT LOGIN;; CREATE USER denied WITHOUT LOGIN;; \
         GRANT SELECT ON people(id, name) TO granted;; GRANT INSERT, DELETE ON people TO granted;; \
         GRANT SELECT, INSERT, DELETE ON people TO denied;; DENY SELECT ON people(phone) TO denied",
    )
    .await;
    let users = ["granted", "denied"].map(|user| {
        let mut profile = live.profile.clone();
        profile.startup_sql = Some(format!("EXECUTE AS USER = '{user}'"));
        (user, profile)
    });
    some_columns(&mut live, &users).await;
    close(live).await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL"]
async fn pg_rights_on_some_columns() {
    let database = "safe_data_changes_pg_columns";
    let Some(mut live) = open(DatabaseType::Postgres, "PG", "postgres", database).await else {
        return;
    };
    let role = "safe_data_changes_columns";
    live.sql(PEOPLE).await;
    live.sql(&format!(
        "DROP ROLE IF EXISTS {role};; CREATE ROLE {role};; \
         GRANT SELECT (id, name), INSERT, DELETE ON people TO {role}"
    ))
    .await;
    let mut profile = live.profile.clone();
    profile.startup_sql = Some(format!("SET ROLE {role}"));
    some_columns(&mut live, &[("granted", profile)]).await;
    live.sql(&format!("DROP OWNED BY {role};; DROP ROLE {role}"))
        .await;
    close(live).await;
}

/// MySQL and MariaDB list only the columns a login has a right to.
async fn mysql_family(db: DatabaseType, prefix: &str, database: &str) {
    let Some(mut live) = open(db, prefix, "mysql", database).await else {
        return;
    };
    let user = "safe_data_changes_columns";
    // Not the password of the containers: a failing statement is printed.
    let password = format!("Aa1-{:?}", sqlly_core::ConnectionId::new());
    live.sql(PEOPLE).await;
    live.sql(&format!(
        "DROP USER IF EXISTS '{user}'@'%';; CREATE USER '{user}'@'%' IDENTIFIED BY '{password}';; \
         GRANT SELECT (id, name), INSERT (id, name), DELETE ON {database}.people TO '{user}'@'%'"
    ))
    .await;
    let mut profile = ConnectionProfile::sql_login(
        "limited",
        live.profile.server.clone(),
        user,
        SecretRef {
            provider: SecretProvider::InMemory,
            key: password,
        },
    );
    profile.port = live.profile.port;
    profile.database = live.profile.database.clone();
    profile.database_type = db;
    profile.encrypt = false;
    some_columns(&mut live, &[("granted", profile)]).await;
    live.sql(&format!("DROP USER '{user}'@'%'")).await;
    close(live).await;
}

#[tokio::test]
#[ignore = "needs a disposable MySQL"]
async fn mysql_rights_on_some_columns() {
    mysql_family(DatabaseType::MySql, "MYSQL", "safe_data_changes_my_columns").await;
}

#[tokio::test]
#[ignore = "needs a disposable MariaDB"]
async fn mariadb_rights_on_some_columns() {
    mysql_family(
        DatabaseType::MariaDb,
        "MARIADB",
        "safe_data_changes_ma_columns",
    )
    .await;
}
