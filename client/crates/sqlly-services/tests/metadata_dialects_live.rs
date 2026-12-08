//! Live conformance for the dialect-dispatched metadata queries: the same
//! service calls against real engines. SQLite runs hermetically everywhere;
//! PostgreSQL and MySQL/MariaDB are gated on `SQLLY_PG_*` / `SQLLY_MYSQL_*`
//! env vars and skip silently when absent — the standard live-test contract.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::Arc;

use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_services::metadata::{DefaultMetadataService, MetadataService};
use sqlly_services::query::{DefaultQueryExecutor, QueryEvent, QueryExecutor};

async fn run_sql(executor: &Arc<DefaultQueryExecutor>, profile: &ConnectionProfile, sql: &str) {
    let handle = executor
        .execute(profile, sql, 100)
        .await
        .unwrap_or_else(|e| panic!("execute {sql}: {e}"));
    let mut events = handle.events;
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::Error { message } => panic!("query failed: {sql}: {message}"),
            QueryEvent::Completed { .. } | QueryEvent::Cancelled => break,
            _ => {}
        }
    }
}

fn service() -> (Arc<DefaultQueryExecutor>, DefaultMetadataService) {
    let executor = Arc::new(DefaultQueryExecutor::new());
    let service = DefaultMetadataService::new(executor.clone());
    (executor, service)
}

/// The same behavioral matrix for every dialect: given the standard fixture
/// (parent/child tables with a composite-capable FK, a view), the service
/// must report the tables, the view, the columns in ordinal order, the
/// primary keys, and the child→parent foreign key.
async fn assert_metadata_matrix(
    service: &DefaultMetadataService,
    profile: &ConnectionProfile,
    database: &str,
    schema: &str,
) {
    let tables = service.list_tables(profile, database, None).await.unwrap();
    let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"sqlly_parent"), "tables: {names:?}");
    assert!(names.contains(&"sqlly_child"), "tables: {names:?}");

    let views = service.list_views(profile, database, None).await.unwrap();
    assert!(
        views.iter().any(|v| v.name == "sqlly_parent_view"),
        "views: {:?}",
        views.iter().map(|v| &v.name).collect::<Vec<_>>()
    );

    let columns = service
        .list_columns(profile, database, schema, "sqlly_parent")
        .await
        .unwrap();
    let column_names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        column_names,
        ["id", "label"],
        "ordinal column order: {column_names:?}"
    );
    let id_detail = columns[0].detail.as_deref().unwrap_or_default();
    assert!(id_detail.contains("not null"), "id detail: {id_detail}");

    let all_columns = service.list_all_columns(profile, database).await.unwrap();
    assert!(
        all_columns
            .iter()
            .any(|c| c.object == "sqlly_child" && c.column == "parent_id"),
        "bulk columns must include sqlly_child.parent_id"
    );

    let pks = service.list_primary_keys(profile, database).await.unwrap();
    assert!(
        pks.iter()
            .any(|k| k.table == "sqlly_parent" && k.column == "id"),
        "primary keys: {:?}",
        pks.iter()
            .map(|k| (&k.table, &k.column))
            .collect::<Vec<_>>()
    );

    let fks = service.list_foreign_keys(profile, database).await.unwrap();
    let fk = fks
        .iter()
        .find(|f| f.from_table == "sqlly_child")
        .unwrap_or_else(|| panic!("child FK missing: {fks:?}"));
    assert_eq!(fk.from_column, "parent_id");
    assert_eq!(fk.to_table, "sqlly_parent");
    assert_eq!(fk.to_column, "id");
}

#[tokio::test]
async fn sqlite_metadata_matrix_is_hermetic() {
    let dir = std::env::temp_dir().join(format!("sqlly-meta-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("meta.db");
    let mut profile = ConnectionProfile::sql_login(
        "sqlite-meta",
        db_path.to_string_lossy().as_ref(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;

    let (executor, service) = service();
    run_sql(
        &executor,
        &profile,
        "CREATE TABLE sqlly_parent (id INTEGER PRIMARY KEY, label TEXT); \
         CREATE TABLE sqlly_child (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES sqlly_parent(id)); \
         CREATE VIEW sqlly_parent_view AS SELECT id, label FROM sqlly_parent;",
    )
    .await;

    let database = db_path.to_string_lossy().to_string();
    let schemas = service.list_schemas(&profile, &database).await.unwrap();
    assert!(schemas.contains(&"main".to_string()), "{schemas:?}");
    assert_metadata_matrix(&service, &profile, &database, "main").await;

    // No routines in SQLite: empty, not an error.
    let routines = service
        .list_programmable_objects(&profile, &database, None)
        .await
        .unwrap();
    assert!(routines.is_empty());

    std::fs::remove_dir_all(&dir).ok();
}

fn pg_profile() -> Option<ConnectionProfile> {
    let server = std::env::var("SQLLY_PG_SERVER").ok()?;
    let user = std::env::var("SQLLY_PG_USER").ok()?;
    let mut p = ConnectionProfile::sql_login(
        "pg-meta",
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_PG_PASSWORD".into(),
        },
    );
    p.port = std::env::var("SQLLY_PG_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5432);
    p.database = std::env::var("SQLLY_PG_DATABASE")
        .ok()
        .or(Some("postgres".into()));
    p.database_type = DatabaseType::Postgres;
    p.encrypt = false;
    Some(p)
}

#[tokio::test]
async fn postgres_metadata_matrix_live() {
    let Some(profile) = pg_profile() else {
        eprintln!("skipping: SQLLY_PG_* env vars not set");
        return;
    };
    let database = profile.database.clone().unwrap();
    let (executor, service) = service();
    run_sql(
        &executor,
        &profile,
        "DROP SCHEMA IF EXISTS sqlly_meta CASCADE",
    )
    .await;
    run_sql(
        &executor,
        &profile,
        "CREATE SCHEMA sqlly_meta; \
         CREATE TABLE sqlly_meta.sqlly_parent (id INT PRIMARY KEY, label TEXT); \
         CREATE TABLE sqlly_meta.sqlly_child (id INT PRIMARY KEY, parent_id INT NOT NULL REFERENCES sqlly_meta.sqlly_parent(id)); \
         CREATE VIEW sqlly_meta.sqlly_parent_view AS SELECT id, label FROM sqlly_meta.sqlly_parent; \
         CREATE FUNCTION sqlly_meta.sqlly_fn(x INT) RETURNS INT AS 'SELECT x + 1' LANGUAGE SQL;",
    )
    .await;

    let schemas = service.list_schemas(&profile, &database).await.unwrap();
    assert!(schemas.contains(&"sqlly_meta".to_string()), "{schemas:?}");
    assert!(schemas.contains(&"public".to_string()), "{schemas:?}");

    assert_metadata_matrix(&service, &profile, &database, "sqlly_meta").await;

    let routines = service
        .list_programmable_objects(&profile, &database, Some("sqlly_meta"))
        .await
        .unwrap();
    assert!(
        routines.iter().any(|r| r.name == "sqlly_fn"),
        "routines: {:?}",
        routines.iter().map(|r| &r.name).collect::<Vec<_>>()
    );

    let params = service
        .list_procedure_parameters(&profile, &database, "sqlly_meta", "sqlly_fn")
        .await
        .unwrap();
    assert!(
        params.iter().any(|p| p.name.contains('x')),
        "params: {params:?}"
    );

    run_sql(&executor, &profile, "DROP SCHEMA sqlly_meta CASCADE").await;
}

/// Declarative partitions are still listed as tables (IntelliSense needs
/// them), each naming its direct parent, and the schema count no longer
/// counts them (DataGrip DBE-27376).
#[tokio::test]
async fn postgres_partitions_name_their_parent_live() {
    let Some(profile) = pg_profile() else {
        eprintln!("skipping: SQLLY_PG_* env vars not set");
        return;
    };
    let database = profile.database.clone().unwrap();
    let (executor, service) = service();
    run_sql(
        &executor,
        &profile,
        "DROP SCHEMA IF EXISTS sqlly_parts CASCADE",
    )
    .await;
    run_sql(
        &executor,
        &profile,
        "CREATE SCHEMA sqlly_parts; \
         CREATE TABLE sqlly_parts.orders (id INT, placed DATE NOT NULL) PARTITION BY RANGE (placed); \
         CREATE TABLE sqlly_parts.orders_2025 PARTITION OF sqlly_parts.orders FOR VALUES FROM ('2025-01-01') TO ('2026-01-01'); \
         CREATE TABLE sqlly_parts.orders_2026 PARTITION OF sqlly_parts.orders FOR VALUES FROM ('2026-01-01') TO ('2027-01-01') PARTITION BY RANGE (placed); \
         CREATE TABLE sqlly_parts.orders_2026_h1 PARTITION OF sqlly_parts.orders_2026 FOR VALUES FROM ('2026-01-01') TO ('2026-07-01'); \
         CREATE TABLE sqlly_parts.customers (id INT PRIMARY KEY);",
    )
    .await;

    let tables = service
        .list_tables(&profile, &database, Some("sqlly_parts"))
        .await
        .unwrap();
    let parent_of = |name: &str| {
        tables
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("{name} missing: {tables:?}"))
            .partition_of
            .clone()
    };
    let parent = |t: &str| Some(("sqlly_parts".to_string(), t.to_string()));
    assert_eq!(parent_of("orders"), None);
    assert_eq!(parent_of("customers"), None);
    assert_eq!(parent_of("orders_2025"), parent("orders"));
    assert_eq!(parent_of("orders_2026"), parent("orders"));
    assert_eq!(parent_of("orders_2026_h1"), parent("orders_2026"));

    let counts = service
        .list_schemas_with_counts(&profile, &database)
        .await
        .unwrap();
    let count = counts
        .iter()
        .find(|(name, _)| name == "sqlly_parts")
        .and_then(|(_, count)| *count);
    assert_eq!(count, Some(2), "orders + customers, partitions not counted");

    run_sql(&executor, &profile, "DROP SCHEMA sqlly_parts CASCADE").await;
}

/// dbcode #1240 side finding: PostgreSQL 18 stores each NOT NULL column as a
/// `pg_constraint` row (`contype = 'n'`). The Constraints folder lists only
/// key and check constraints; NOT NULL shows on the columns.
#[tokio::test]
async fn postgres_constraints_folder_omits_not_null_live() {
    let Some(profile) = pg_profile() else {
        eprintln!("skipping: SQLLY_PG_* env vars not set");
        return;
    };
    let database = profile.database.clone().unwrap();
    let (executor, service) = service();
    run_sql(
        &executor,
        &profile,
        "DROP SCHEMA IF EXISTS sqlly_meta_nn CASCADE",
    )
    .await;
    run_sql(
        &executor,
        &profile,
        "CREATE SCHEMA sqlly_meta_nn; \
         CREATE TABLE sqlly_meta_nn.orders (id INT PRIMARY KEY, code TEXT NOT NULL UNIQUE, \
         qty INT NOT NULL CONSTRAINT orders_qty_positive CHECK (qty > 0));",
    )
    .await;

    let constraints = service
        .list_constraints(&profile, &database, "sqlly_meta_nn", "orders")
        .await
        .unwrap();
    let mut listed: Vec<(&str, &str)> = constraints
        .iter()
        .map(|c| (c.name.as_str(), c.detail.as_deref().unwrap_or_default()))
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        [
            ("orders_code_key", "UNIQUE_CONSTRAINT"),
            ("orders_pkey", "PRIMARY_KEY_CONSTRAINT"),
            ("orders_qty_positive", "CHECK_CONSTRAINT"),
        ],
        "{constraints:?}"
    );

    run_sql(&executor, &profile, "DROP SCHEMA sqlly_meta_nn CASCADE").await;
}

fn mysql_profile() -> Option<ConnectionProfile> {
    let server = std::env::var("SQLLY_MYSQL_SERVER").ok()?;
    let user = std::env::var("SQLLY_MYSQL_USER").ok()?;
    let mut p = ConnectionProfile::sql_login(
        "mysql-meta",
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_MYSQL_PASSWORD".into(),
        },
    );
    p.port = std::env::var("SQLLY_MYSQL_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3306);
    p.database = std::env::var("SQLLY_MYSQL_DATABASE").ok();
    p.database_type = DatabaseType::MySql;
    p.encrypt = false;
    Some(p)
}

#[tokio::test]
async fn mysql_metadata_matrix_live() {
    let Some(profile) = mysql_profile() else {
        eprintln!("skipping: SQLLY_MYSQL_* env vars not set");
        return;
    };
    let Some(database) = profile.database.clone() else {
        eprintln!("skipping: SQLLY_MYSQL_DATABASE not set");
        return;
    };
    let (executor, service) = service();
    run_sql(&executor, &profile, "DROP VIEW IF EXISTS sqlly_parent_view").await;
    run_sql(&executor, &profile, "DROP TABLE IF EXISTS sqlly_child").await;
    run_sql(&executor, &profile, "DROP TABLE IF EXISTS sqlly_parent").await;
    run_sql(
        &executor,
        &profile,
        "CREATE TABLE sqlly_parent (id INT PRIMARY KEY, label TEXT); \
         CREATE TABLE sqlly_child (id INT PRIMARY KEY, parent_id INT NOT NULL, FOREIGN KEY (parent_id) REFERENCES sqlly_parent(id)); \
         CREATE VIEW sqlly_parent_view AS SELECT id, label FROM sqlly_parent;",
    )
    .await;

    // MySQL's namespace IS the database.
    let schemas = service.list_schemas(&profile, &database).await.unwrap();
    assert_eq!(schemas, vec![database.clone()], "{schemas:?}");

    assert_metadata_matrix(&service, &profile, &database, &database).await;

    run_sql(&executor, &profile, "DROP VIEW sqlly_parent_view").await;
    run_sql(&executor, &profile, "DROP TABLE sqlly_child").await;
    run_sql(&executor, &profile, "DROP TABLE sqlly_parent").await;
}

async fn assert_ok<T>(result: Result<T, sqlly_core::StudioError>) {
    result.unwrap_or_else(|e| panic!("metadata list failed: {e}"));
}

#[tokio::test]
async fn postgres_metadata_new_kinds_live() {
    let Some(profile) = pg_profile() else {
        eprintln!("skipping: SQLLY_PG_* env vars not set");
        return;
    };
    let database = profile.database.clone().unwrap();
    let (_, service) = service();

    assert_ok(service.list_sequences(&profile, &database, None).await).await;
    assert_ok(service.list_extensions(&profile, &database).await).await;
    assert_ok(service.list_available_extensions(&profile, &database).await).await;
    assert_ok(
        service
            .list_materialized_views(&profile, &database, None)
            .await,
    )
    .await;
    assert_ok(
        service
            .list_database_triggers(&profile, &database, None)
            .await,
    )
    .await;
}

#[tokio::test]
async fn mysql_metadata_new_kinds_live() {
    let Some(profile) = mysql_profile() else {
        eprintln!("skipping: SQLLY_MYSQL_* env vars not set");
        return;
    };
    let Some(database) = profile.database.clone() else {
        eprintln!("skipping: SQLLY_MYSQL_DATABASE not set");
        return;
    };
    let (_, service) = service();

    assert_ok(service.list_events(&profile, &database, None).await).await;
    assert_ok(service.list_sequences(&profile, &database, None).await).await;
    assert_ok(
        service
            .list_database_triggers(&profile, &database, None)
            .await,
    )
    .await;
}

fn sqlserver_profile() -> Option<ConnectionProfile> {
    let server = std::env::var("SQLLY_SQL_SERVER").ok()?;
    let user = std::env::var("SQLLY_SQL_USER").ok()?;
    let mut p = ConnectionProfile::sql_login(
        "sql-meta",
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_SQL_PASSWORD".into(),
        },
    );
    p.port = std::env::var("SQLLY_SQL_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1433);
    p.database = std::env::var("SQLLY_SQL_DATABASE")
        .ok()
        .or(Some("master".into()));
    p.database_type = DatabaseType::SqlServer;
    p.encrypt = false;
    // Local test containers present SQL Server's self-signed certificate.
    p.trust_server_certificate = true;
    Some(p)
}

#[tokio::test]
async fn sqlserver_metadata_new_kinds_live() {
    let Some(profile) = sqlserver_profile() else {
        eprintln!("skipping: SQLLY_SQL_* env vars not set");
        return;
    };
    let database = profile.database.clone().unwrap();
    let (_, service) = service();

    assert_ok(service.list_sequences(&profile, &database, None).await).await;
    assert_ok(service.list_synonyms(&profile, &database, None).await).await;
    assert_ok(
        service
            .list_database_triggers(&profile, &database, None)
            .await,
    )
    .await;
}

#[tokio::test]
async fn sqlite_metadata_new_kinds_live() {
    let dir = std::env::temp_dir().join(format!("sqlly-meta-new-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("meta.db");
    let mut profile = ConnectionProfile::sql_login(
        "sqlite-meta-new",
        db_path.to_string_lossy().as_ref(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;

    let database = db_path.to_string_lossy().to_string();
    let (_, service) = service();

    assert_ok(
        service
            .list_database_triggers(&profile, &database, None)
            .await,
    )
    .await;

    std::fs::remove_dir_all(&dir).ok();
}

fn mariadb_profile() -> Option<ConnectionProfile> {
    let server = std::env::var("SQLLY_MARIADB_SERVER").ok()?;
    let user = std::env::var("SQLLY_MARIADB_USER").ok()?;
    let mut p = ConnectionProfile::sql_login(
        "mariadb-meta",
        server,
        user,
        SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_MARIADB_PASSWORD".into(),
        },
    );
    p.port = std::env::var("SQLLY_MARIADB_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3306);
    p.database = std::env::var("SQLLY_MARIADB_DATABASE").ok();
    p.database_type = DatabaseType::MariaDb;
    p.encrypt = false;
    Some(p)
}

/// MariaDB 11.4+ packages: listed once in their own listing (not as a
/// function), and their scripted source — spec and body — recreates the
/// package when run statement by statement the way a query tab splits it.
#[tokio::test]
async fn mariadb_packages_list_and_script_live() {
    let Some(profile) = mariadb_profile() else {
        eprintln!("skipping: SQLLY_MARIADB_* env vars not set");
        return;
    };
    let Some(database) = profile.database.clone() else {
        eprintln!("skipping: SQLLY_MARIADB_DATABASE not set");
        return;
    };
    let (executor, service) = service();
    run_sql(&executor, &profile, "DROP PACKAGE IF EXISTS sqlly_live_pkg").await;
    run_sql(
        &executor,
        &profile,
        "CREATE PACKAGE sqlly_live_pkg\n  FUNCTION add_one(a INT) RETURNS INT;\n  PROCEDURE greet(who VARCHAR(20));\nEND",
    )
    .await;
    run_sql(
        &executor,
        &profile,
        "CREATE PACKAGE BODY sqlly_live_pkg\n  FUNCTION add_one(a INT) RETURNS INT\n  BEGIN\n    RETURN a + 1;\n  END;\n  PROCEDURE greet(who VARCHAR(20))\n  BEGIN\n    SELECT CONCAT('hi ', who);\n  END;\nEND",
    )
    .await;

    let packages = service
        .list_packages(&profile, &database, None)
        .await
        .unwrap();
    let names: Vec<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names.iter().filter(|n| **n == "sqlly_live_pkg").count(),
        1,
        "packages: {names:?}"
    );
    let routines = service
        .list_programmable_objects(&profile, &database, None)
        .await
        .unwrap();
    assert!(
        routines.iter().all(|r| r.name != "sqlly_live_pkg"),
        "a package is not a routine: {:?}",
        routines.iter().map(|r| &r.name).collect::<Vec<_>>()
    );

    let source = service
        .object_definition_text(
            &profile,
            &database,
            &sqlly_intel::metadata::MetadataQuery::PackageDefinition {
                schema: database.clone(),
                name: "sqlly_live_pkg".into(),
            },
        )
        .await
        .unwrap()
        .expect("package source");
    assert!(source.contains("CREATE OR REPLACE PACKAGE `"), "{source}");
    assert!(
        source.contains("CREATE OR REPLACE PACKAGE BODY `"),
        "{source}"
    );
    assert!(source.contains("RETURN a + 1;"), "{source}");

    // Recreate from the script: drop, then run each statement the MySQL
    // splitter yields (it honors the DELIMITER block).
    run_sql(&executor, &profile, "DROP PACKAGE sqlly_live_pkg").await;
    let statements =
        sqlly_lang::sqllex::split_statements(&source, sqlly_lang::sqlmodel::Dialect::MySql);
    assert_eq!(statements.len(), 2, "spec + body: {statements:?}");
    for statement in &statements {
        run_sql(&executor, &profile, statement.text).await;
    }
    let packages = service
        .list_packages(&profile, &database, None)
        .await
        .unwrap();
    assert!(packages.iter().any(|p| p.name == "sqlly_live_pkg"));
    run_sql(&executor, &profile, "DROP PACKAGE sqlly_live_pkg").await;

    // An Oracle-mode package only parses under sql_mode=ORACLE: the script
    // switches to it and back. One execute keeps the session's mode.
    run_sql(
        &executor,
        &profile,
        "SET sql_mode = 'ORACLE'; CREATE OR REPLACE PACKAGE sqlly_live_ora AS\n  FUNCTION f1 RETURN INT;\nEND; CREATE OR REPLACE PACKAGE BODY sqlly_live_ora AS\n  FUNCTION f1 RETURN INT AS BEGIN RETURN 1; END;\nEND",
    )
    .await;
    let source = service
        .object_definition_text(
            &profile,
            &database,
            &sqlly_intel::metadata::MetadataQuery::PackageDefinition {
                schema: database.clone(),
                name: "sqlly_live_ora".into(),
            },
        )
        .await
        .unwrap()
        .expect("oracle-mode package source");
    assert!(source.contains("SET sql_mode = 'ORACLE';"), "{source}");
    run_sql(&executor, &profile, "DROP PACKAGE sqlly_live_ora").await;
    let statements =
        sqlly_lang::sqllex::split_statements(&source, sqlly_lang::sqlmodel::Dialect::MySql);
    let script = statements
        .iter()
        .map(|s| s.text)
        .collect::<Vec<_>>()
        .join(";\n");
    run_sql(&executor, &profile, &script).await;
    let packages = service
        .list_packages(&profile, &database, None)
        .await
        .unwrap();
    assert!(packages.iter().any(|p| p.name == "sqlly_live_ora"));
    run_sql(&executor, &profile, "DROP PACKAGE sqlly_live_ora").await;
}

/// SQL Server external tables: kept out of the Tables listing, listed on
/// their own, and scripted as CREATE EXTERNAL TABLE with their WITH
/// options — a script that recreates the table. Needs a database where the
/// login may create a master key, credential, data source and file format
/// (the PolyBase feature itself is not required to define them).
#[tokio::test]
async fn sqlserver_external_tables_list_and_script_live() {
    let Some(profile) = sqlserver_profile() else {
        eprintln!("skipping: SQLLY_SQL_* env vars not set");
        return;
    };
    let database = profile.database.clone().unwrap();
    if database.eq_ignore_ascii_case("master") {
        eprintln!("skipping: set SQLLY_SQL_DATABASE to a scratch database");
        return;
    }
    let (executor, service) = service();
    let cleanup = "IF OBJECT_ID(N'dbo.sqlly_live_ext') IS NOT NULL DROP EXTERNAL TABLE dbo.sqlly_live_ext; \
         IF EXISTS (SELECT 1 FROM sys.external_file_formats WHERE name = N'sqlly_live_pq') DROP EXTERNAL FILE FORMAT sqlly_live_pq; \
         IF EXISTS (SELECT 1 FROM sys.external_data_sources WHERE name = N'sqlly_live_ds') DROP EXTERNAL DATA SOURCE sqlly_live_ds; \
         IF EXISTS (SELECT 1 FROM sys.database_scoped_credentials WHERE name = N'sqlly_live_cred') DROP DATABASE SCOPED CREDENTIAL sqlly_live_cred;";
    run_sql(&executor, &profile, cleanup).await;
    run_sql(
        &executor,
        &profile,
        "IF NOT EXISTS (SELECT 1 FROM sys.symmetric_keys WHERE name = '##MS_DatabaseMasterKey##') CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'Sqlly_live_Mk1!';",
    )
    .await;
    run_sql(&executor, &profile, "CREATE DATABASE SCOPED CREDENTIAL sqlly_live_cred WITH IDENTITY = 'S3 Access Key', SECRET = 'key:secret';").await;
    run_sql(&executor, &profile, "CREATE EXTERNAL DATA SOURCE sqlly_live_ds WITH (LOCATION = 's3://127.0.0.1:9000/bucket', CREDENTIAL = sqlly_live_cred);").await;
    run_sql(
        &executor,
        &profile,
        "CREATE EXTERNAL FILE FORMAT sqlly_live_pq WITH (FORMAT_TYPE = PARQUET);",
    )
    .await;
    run_sql(&executor, &profile, "CREATE EXTERNAL TABLE dbo.sqlly_live_ext (id int NOT NULL, label nvarchar(50) NULL) WITH (LOCATION = '/sales/*.parquet', DATA_SOURCE = sqlly_live_ds, FILE_FORMAT = sqlly_live_pq);").await;

    let tables = service
        .list_tables(&profile, &database, None)
        .await
        .unwrap();
    assert!(
        tables.iter().all(|t| t.name != "sqlly_live_ext"),
        "external tables stay out of Tables"
    );
    let external = service
        .list_external_tables(&profile, &database, Some("dbo"))
        .await
        .unwrap();
    assert!(external.iter().any(|t| t.name == "sqlly_live_ext"));

    let target = sqlly_intel::intellisense::NavigationTarget::Table {
        catalog: None,
        schema: "dbo".into(),
        name: "sqlly_live_ext".into(),
        clicked: sqlly_intel::intellisense::ClickedRole::Table,
    };
    let document =
        sqlly_services::fetch_ddl_document(executor.as_ref(), &profile, &database, &target)
            .await
            .unwrap();
    assert!(document.error.is_none(), "{:?}", document.error);
    let ddl = document.primary_source().unwrap().body.clone();
    assert!(
        ddl.starts_with("CREATE EXTERNAL TABLE [dbo].[sqlly_live_ext] ("),
        "{ddl}"
    );
    assert!(ddl.contains("[id] int NOT NULL"), "{ddl}");
    assert!(ddl.contains("[label] nvarchar(50)"), "{ddl}");
    assert!(ddl.contains("LOCATION = N'/sales/*.parquet'"), "{ddl}");
    assert!(ddl.contains("DATA_SOURCE = [sqlly_live_ds]"), "{ddl}");
    assert!(ddl.contains("FILE_FORMAT = [sqlly_live_pq]"), "{ddl}");
    assert!(
        !ddl.contains("REJECT_"),
        "default reject options left out: {ddl}"
    );

    // The script recreates the table.
    run_sql(
        &executor,
        &profile,
        "DROP EXTERNAL TABLE dbo.sqlly_live_ext;",
    )
    .await;
    run_sql(&executor, &profile, &ddl).await;
    let external = service
        .list_external_tables(&profile, &database, None)
        .await
        .unwrap();
    assert!(external.iter().any(|t| t.name == "sqlly_live_ext"));

    run_sql(&executor, &profile, cleanup).await;
}
