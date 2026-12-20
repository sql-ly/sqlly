//! Cross-dialect DDL conversion regressions: "now" defaults, serial /
//! auto-increment columns, the source engine's default schema, and
//! constraints ClickHouse does not have. Inputs mirror the online Diagram
//! Studio samples (DBML) and a typical PostgreSQL schema (DDL).

mod support;

use sqlly_diagram_io::{dbml, sql};
use sqlly_diagram_model::{Diagram, DiagramId, Dialect};
use support::*;

const PG_DDL: &str = "CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  big BIGSERIAL,
  email varchar(255) UNIQUE NOT NULL,
  active boolean NOT NULL DEFAULT true,
  created_at timestamptz NOT NULL DEFAULT now(),
  seen timestamp DEFAULT now(),
  d date DEFAULT CURRENT_DATE
);
CREATE SCHEMA billing;
CREATE TABLE billing.invoices (
  id bigserial PRIMARY KEY,
  user_id int NOT NULL REFERENCES users(id),
  issued_at timestamp NOT NULL DEFAULT now()
);
";

/// Shaped like the Studio's PostgreSQL samples, plus a serial key and a
/// `now()` default.
const STUDIO_DBML: &str = "Project studio {
  database_type: 'PostgreSQL'
}

Table customers {
  id serial [pk]
  email varchar(255) [unique, not null]
  active boolean [not null, default: true]
  created_at timestamptz [not null, default: `now()`]
}

Table orders {
  id uuid [pk, not null]
  customer_id integer [not null, ref: > customers.id]
  placed_at timestamp [not null, default: `now()`]
}
";

fn pg_ddl() -> Diagram {
    sql::import_ddl(
        PG_DDL,
        Dialect::Postgres,
        DiagramId::from(TEST_NAMESPACE),
        "pg",
        &mut seeded_ids(),
        None,
    )
    .diagram
}

fn studio_dbml() -> Diagram {
    dbml::import_dbml(
        STUDIO_DBML,
        Dialect::Postgres,
        DiagramId::from(TEST_NAMESPACE),
        "studio",
        &mut seeded_ids(),
        None,
    )
    .diagram
}

fn emit(diagram: &Diagram, dialect: Dialect) -> String {
    sql::emit_ddl(diagram, dialect).sql
}

fn assert_contains(sql: &str, needle: &str) {
    assert!(sql.contains(needle), "expected `{needle}` in:\n{sql}");
}

fn assert_lacks(sql: &str, needle: &str) {
    assert!(
        !sql.to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "unexpected `{needle}` in:\n{sql}"
    );
}

// ---- 1. "now" defaults --------------------------------------------------

#[test]
fn now_default_maps_to_sql_server_function_matching_column_type() {
    let sql = emit(&pg_ddl(), Dialect::SqlServer);
    assert_contains(
        &sql,
        "created_at DATETIMEOFFSET DEFAULT SYSDATETIMEOFFSET() NOT NULL",
    );
    assert_contains(&sql, "seen DATETIME2 DEFAULT SYSDATETIME()");
    assert_contains(&sql, "d DATE DEFAULT CAST(GETDATE() AS DATE)");
    assert_contains(&sql, "active BIT DEFAULT 1 NOT NULL");
    assert_lacks(&sql, "now()");
    assert_lacks(&sql, "DEFAULT true");
}

#[test]
fn now_default_maps_for_sqlite_mysql_and_clickhouse() {
    let diagram = pg_ddl();
    let sqlite = emit(&diagram, Dialect::Sqlite);
    assert_contains(
        &sqlite,
        "created_at TEXT DEFAULT CURRENT_TIMESTAMP NOT NULL",
    );
    assert_contains(&sqlite, "d TEXT DEFAULT CURRENT_DATE");
    assert_lacks(&sqlite, "now()");

    for dialect in [Dialect::MySql, Dialect::MariaDb] {
        let sql = emit(&diagram, dialect);
        // MySQL accepts NOW() on TIMESTAMP/DATETIME; other types need an
        // expression default in parentheses.
        assert_contains(&sql, "created_at TIMESTAMP DEFAULT now() NOT NULL");
        assert_contains(&sql, "d DATE DEFAULT (CURRENT_DATE)");
    }

    let clickhouse = emit(&diagram, Dialect::ClickHouse);
    assert_contains(
        &clickhouse,
        "created_at DateTime64(3) DEFAULT now() NOT NULL",
    );
    assert_contains(&clickhouse, "d Date DEFAULT today()");
}

#[test]
fn sql_server_getdate_maps_back_to_postgres_and_sqlite() {
    let diagram = sql::import_ddl(
        "CREATE TABLE t (id INT NOT NULL, at DATETIME2 DEFAULT (getdate()));",
        Dialect::SqlServer,
        DiagramId::from(TEST_NAMESPACE),
        "mssql",
        &mut seeded_ids(),
        None,
    )
    .diagram;
    assert_contains(
        &emit(&diagram, Dialect::Postgres),
        "at timestamp DEFAULT CURRENT_TIMESTAMP",
    );
    assert_contains(
        &emit(&diagram, Dialect::Sqlite),
        "at TEXT DEFAULT CURRENT_TIMESTAMP",
    );
    // Same dialect: written exactly as imported.
    assert_contains(&emit(&diagram, Dialect::SqlServer), "DEFAULT (getdate())");
}

// ---- 2. serial / auto-increment -----------------------------------------

#[test]
fn serial_maps_to_each_engines_auto_increment() {
    let diagram = pg_ddl();

    let mssql = emit(&diagram, Dialect::SqlServer);
    assert_contains(&mssql, "id INT IDENTITY(1,1)");
    assert_contains(&mssql, "id BIGINT IDENTITY(1,1)");
    // One IDENTITY per table: the second serial is a plain BIGINT, noted.
    assert_contains(&mssql, "big BIGINT,");
    assert_contains(&mssql, "-- `big` is a plain integer column here");

    for dialect in [Dialect::MySql, Dialect::MariaDb] {
        let sql = emit(&diagram, dialect);
        assert_contains(&sql, "id INT AUTO_INCREMENT");
        assert_contains(&sql, "id BIGINT AUTO_INCREMENT");
        assert_contains(&sql, "big BIGINT,");
    }

    let sqlite = emit(&diagram, Dialect::Sqlite);
    assert_contains(&sqlite, "id INTEGER PRIMARY KEY AUTOINCREMENT");
    assert_lacks(&sqlite, "PRIMARY KEY(id)");

    let clickhouse = emit(&diagram, Dialect::ClickHouse);
    assert_contains(&clickhouse, "id Int32,");
    assert_contains(&clickhouse, "id Int64,");
    assert_contains(
        &clickhouse,
        "-- `id` is a plain integer column here: ClickHouse has no auto-increment",
    );

    for sql in [&mssql, &sqlite, &clickhouse] {
        assert_lacks(sql, "serial");
    }
}

#[test]
fn postgres_keeps_serial_spelling_including_bigserial() {
    let sql = emit(&pg_ddl(), Dialect::Postgres);
    assert_contains(&sql, "id SERIAL,");
    assert_contains(&sql, "big BIGSERIAL,");
    assert_contains(&sql, "id bigserial,");
    assert_lacks(&sql, "GENERATED");
}

#[test]
fn dbml_serial_maps_to_auto_increment() {
    let diagram = studio_dbml();
    assert_contains(&emit(&diagram, Dialect::SqlServer), "id INT IDENTITY(1,1)");
    assert_contains(&emit(&diagram, Dialect::MySql), "id INT AUTO_INCREMENT");
    assert_contains(
        &emit(&diagram, Dialect::Sqlite),
        "id INTEGER PRIMARY KEY AUTOINCREMENT",
    );
    assert_contains(&emit(&diagram, Dialect::ClickHouse), "id Int32,");
}

#[test]
fn mysql_same_dialect_serial_is_left_alone() {
    let diagram = sql::import_ddl(
        "CREATE TABLE t (id SERIAL, name VARCHAR(10));",
        Dialect::MySql,
        DiagramId::from(TEST_NAMESPACE),
        "mysql",
        &mut seeded_ids(),
        None,
    )
    .diagram;
    let sql = emit(&diagram, Dialect::MySql);
    assert_contains(&sql, "id SERIAL,");
    assert_lacks(&sql, "AUTO_INCREMENT");
}

// ---- 3. the source engine's default schema --------------------------------

#[test]
fn postgres_public_schema_is_dropped_for_other_engines() {
    let diagram = pg_ddl();
    for dialect in [
        Dialect::SqlServer,
        Dialect::MySql,
        Dialect::MariaDb,
        Dialect::Sqlite,
        Dialect::ClickHouse,
    ] {
        let sql = emit(&diagram, dialect);
        assert_lacks(&sql, "public.");
        assert_lacks(&sql, "CREATE SCHEMA public");
        assert_lacks(&sql, "[public]");
        assert_contains(&sql, "CREATE TABLE users (");
    }
}

#[test]
fn user_named_schemas_are_kept() {
    let diagram = pg_ddl();
    let mssql = emit(&diagram, Dialect::SqlServer);
    assert_contains(&mssql, "CREATE SCHEMA billing;\nGO\n");
    assert_contains(&mssql, "CREATE TABLE billing.invoices (");
    assert_contains(&mssql, "REFERENCES users (id)");

    let mysql = emit(&diagram, Dialect::MySql);
    assert_contains(&mysql, "-- billing must exist first");
    assert_contains(&mysql, "CREATE TABLE billing.invoices (");

    let sqlite = emit(&diagram, Dialect::Sqlite);
    assert_contains(&sqlite, "-- billing must be an attached database");
    assert_contains(&sqlite, "CREATE TABLE billing.invoices (");
}

#[test]
fn sql_server_dbo_is_dropped_for_postgres() {
    let diagram = sql::import_ddl(
        "CREATE TABLE dbo.users (id INT NOT NULL PRIMARY KEY);",
        Dialect::SqlServer,
        DiagramId::from(TEST_NAMESPACE),
        "mssql",
        &mut seeded_ids(),
        None,
    )
    .diagram;
    let sql = emit(&diagram, Dialect::Postgres);
    assert_lacks(&sql, "dbo");
    assert_contains(&sql, "CREATE TABLE users (");
}

// ---- 4. ClickHouse unique constraints and foreign keys --------------------

#[test]
fn clickhouse_omits_unique_and_foreign_keys_with_a_comment() {
    for diagram in [pg_ddl(), studio_dbml()] {
        let emission = sql::emit_ddl(&diagram, Dialect::ClickHouse);
        let sql = &emission.sql;
        assert_lacks(sql, "  UNIQUE(");
        assert_lacks(sql, "FOREIGN KEY(");
        assert_lacks(sql, "ALTER TABLE");
        assert_contains(
            sql,
            "-- UNIQUE (email) omitted: ClickHouse has no unique constraints",
        );
        assert!(
            emission
                .diagnostics
                .iter()
                .any(|d| d.message.contains("ClickHouse has no unique constraints")),
            "missing unique diagnostic"
        );
    }
    let sql = emit(&studio_dbml(), Dialect::ClickHouse);
    assert_contains(
        &sql,
        "-- FOREIGN KEY (customer_id) REFERENCES customers omitted: ClickHouse has no foreign keys",
    );
}

// ---- incidental fixes found while running the output -----------------------

#[test]
fn sql_server_quotes_tsql_reserved_words() {
    let diagram = dbml::import_dbml(
        "Table orgs {\n  id integer [pk]\n  plan varchar(32)\n  file text\n}\n",
        Dialect::Postgres,
        DiagramId::from(TEST_NAMESPACE),
        "orgs",
        &mut seeded_ids(),
        None,
    )
    .diagram;
    let mssql = emit(&diagram, Dialect::SqlServer);
    assert_contains(&mssql, "[plan] VARCHAR(32)");
    assert_contains(&mssql, "[file] NVARCHAR(MAX)");
    // Other engines are unaffected.
    assert_contains(
        &emit(&diagram, Dialect::Postgres),
        "plan character varying(32)",
    );
}

#[test]
fn sqlite_index_qualifies_the_index_not_the_table() {
    let diagram = sql::import_ddl(
        "CREATE SCHEMA billing;
CREATE TABLE billing.invoices (id int PRIMARY KEY, user_id int);
CREATE INDEX invoices_user_idx ON billing.invoices (user_id);",
        Dialect::Postgres,
        DiagramId::from(TEST_NAMESPACE),
        "pg",
        &mut seeded_ids(),
        None,
    )
    .diagram;
    assert_contains(
        &emit(&diagram, Dialect::Sqlite),
        "CREATE INDEX billing.invoices_user_idx ON invoices (user_id);",
    );
}
