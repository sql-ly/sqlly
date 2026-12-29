//! Data Transfer into PostgreSQL, from every kind of source, against real
//! servers. Ignored by default and does nothing without `SQLLY_CHANGE_LIVE=1`;
//! the servers are named like those of `data_change_live.rs`, and only
//! databases created here (`safe_data_changes_transfer_*`) are used.
#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{
    CellValue, ConnectionKind, ConnectionProfile, DatabaseType, SecretProvider, SecretRef,
};
use sqlly_services::data_change::session::{Connector, ProfileConnector};
use sqlly_services::{
    Services,
    transfer::{
        plan::{NameCasing, TransferColumn, TransferMode, TransferPlan, TransferTable},
        run::{TransferCancel, TransferOutcome, run_transfer},
        sink::open_sink,
    },
};

fn profile(db: DatabaseType, prefix: &str, database: &str) -> Option<ConnectionProfile> {
    if std::env::var("SQLLY_CHANGE_LIVE").as_deref() != Ok("1") {
        return None;
    }
    let env = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let mut profile = ConnectionProfile::sql_login(
        "live",
        env("NICHE_DB_HOST"),
        env(&format!("{prefix}_USER")),
        SecretRef {
            provider: SecretProvider::InMemory,
            key: env("NICHE_DB_PASSWORD"),
        },
    );
    profile.port = env(&format!("{prefix}_PORT")).parse().unwrap();
    profile.database = Some(database.into());
    profile.database_type = db;
    profile.trust_server_certificate = true;
    // Only the SQL Server container speaks TLS.
    profile.encrypt = db == DatabaseType::SqlServer;
    Some(profile)
}

fn sqlite(path: &std::path::Path) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "live",
        path.to_string_lossy().to_string(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.database_type = DatabaseType::Sqlite;
    profile
}

async fn batch(profile: &ConnectionProfile, sql: &str) {
    let mut session = ProfileConnector(profile.clone()).open().await.unwrap();
    for part in sql.split(";;").filter(|part| !part.trim().is_empty()) {
        let done = session.batch(part.trim()).await;
        done.unwrap_or_else(|e| panic!("{part}: {e}"));
    }
}

async fn create(server: &ConnectionProfile, database: &str) {
    assert!(database.starts_with("safe_data_changes_transfer_"));
    drop_database(server, database).await;
    batch(server, &format!("CREATE DATABASE {database}")).await;
}

async fn drop_database(server: &ConnectionProfile, database: &str) {
    let sql = match server.database_type.connection_kind() {
        ConnectionKind::PostgresWire => format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"),
        ConnectionKind::Tds => format!(
            "IF DB_ID('{database}') IS NOT NULL BEGIN ALTER DATABASE {database} SET SINGLE_USER \
             WITH ROLLBACK IMMEDIATE; DROP DATABASE {database} END"
        ),
        _ => format!("DROP DATABASE IF EXISTS {database}"),
    };
    batch(server, &sql).await;
}

/// Rows of the target as PostgreSQL prints them.
async fn rows(target: &ConnectionProfile, sql: &str) -> Vec<String> {
    use sqlly_engines::pg;
    let client = pg::open_client(target).await.unwrap();
    let plain = "SET datestyle = 'ISO, MDY'; SET timezone = 'UTC'";
    pg::execute_batch_on_client(&client, plain).await.unwrap();
    let found = pg::query_rows_on_client(&client, sql, &[]).await;
    let found = found.unwrap_or_else(|e| panic!("{sql}: {e}")).remove(0);
    let text = |cell: &CellValue| match cell {
        CellValue::String(s) => s.clone(),
        other => format!("{other:?}"),
    };
    found.rows.iter().map(|row| text(&row[0])).collect()
}

/// The first column is the key. `transfer` reads the types from the server;
/// those written here say what they are.
fn table(schema: Option<&str>, name: &str, columns: &[(&str, &str)]) -> TransferTable {
    let column = |(i, (name, source_type)): (usize, &(&str, &str))| TransferColumn {
        name: name.to_string(),
        source_type: source_type.to_string(),
        nullable: i > 0,
        is_identity: false,
        pk_ordinal: (i == 0).then_some(1),
    };
    TransferTable {
        schema: schema.map(Into::into),
        name: name.into(),
        columns: columns.iter().enumerate().map(column).collect(),
        depends_on: Vec::new(),
    }
}

async fn transfer(
    from: &ConnectionProfile,
    to: &ConnectionProfile,
    mut table: TransferTable,
    mode: TransferMode,
) -> TransferOutcome {
    let source = Services::new();
    // The way the app and the CLI learn the types.
    let database = from.database.as_deref().unwrap_or("main");
    let listed = source.metadata.list_full_columns(from, database).await;
    let listed = listed.unwrap();
    for column in &mut table.columns {
        let mut rows = listed.iter();
        let found = rows.find(|row| row.object == table.name && row.column == column.name);
        let found = found.unwrap_or_else(|| panic!("{} is not listed", column.name));
        column.source_type = found.type_name.clone().unwrap_or_default();
        column.nullable = found.nullable.unwrap_or(true);
    }
    let schema = match to.database_type {
        DatabaseType::Postgres => Some("public"),
        DatabaseType::SqlServer => Some("dbo"),
        // Where the source's schema means nothing, the database is the target.
        _ => Some(""),
    };
    let plan = TransferPlan {
        source: from.database_type,
        target: to.database_type,
        target_schema: schema.map(Into::into),
        mode,
        casing: NameCasing::AsIs,
        tables: vec![table],
    };
    let mut sink = open_sink(to).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let cancel = TransferCancel::default();
    let outcome = run_transfer(&source, from, &mut sink, &plan, tx, cancel).await;
    drain.await.unwrap();
    outcome
}

fn error(outcome: &TransferOutcome) -> String {
    let error = outcome.error.as_ref().expect("a refusal");
    error.to_string()
}

struct Source {
    profile: ConnectionProfile,
    server: Option<(ConnectionProfile, String)>,
    schema: Option<&'static str>,
    /// Creates and fills `things`: a full row, a row of NULLs, a row of edges.
    seed: &'static str,
    columns: &'static [(&'static str, &'static str)],
    /// The same columns as a careful person would declare them in PostgreSQL.
    declared: &'static str,
    /// What a table made by the transfer holds.
    created: [&'static str; 3],
    /// What the declared table holds.
    stored: [&'static str; 3],
}

/// Every load mode, compared row by row.
async fn every_mode(source: Source, target: &ConnectionProfile) {
    batch(&source.profile, source.seed).await;
    let things = || table(source.schema, "things", source.columns);
    let read = "SELECT things::text FROM things ORDER BY id";
    let engine = source.profile.database_type;

    let made = transfer(&source.profile, target, things(), TransferMode::CreateTable).await;
    assert_eq!(made.error, None, "{engine:?} create");
    println!("· {engine:?} create: {:?}", rows(target, read).await);
    println!("· {engine:?} warnings: {:?}", made.warnings);
    assert_eq!(
        rows(target, read).await,
        source.created,
        "{engine:?} create"
    );

    batch(
        target,
        &format!(
            "DROP TABLE things;; CREATE TABLE things ({})",
            source.declared
        ),
    )
    .await;
    for mode in [
        TransferMode::Append,
        TransferMode::TruncateThenInsert,
        TransferMode::UpsertOnPrimaryKey,
    ] {
        let done = transfer(&source.profile, target, things(), mode).await;
        assert_eq!(done.error, None, "{engine:?} {mode:?}");
        let found = rows(target, read).await;
        println!("· {engine:?} {mode:?}: {found:?}");
        assert_eq!(found, source.stored, "{engine:?} {mode:?}");
        // An upsert has to put the source's values back.
        let first = source.columns[1].0;
        batch(target, &format!("UPDATE things SET {first} = NULL")).await;
    }

    // A second append meets the keys that are there, and nothing of it stays.
    let twice = transfer(&source.profile, target, things(), TransferMode::Append).await;
    assert!(error(&twice).contains("things"), "{}", error(&twice));
    assert_eq!(rows(target, read).await.len(), 3);

    if let Some((server, database)) = &source.server {
        drop_database(server, database).await;
    }
}

async fn target(name: &str) -> Option<(ConnectionProfile, ConnectionProfile)> {
    let database = format!("safe_data_changes_transfer_{name}");
    let server = profile(DatabaseType::Postgres, "PG", "postgres")?;
    create(&server, &database).await;
    let target = profile(DatabaseType::Postgres, "PG", &database)?;
    Some((server, target))
}

async fn done(server: &ConnectionProfile, target: &ConnectionProfile) {
    drop_database(server, target.database.as_deref().unwrap()).await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn postgres_to_postgres() {
    let Some((server, to)) = target("pg").await else {
        return;
    };
    let database = "safe_data_changes_transfer_pg_source";
    create(&server, database).await;
    let from = profile(DatabaseType::Postgres, "PG", database).unwrap();
    // The target knows the enum, and prints times by another rule.
    let mood = "CREATE TYPE mood AS ENUM ('sad', 'it''s ok');;";
    batch(&to, mood).await;
    batch(
        &server,
        "ALTER DATABASE safe_data_changes_transfer_pg SET datestyle = 'SQL, DMY'",
    )
    .await;
    let full = r#"(1,2,9223372036854775807,1234567890123456789012345678.0123456789,1.50,0.1,0.1,t,"it's , ""日本"" \\ x",abc,2026-02-28,23:59:59.999999,"2026-01-02 03:04:05.123456","2026-01-02 01:04:05.5+00",00000000-0000-0000-0000-000000000001,"\\x00ff10","{""b"" : 1,  ""a"":2}","{""b"": 1}","it's ok",10.0.0.1,"{1,NULL,3}","1 day 02:00:00")"#;
    let empty = "(2,,,,,,,,,,,,,,,,,,,,,)";
    let edge = r#"(3,-32768,-9223372036854775808,NaN,-0.01,Infinity,3.4e+38,f,"","",infinity,00:00:00,-infinity,"0044-03-15 01:02:03+00 BC",ffffffff-ffff-ffff-ffff-ffffffffffff,"\\x",null,[],sad,::1,{},00:00:00)"#;
    let source = Source {
        profile: from,
        server: Some((server.clone(), database.into())),
        schema: Some("public"),
        seed: "CREATE TYPE mood AS ENUM ('sad', 'it''s ok');; \
            CREATE TABLE things (id int PRIMARY KEY, small smallint, big bigint, num numeric, num2 numeric(6,2), \
            dbl double precision, rl real, ok boolean, txt text, vc varchar(5), d date, tm time, ts timestamp, \
            tz timestamptz, uid uuid, bin bytea, js json, jb jsonb, m mood, ip inet, arr int[], iv interval);; \
            INSERT INTO things VALUES (1, 2, 9223372036854775807, 1234567890123456789012345678.0123456789, 1.5, 0.1, 0.1, \
            true, 'it''s , \"日本\" \\ x', 'abc', '2026-02-28', '23:59:59.999999', '2026-01-02 03:04:05.123456', \
            '2026-01-02 03:04:05.5+02', '00000000-0000-0000-0000-000000000001', '\\x00ff10', '{\"b\" : 1,  \"a\":2}', \
            '{\"b\":1}', 'it''s ok', '10.0.0.1', '{1,NULL,3}', '1 day 2 hours'), \
            (3, -32768, -9223372036854775808, 'NaN', -0.01, 'Infinity', 3.4e38, false, '', '', 'infinity', '00:00', \
            '-infinity', '0044-03-15 01:02:03+00 BC', 'ffffffff-ffff-ffff-ffff-ffffffffffff', '', 'null', '[]', 'sad', \
            '::1', '{}', '0');; INSERT INTO things (id) VALUES (2)",
        columns: &[
            ("id", "integer"),
            ("small", "smallint"),
            ("big", "bigint"),
            ("num", "numeric"),
            ("num2", "numeric(6,2)"),
            ("dbl", "double precision"),
            ("rl", "real"),
            ("ok", "boolean"),
            ("txt", "text"),
            ("vc", "varchar(5)"),
            ("d", "date"),
            ("tm", "time"),
            ("ts", "timestamp"),
            ("tz", "timestamptz"),
            ("uid", "uuid"),
            ("bin", "bytea"),
            ("js", "json"),
            ("jb", "jsonb"),
            ("m", "mood"),
            ("ip", "inet"),
            ("arr", "integer[]"),
            ("iv", "interval"),
        ],
        declared: "id int PRIMARY KEY, small smallint, big bigint, num numeric, num2 numeric(6,2), \
            dbl double precision, rl real, ok boolean, txt text, vc varchar(5), d date, tm time, ts timestamp, \
            tz timestamptz, uid uuid, bin bytea, js json, jb jsonb, m mood, ip inet, arr int[], iv interval",
        created: [full, empty, edge],
        stored: [full, empty, edge],
    };
    every_mode(source, &to).await;
    done(&server, &to).await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn sql_server_to_postgres() {
    let Some((server, to)) = target("tds").await else {
        return;
    };
    let database = "safe_data_changes_transfer_tds_source";
    let tds = profile(DatabaseType::SqlServer, "MSSQL", "master").unwrap();
    create(&tds, database).await;
    let source = Source {
        profile: profile(DatabaseType::SqlServer, "MSSQL", database).unwrap(),
        server: Some((tds, database.into())),
        schema: Some("dbo"),
        seed: "CREATE TABLE things (id int PRIMARY KEY, small smallint, big bigint, num decimal(38,10), cash money, \
            dbl float, rl real, ok bit, txt nvarchar(max), vc varchar(5), d date, tm time(6), dt2 datetime2(6), \
            dto datetimeoffset(6), uid uniqueidentifier, bin varbinary(max));; \
            INSERT INTO things VALUES (1, 2, 9223372036854775807, 1234567890123456789012345678.0123456789, 1.2345, 0.1, 0.5, 1, \
            N'it''s 日本', 'abc', '2026-02-28', '23:59:59.999999', '2026-01-02T03:04:05.123456', \
            '2026-01-02T03:04:05.5+05:30', '00000000-0000-0000-0000-00000000000A', 0x00FF10), \
            (3, -32768, -9223372036854775808, 0, -922337203685477.5808, 1e300, -0.25, 0, N'', '', '0001-01-01', '00:00', \
            '9999-12-31T23:59:59.999999', '0001-01-01T00:00:00+00:00', 'FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF', 0x);; \
            INSERT INTO things (id) VALUES (2)",
        columns: &[
            ("id", "int"),
            ("small", "smallint"),
            ("big", "bigint"),
            ("num", "decimal(38,10)"),
            ("cash", "money"),
            ("dbl", "float"),
            ("rl", "real"),
            ("ok", "bit"),
            ("txt", "nvarchar(max)"),
            ("vc", "varchar(5)"),
            ("d", "date"),
            ("tm", "time"),
            ("dt2", "datetime2"),
            ("dto", "datetimeoffset"),
            ("uid", "uniqueidentifier"),
            ("bin", "varbinary(max)"),
        ],
        declared: "id int PRIMARY KEY, small smallint, big bigint, num numeric(38,10), cash numeric(19,4), \
            dbl double precision, rl real, ok boolean, txt text, vc varchar(5), d date, tm time, dt2 timestamp, \
            dto timestamptz, uid uuid, bin bytea",
        created: [TDS_FULL, TDS_EMPTY, TDS_EDGE],
        stored: [TDS_FULL, TDS_EMPTY, TDS_EDGE],
    };
    every_mode(source, &to).await;
    done(&server, &to).await;
}

const TDS_FULL: &str = r#"(1,2,9223372036854775807,1234567890123456789012345678.0123456789,1.2345,0.1,0.5,t,"it's 日本",abc,2026-02-28,23:59:59.999999,"2026-01-02 03:04:05.123456","2026-01-01 21:34:05.5+00",00000000-0000-0000-0000-00000000000a,"\\x00ff10")"#;
const TDS_EMPTY: &str = "(2,,,,,,,,,,,,,,,)";
const TDS_EDGE: &str = r#"(3,-32768,-9223372036854775808,0.0000000000,-922337203685477.5808,1e+300,-0.25,f,"","",0001-01-01,00:00:00,"9999-12-31 23:59:59.999999","0001-01-01 00:00:00+00",ffffffff-ffff-ffff-ffff-ffffffffffff,"\\x")"#;

async fn mysql_wire(db: DatabaseType, prefix: &str, name: &str) {
    let Some((server, to)) = target(name).await else {
        return;
    };
    let database = format!("safe_data_changes_transfer_{name}_source");
    let mysql = profile(db, prefix, "mysql").unwrap();
    create(&mysql, &database).await;
    let source = Source {
        profile: profile(db, prefix, &database).unwrap(),
        server: Some((mysql, database)),
        schema: None,
        seed: "CREATE TABLE things (id int PRIMARY KEY, small smallint, big bigint, num decimal(38,10), dbl double, \
            rl float, ok tinyint(1), txt text CHARACTER SET utf8mb4, vc varchar(5), d date, tm time(6), dt datetime(6), \
            ts timestamp(6) NULL, bin blob, pick enum('a','it''s'));; \
            INSERT INTO things VALUES (1, 2, 9223372036854775807, 1234567890123456789012345678.0123456789, 0.1, 0.1, 1, \
            'it''s 日本', 'abc', '2026-02-28', '23:59:59.999999', '2026-01-02 03:04:05.123456', \
            '2026-01-02 03:04:05.5', X'00FF10', 'it''s'), \
            (3, -32768, -9223372036854775808, 0, 1e300, -0.25, 0, '', '', '1000-01-01', '00:00', \
            '9999-12-31 23:59:59.999999', NULL, '', 'a');; \
            INSERT INTO things (id) VALUES (2)",
        columns: &[
            ("id", "int"),
            ("small", "smallint"),
            ("big", "bigint"),
            ("num", "decimal(38,10)"),
            ("dbl", "double"),
            ("rl", "float"),
            ("ok", "tinyint(1)"),
            ("txt", "text"),
            ("vc", "varchar(5)"),
            ("d", "date"),
            ("tm", "time(6)"),
            ("dt", "datetime(6)"),
            ("ts", "timestamp(6)"),
            ("bin", "blob"),
            ("pick", "enum('a','it''s')"),
        ],
        declared: "id int PRIMARY KEY, small smallint, big bigint, num numeric(38,10), dbl double precision, rl real, \
            ok boolean, txt text, vc varchar(5), d date, tm time, dt timestamp, ts timestamp, bin bytea, pick text",
        // `tinyint(1)` can hold more than yes and no, so a new table gets a
        // number for it.
        created: [MYSQL_FULL, MYSQL_EMPTY, MYSQL_EDGE],
        stored: [MYSQL_BOOL_FULL, MYSQL_EMPTY, MYSQL_BOOL_EDGE],
    };
    every_mode(source, &to).await;
    done(&server, &to).await;
}

const MYSQL_FULL: &str = r#"(1,2,9223372036854775807,1234567890123456789012345678.0123456789,0.1,0.1,1,"it's 日本",abc,2026-02-28,23:59:59.999999,"2026-01-02 03:04:05.123456","2026-01-02 03:04:05.5","\\x00ff10",it's)"#;
const MYSQL_EMPTY: &str = "(2,,,,,,,,,,,,,,)";
const MYSQL_EDGE: &str = r#"(3,-32768,-9223372036854775808,0.0000000000,1e+300,-0.25,0,"","",1000-01-01,00:00:00,"9999-12-31 23:59:59.999999",,"\\x",a)"#;
const MYSQL_BOOL_FULL: &str = r#"(1,2,9223372036854775807,1234567890123456789012345678.0123456789,0.1,0.1,t,"it's 日本",abc,2026-02-28,23:59:59.999999,"2026-01-02 03:04:05.123456","2026-01-02 03:04:05.5","\\x00ff10",it's)"#;
const MYSQL_BOOL_EDGE: &str = r#"(3,-32768,-9223372036854775808,0.0000000000,1e+300,-0.25,f,"","",1000-01-01,00:00:00,"9999-12-31 23:59:59.999999",,"\\x",a)"#;

#[tokio::test]
#[ignore = "needs servers"]
async fn mysql_to_postgres() {
    mysql_wire(DatabaseType::MySql, "MYSQL", "mysql").await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn mariadb_to_postgres() {
    mysql_wire(DatabaseType::MariaDb, "MARIADB", "mariadb").await;
}

#[tokio::test]
#[ignore = "needs servers"]
async fn sqlite_to_postgres() {
    let Some((server, to)) = target("sqlite").await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let full = r#"(1,2,9223372036854775807,12.50,0.1,t,"it's 日本",abc,2026-02-28,03:04:05,"2026-01-02 03:04:05.123","\\x00ff10")"#;
    let edge = r#"(3,-32768,-9223372036854775808,-0.25,1e+300,f,"","",0001-01-01,00:00:00,"9999-12-31 23:59:59","\\x")"#;
    let source = Source {
        profile: sqlite(&dir.path().join("source.sqlite")),
        server: None,
        schema: None,
        seed: "CREATE TABLE things (id INTEGER PRIMARY KEY, small SMALLINT, big BIGINT, num DECIMAL(10,2), dbl DOUBLE, \
            ok BOOLEAN, txt TEXT, vc VARCHAR(5), d DATE, tm TIME, dt DATETIME, bin BLOB);; \
            INSERT INTO things VALUES (1, 2, 9223372036854775807, 12.5, 0.1, 1, 'it''s 日本', 'abc', '2026-02-28', \
            '03:04:05', '2026-01-02 03:04:05.123', X'00FF10'), \
            (3, -32768, -9223372036854775808, -0.25, 1e300, 0, '', '', '0001-01-01', '00:00', '9999-12-31T23:59:59', X'');; \
            INSERT INTO things (id) VALUES (2)",
        columns: &[
            ("id", "INTEGER"),
            ("small", "SMALLINT"),
            ("big", "BIGINT"),
            ("num", "DECIMAL(10,2)"),
            ("dbl", "DOUBLE"),
            ("ok", "BOOLEAN"),
            ("txt", "TEXT"),
            ("vc", "VARCHAR(5)"),
            ("d", "DATE"),
            ("tm", "TIME"),
            ("dt", "DATETIME"),
            ("bin", "BLOB"),
        ],
        declared: "id int PRIMARY KEY, small smallint, big bigint, num numeric(10,2), dbl double precision, ok boolean, \
            txt text, vc varchar(5), d date, tm time, dt timestamp, bin bytea",
        created: [full, "(2,,,,,,,,,,,)", edge],
        stored: [full, "(2,,,,,,,,,,,)", edge],
    };
    every_mode(source, &to).await;
    done(&server, &to).await;
}

/// SQLite holds any value in any column, so it can offer PostgreSQL each
/// value the column would change. The error names table and column, and the
/// good row before it does not stay.
#[tokio::test]
#[ignore = "needs servers"]
async fn a_value_the_column_would_change_stops_the_transfer() {
    let Some((server, to)) = target("refused").await else {
        return;
    };
    batch(&to, "CREATE TYPE mood AS ENUM ('sad')").await;
    let dir = tempfile::tempdir().unwrap();
    let mut wrong = Vec::new();
    for (i, (value, data_type)) in [
        ("40000", "smallint"),
        ("2147483648", "integer"),
        ("1.5", "integer"),
        ("'12x'", "bigint"),
        ("1.255", "numeric(10,2)"),
        ("9007199254740993", "double precision"),
        ("0.1234567890123", "real"),
        ("2", "boolean"),
        ("'abcdef'", "varchar(5)"),
        ("'a' || char(0) || 'b'", "text"),
        ("20260102", "date"),
        ("'03/04/2026'", "date"),
        ("'2026-02-30'", "date"),
        ("'2026-01-02 03:04:05'", "date"),
        ("'2026-01-02 03:04:05+02'", "timestamp"),
        ("'2026-01-02 03:04:05'", "timestamptz"),
        ("'25:00'", "time"),
        ("'not one'", "uuid"),
        ("'{'", "json"),
        ("'{'", "jsonb"),
        ("'happy'", "mood"),
        ("'1.2.3'", "inet"),
        ("'1,2'", "integer[]"),
        ("'a\\134b'", "bytea"),
        ("X'01'", "text"),
    ]
    .into_iter()
    .enumerate()
    {
        let from = sqlite(&dir.path().join(format!("{i}.sqlite")));
        let seed = format!(
            "CREATE TABLE things (id INTEGER PRIMARY KEY, v);; INSERT INTO things VALUES (1, NULL), (2, {value})"
        );
        batch(&from, &seed).await;
        let columns = format!(
            "DROP TABLE IF EXISTS things;; CREATE TABLE things (id int PRIMARY KEY, v {data_type})"
        );
        batch(&to, &columns).await;
        let things = table(None, "things", &[("id", "INTEGER"), ("v", "")]);
        let outcome = transfer(&from, &to, things, TransferMode::Append).await;
        let left = rows(&to, "SELECT things::text FROM things").await;
        let message = outcome.error.as_ref().map(ToString::to_string);
        println!("· {value} as {data_type}: {message:?}");
        if !left.is_empty() || !message.is_some_and(|m| m.starts_with("things, column v: ")) {
            wrong.push(format!(
                "{value} as {data_type}: {:?}, left {left:?}",
                outcome.error
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    done(&server, &to).await;
}

/// The other targets, once each: a whole number, a date and a decimal.
#[tokio::test]
#[ignore = "needs servers"]
async fn postgres_to_the_others() {
    let Some((server, from)) = target("others").await else {
        return;
    };
    let seed = "CREATE TABLE things (id int PRIMARY KEY, d date, num numeric(20,4));; \
        INSERT INTO things VALUES (1, '2026-02-28', 1234567890123456.0001), (2, NULL, NULL)";
    batch(&from, seed).await;
    let dir = tempfile::tempdir().unwrap();
    let database = "safe_data_changes_transfer_others";
    let mut wrong = Vec::new();
    for (db, prefix, admin) in [
        (DatabaseType::SqlServer, "MSSQL", "master"),
        (DatabaseType::MySql, "MYSQL", "mysql"),
        (DatabaseType::MariaDb, "MARIADB", "mysql"),
        (DatabaseType::Sqlite, "", ""),
    ] {
        let to = if db == DatabaseType::Sqlite {
            sqlite(&dir.path().join("target.sqlite"))
        } else {
            create(&profile(db, prefix, admin).unwrap(), database).await;
            profile(db, prefix, database).unwrap()
        };
        let columns = [("id", "integer"), ("d", "date"), ("num", "numeric(20,4)")];
        let things = table(Some("public"), "things", &columns);
        let outcome = transfer(&from, &to, things, TransferMode::CreateTable).await;
        let found = match &outcome.error {
            None => read_all(&to, "SELECT id, d, num FROM things ORDER BY id").await,
            Some(_) => Vec::new(),
        };
        println!("· {db:?}: {:?} {found:?}", outcome.error);
        let first = found.first().map(|row| row.join(" "));
        // SQLite holds about 15 digits of a number.
        let expected = match db {
            DatabaseType::Sqlite => "1 2026-02-28 1234567890123456",
            _ => "1 2026-02-28 1234567890123456.0001",
        };
        if found.len() != 2 || first.as_deref() != Some(expected) {
            wrong.push(format!("{db:?}: {:?} {found:?}", outcome.error));
        }
        if db != DatabaseType::Sqlite {
            drop_database(&profile(db, prefix, admin).unwrap(), database).await;
        }
    }
    done(&server, &from).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Dates with their times, moments with an offset in summer time, fractions of
/// a second, and a number without a precision, into new tables and into a
/// table whose `TIMESTAMP` reads the zone of the session.
#[tokio::test]
#[ignore = "needs servers"]
async fn dates_and_moments_from_postgres_keep_their_moment() {
    let Some((server, from)) = target("times").await else {
        return;
    };
    let seed = "CREATE TABLE things (id int PRIMARY KEY, ts timestamp, tz timestamptz, tm time, num numeric);; \
        INSERT INTO things VALUES \
        (1, '2026-07-02 03:04:05.123456', '2026-07-02 03:04:05.5+05:30', '23:59:59.123456', 12.3456789), \
        (2, '2026-01-02 00:00:00', '2026-01-01 23:30:00-01', '00:00:00', 1.5), \
        (3, NULL, NULL, NULL, NULL)";
    batch(&from, seed).await;
    let columns = [
        ("id", "integer"),
        ("ts", "timestamp without time zone"),
        ("tz", "timestamp with time zone"),
        ("tm", "time without time zone"),
        ("num", "numeric"),
    ];
    let things = || table(Some("public"), "things", &columns);
    let database = "safe_data_changes_transfer_times";
    let dir = tempfile::tempdir().unwrap();
    let mysql_read = "SELECT CONCAT_WS(' / ', id, CAST(ts AS CHAR), CAST(tz AS CHAR), CAST(tm AS CHAR)) \
        FROM things ORDER BY id";
    for (db, prefix, admin, read, first, second) in [
        (
            DatabaseType::SqlServer,
            "MSSQL",
            "master",
            "SELECT CONCAT(id, ' / ', CONVERT(varchar(40), ts, 121), ' / ', \
             CONVERT(varchar(40), SWITCHOFFSET(tz, 0), 121), ' / ', CONVERT(varchar(20), tm)) \
             FROM things ORDER BY id",
            "1 / 2026-07-02 03:04:05.1234560 / 2026-07-01 21:34:05.5000000 +00:00 / 23:59:59.1234560",
            "2 / 2026-01-02 00:00:00.0000000 / 2026-01-02 00:30:00.0000000 +00:00 / 00:00:00.0000000",
        ),
        (
            DatabaseType::MySql,
            "MYSQL",
            "mysql",
            mysql_read,
            "1 / 2026-07-02 03:04:05.123456 / 2026-07-01 21:34:05.500000 / 23:59:59.123456",
            "2 / 2026-01-02 00:00:00.000000 / 2026-01-02 00:30:00.000000 / 00:00:00.000000",
        ),
        (
            DatabaseType::MariaDb,
            "MARIADB",
            "mysql",
            mysql_read,
            "1 / 2026-07-02 03:04:05.123456 / 2026-07-01 21:34:05.500000 / 23:59:59.123456",
            "2 / 2026-01-02 00:00:00.000000 / 2026-01-02 00:30:00.000000 / 00:00:00.000000",
        ),
    ] {
        let admin = profile(db, prefix, admin).unwrap();
        create(&admin, database).await;
        let to = profile(db, prefix, database).unwrap();
        let outcome = transfer(&from, &to, things(), TransferMode::CreateTable).await;
        assert_eq!(outcome.error, None, "{db:?}");
        let found = read_all(&to, read).await.concat();
        println!("· {db:?}: {found:?}\n  {:?}", outcome.warnings);
        assert_eq!(found[..2], [first, second], "{db:?}");
        assert_eq!(found.len(), 3);
        let warned = |text: &str| outcome.warnings.iter().any(|w| w.contains(text));
        assert!(warned("num: numeric"), "{db:?}: the number is rounded");
        let utc = db != DatabaseType::SqlServer;
        assert_eq!(warned("stored in UTC"), utc, "{db:?}");

        if utc {
            // The zone of the session does not shift the moment.
            let mut away = to.clone();
            away.startup_sql = Some("SET SESSION time_zone = '+09:00'".into());
            let existing = "DROP TABLE things;; CREATE TABLE things (id int PRIMARY KEY, \
                ts datetime(6), tz timestamp(6) NULL, tm time(6), num decimal(30, 10))";
            batch(&to, existing).await;
            for mode in [TransferMode::Append, TransferMode::TruncateThenInsert] {
                let outcome = transfer(&from, &away, things(), mode).await;
                assert_eq!(outcome.error, None, "{db:?} {mode:?}");
                let read =
                    "SELECT CONCAT_WS(' ', id, UNIX_TIMESTAMP(tz), num) FROM things ORDER BY id";
                let found = read_all(&to, read).await.concat();
                println!("· {db:?} {mode:?} TIMESTAMP: {found:?}");
                assert_eq!(found[0], "1 1782941645.500000 12.3456789000");
                assert_eq!(found[1], "2 1767313800.000000 1.5000000000");
            }
        }
        drop_database(&admin, database).await;
    }
    let to = sqlite(&dir.path().join("times.sqlite"));
    let outcome = transfer(&from, &to, things(), TransferMode::CreateTable).await;
    assert_eq!(outcome.error, None);
    let found = read_all(&to, "SELECT ts, tz, num FROM things ORDER BY id").await;
    println!("· SQLite: {found:?}");
    assert!(found[0][0].starts_with("2026-07-02 03:04:05.123456"));
    done(&server, &from).await;
}

/// Every length, precision and sign a source can declare, into a new table on
/// every kind of target, compared by value. The types come from the catalogs.
#[tokio::test]
#[ignore = "needs servers"]
async fn full_types_keep_every_value() {
    use DatabaseType::{MariaDb, MySql, Postgres, SqlServer, Sqlite};
    if profile(MySql, "MYSQL", "mysql").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let admin = |db| match db {
        SqlServer => profile(db, "MSSQL", "master"),
        Postgres => profile(db, "PG", "postgres"),
        MariaDb => profile(db, "MARIADB", "mysql"),
        MySql => profile(db, "MYSQL", "mysql"),
        _ => None,
    };
    let open = async |db, name: &str| match admin(db) {
        Some(mut at) => {
            create(&at, name).await;
            at.database = Some(name.into());
            at
        }
        None => sqlite(&dir.path().join(format!("{name}.sqlite"))),
    };
    let mysql = (
        "CREATE TABLE things (id int PRIMARY KEY, big decimal(38,10), geo decimal(9,6), price decimal(10,2) unsigned, \
         name varchar(50), wide varchar(9000), code char(3), at datetime(3), day time(2), flag tinyint(1), \
         count int unsigned, huge bigint unsigned, small smallint unsigned, made year, pick enum('a','it''s'), \
         many set('x','y')) CHARACTER SET utf8mb4;; \
         INSERT INTO things VALUES (1, 1234567890123456789012345678.0123456789, -122.419416, 12345678.91, \
         REPEAT('é', 50), REPEAT('w', 9000), 'ab', '2026-07-02 03:04:05.123', '23:59:59.12', 5, 4294967295, \
         18446744073709551615, 65535, 2026, 'it''s', 'x,y'), \
         (2, -0.0000000001, 0.000001, 0, '', '', '', '2026-01-02 00:00:00', '00:00:00', -1, 0, 0, 0, 1901, 'a', '')",
        [
            "id", "big", "geo", "price", "name", "wide", "code", "at", "day", "flag", "count",
            "huge", "small", "made", "pick", "many",
        ]
        .as_slice(),
    );
    let sources = [
        (
            SqlServer,
            "CREATE TYPE PhoneNumber FROM varchar(20);; CREATE TYPE Rate FROM decimal(12,8);; \
             CREATE TABLE things (id int PRIMARY KEY, big decimal(38,10), geo numeric(9,6), name nvarchar(50), \
             wide varchar(8000), long nvarchar(4000), code nchar(3), at datetime2(3), day time(2), tiny tinyint, \
             phone PhoneNumber, rate Rate, cash money);; \
             INSERT INTO things VALUES (1, 1234567890123456789012345678.0123456789, -122.419416, \
             REPLICATE(N'é', 50), REPLICATE('w', 8000), REPLICATE(N'日', 4000), N'ab', '2026-07-02T03:04:05.123', \
             '23:59:59.12', 255, '+41 00', 1234.12345678, 922337203685477.5807), \
             (2, -0.0000000001, 0.000001, N'', '', N'', N'', '2026-01-02', '00:00', 0, '', 0, -0.0001)",
            [
                "id", "big", "geo", "name", "wide", "long", "code", "at", "day", "tiny", "phone",
                "rate", "cash",
            ]
            .as_slice(),
        ),
        (
            Postgres,
            "CREATE DOMAIN rate AS numeric(12,8);; CREATE DOMAIN fine_rate AS rate;; \
             CREATE TABLE things (id int PRIMARY KEY, big numeric(38,10), geo numeric(9,6), name varchar(50), \
             wide varchar, long varchar(9000), code char(3), at timestamp(3), day time(2), rate fine_rate, \
             list numeric(10,2)[], hundreds numeric(3,-2), tiny numeric(2,5));; \
             INSERT INTO things VALUES (1, 1234567890123456789012345678.0123456789, -122.419416, \
             repeat('é', 50), repeat('w', 9000), repeat('日', 9000), 'ab', '2026-07-02 03:04:05.123', '23:59:59.12', \
             1234.12345678, '{1.25,NULL}', 99900, 0.00099), \
             (2, -0.0000000001, 0.000001, '', '', '', '', '2026-01-02', '00:00', 0, '{}', 0, 0)",
            [
                "id", "big", "geo", "name", "wide", "long", "code", "at", "day", "rate", "list",
                "hundreds", "tiny",
            ]
            .as_slice(),
        ),
        (MySql, mysql.0, mysql.1),
        (MariaDb, mysql.0, mysql.1),
        (
            Sqlite,
            "CREATE TABLE things (id INTEGER PRIMARY KEY, geo DECIMAL(9,6), name VARCHAR(50), wide VARCHAR(9000), \
             code CHAR(3), bare CHAR, flag TINYINT(1));; \
             INSERT INTO things VALUES (1, -122.419416, printf('%.*c', 50, 'n'), printf('%.*c', 9000, 'w'), 'ab', \
             'longer than one', 5), (2, 0.000001, '', '', '', '', 0)",
            ["id", "geo", "name", "wide", "code", "bare", "flag"].as_slice(),
        ),
    ];
    // As each server prints it: `1.50` is `1.5`, `05.120` is `05.12`, and
    // `char(3)` pads with spaces.
    let plain = |cell: &str| {
        let cell = cell.trim_end();
        let number = cell.contains('.')
            && cell
                .chars()
                .all(|c| c.is_ascii_digit() || "-:. ".contains(c));
        let cell = match number {
            true => cell.trim_end_matches('0').trim_end_matches('.'),
            false => cell,
        };
        match cell {
            "-0" => "0".to_string(),
            cell => match cell.strip_prefix('.') {
                Some(rest) => format!("0.{rest}"),
                None => cell.to_string(),
            },
        }
    };
    let database = "safe_data_changes_transfer_full";
    let copy = "safe_data_changes_transfer_full2";
    let mut wrong = Vec::new();
    for (source, seed, names) in sources {
        let from = open(source, database).await;
        batch(&from, seed).await;
        let columns: Vec<_> = names.iter().map(|name| (*name, "")).collect();
        let schema = match source {
            SqlServer => Some("dbo"),
            Postgres => Some("public"),
            _ => None,
        };
        let read = |db: DatabaseType| {
            let column = |name: &&str| match (db, *name) {
                // The driver reads `money` as a float.
                (SqlServer, "cash") => "CAST(cash AS decimal(19, 4))".to_string(),
                _ => db.quote_identifier(name),
            };
            let quoted: Vec<_> = names.iter().map(column).collect();
            format!("SELECT {} FROM things ORDER BY 1", quoted.join(", "))
        };
        let before = read_all(&from, &read(source)).await;
        assert_eq!(before.len(), 2, "{source:?}");
        for target in [SqlServer, Postgres, MySql, MariaDb, Sqlite] {
            let to = open(
                target,
                &format!(
                    "{copy}{}",
                    if target == Sqlite {
                        format!("{source:?}")
                    } else {
                        String::new()
                    }
                ),
            )
            .await;
            let things = table(schema, "things", &columns);
            let outcome = transfer(&from, &to, things, TransferMode::CreateTable).await;
            if let Some(error) = &outcome.error {
                wrong.push(format!("{source:?} to {target:?}: {error}"));
                continue;
            }
            let after = read_all(&to, &read(target)).await;
            assert_eq!(after.len(), 2, "{source:?} to {target:?}");
            let made = Services::new();
            let made = made
                .metadata
                .list_full_columns(&to, to.database.as_deref().unwrap_or("main"));
            let made = made.await.unwrap();
            for (row, (old, new)) in before.iter().zip(&after).enumerate() {
                for (at, name) in names.iter().enumerate() {
                    // SQLite keeps about 15 digits of a number, and 18 of a
                    // whole one.
                    let digits = old[at].bytes().filter(u8::is_ascii_digit).count();
                    if target == Sqlite && digits > 15 && (digits > 18 || old[at].contains('.')) {
                        continue;
                    }
                    if plain(&old[at]) != plain(&new[at]) {
                        let cut = |text: &str| text.chars().take(60).collect::<String>();
                        wrong.push(format!(
                            "{source:?} to {target:?}, row {row}, {name}: {} -> {}",
                            cut(&old[at]),
                            cut(&new[at])
                        ));
                    }
                }
            }
            let types: Vec<_> = made
                .iter()
                .filter(|row| row.object == "things")
                .map(|row| format!("{} {}", row.column, row.type_name.as_deref().unwrap_or("?")))
                .collect();
            println!("· {source:?} to {target:?}: {}", types.join(", "));
        }
        for db in [SqlServer, Postgres, MySql, MariaDb] {
            let admin = admin(db).unwrap();
            drop_database(&admin, copy).await;
            if db == source {
                drop_database(&admin, database).await;
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A login that may read one table and nothing else still copies a column
/// whose alias type it cannot see.
#[tokio::test]
#[ignore = "needs servers"]
async fn a_limited_login_copies_a_column_of_an_alias_type() {
    use sqlly_intel::metadata::full_column_types_sql;
    let Some(admin) = profile(DatabaseType::SqlServer, "MSSQL", "master") else {
        return;
    };
    let database = "safe_data_changes_transfer_limited";
    let login = "safe_data_changes_limited";
    let drop_login = format!("IF SUSER_ID('{login}') IS NOT NULL DROP LOGIN {login}");
    create(&admin, database).await;
    batch(&admin, &drop_login).await;
    let mut limited = profile(DatabaseType::SqlServer, "MSSQL", database).unwrap();
    // Not the password of the containers: a failing statement is printed.
    let password = format!("Aa1-{:?}", sqlly_core::ConnectionId::new());
    let seed = format!(
        "CREATE LOGIN {login} WITH PASSWORD = '{password}', CHECK_POLICY = OFF;; \
         CREATE USER {login} FOR LOGIN {login};; \
         CREATE TYPE PhoneNumber FROM varchar(20);; CREATE TYPE Rate FROM decimal(12,8);; \
         CREATE TABLE things (id int PRIMARY KEY, phone PhoneNumber, rate Rate);; \
         INSERT INTO things VALUES (1, '+41 00', 1234.12345678);; GRANT SELECT ON things TO {login}"
    );
    batch(&limited, &seed).await;
    let mut limited_login = ConnectionProfile::sql_login(
        "limited",
        limited.server.clone(),
        login,
        SecretRef {
            provider: SecretProvider::InMemory,
            key: password,
        },
    );
    limited_login.port = limited.port;
    limited_login.database = Some(database.into());
    limited_login.database_type = DatabaseType::SqlServer;
    limited_login.trust_server_certificate = true;
    limited_login.encrypt = true;
    limited = limited_login;

    let sql = full_column_types_sql(DatabaseType::SqlServer).unwrap();
    let inner = sql.replace("LEFT JOIN sys.types", "JOIN sys.types");
    assert_ne!(sql, inner);
    println!("· inner join: {:?}", read_all(&limited, &inner).await);
    println!("· left join: {:?}", read_all(&limited, &sql).await);
    assert_eq!(read_all(&limited, &sql).await.len(), 3);

    let dir = tempfile::tempdir().unwrap();
    let to = sqlite(&dir.path().join("limited.sqlite"));
    let columns = [("id", ""), ("phone", ""), ("rate", "")];
    let things = table(Some("dbo"), "things", &columns);
    let outcome = transfer(&limited, &to, things, TransferMode::CreateTable).await;
    assert_eq!(outcome.error, None);
    let found = read_all(&to, "SELECT id, phone, rate FROM things").await;
    assert_eq!(found, [["1", "+41 00", "1234.12345678"]]);
    let short = Services::new();
    let short = short.metadata.list_all_columns(&limited, database).await;
    println!("· listing: {:?}", short.unwrap());
    drop_database(&admin, database).await;
    batch(&admin, &drop_login).await;
}

/// A `TIMESTAMP` that would read a plain time in the wrong zone is refused
/// before anything is written, and a `DATETIME` is not.
#[tokio::test]
#[ignore = "needs servers"]
async fn plain_times_next_to_moments_are_not_shifted() {
    let Some((server, from)) = target("mixed").await else {
        return;
    };
    let seed = "CREATE TABLE things (id int PRIMARY KEY, ts timestamp, tz timestamptz);; \
        INSERT INTO things VALUES (1, '2026-07-02 03:04:05', '2026-07-02 03:04:05+00')";
    batch(&from, seed).await;
    let database = "safe_data_changes_transfer_mixed";
    for (db, prefix) in [
        (DatabaseType::MySql, "MYSQL"),
        (DatabaseType::MariaDb, "MARIADB"),
    ] {
        let admin = profile(db, prefix, "mysql").unwrap();
        create(&admin, database).await;
        let mut to = profile(db, prefix, database).unwrap();
        to.startup_sql = Some("SET SESSION time_zone = '+09:00'".into());
        let made = "CREATE TABLE things (id int PRIMARY KEY, ts timestamp NULL, tz timestamp NULL);; \
            INSERT INTO things (id) VALUES (9)";
        batch(&to, made).await;
        let things = || {
            table(
                Some("public"),
                "things",
                &[("id", ""), ("ts", ""), ("tz", "")],
            )
        };
        for mode in [
            TransferMode::Append,
            TransferMode::TruncateThenInsert,
            TransferMode::UpsertOnPrimaryKey,
        ] {
            let outcome = transfer(&from, &to, things(), mode).await;
            println!("· {db:?} {mode:?}: {}", error(&outcome));
            assert!(error(&outcome).contains("column ts"));
            assert_eq!(read_all(&to, "SELECT id FROM things").await, [["9"]]);
        }
        batch(&to, "ALTER TABLE things MODIFY ts datetime NULL").await;
        let outcome = transfer(&from, &to, things(), TransferMode::Append).await;
        assert_eq!(outcome.error, None);
        let read =
            "SELECT CONCAT(CAST(ts AS CHAR), ' ', UNIX_TIMESTAMP(tz)) FROM things WHERE id = 1";
        assert_eq!(
            read_all(&to, read).await,
            [["2026-07-02 03:04:05 1782961445"]]
        );
        drop_database(&admin, database).await;
    }
    done(&server, &from).await;
}

/// `timestamp` and `datetime` between MySQL and MariaDB, and SQL Server's
/// `rowversion`, whose old name is `timestamp`.
#[tokio::test]
#[ignore = "needs servers"]
async fn mysql_and_sql_server_dates_keep_date_and_fraction() {
    use DatabaseType::{MariaDb, MySql, Postgres, SqlServer};
    if profile(MySql, "MYSQL", "mysql").is_none() {
        return;
    }
    let database = "safe_data_changes_transfer_dates";
    let copy = "safe_data_changes_transfer_dates2";
    let admin = |db| match db {
        SqlServer => profile(db, "MSSQL", "master").unwrap(),
        Postgres => profile(db, "PG", "postgres").unwrap(),
        MariaDb => profile(db, "MARIADB", "mysql").unwrap(),
        _ => profile(db, "MYSQL", "mysql").unwrap(),
    };
    let at = |db, name: &str| {
        let mut at = admin(db);
        at.database = Some(name.into());
        at
    };
    let columns = [
        ("id", "int"),
        ("ts", "timestamp(6)"),
        ("dt", "datetime(6)"),
        ("tm", "time(6)"),
        ("plain", "datetime"),
    ];
    for source in [MySql, MariaDb] {
        create(&admin(source), database).await;
        let from = at(source, database);
        let seed = "CREATE TABLE things (id int PRIMARY KEY, ts timestamp(6) NULL, dt datetime(6), \
            tm time(6), plain datetime);; INSERT INTO things VALUES \
            (1, '2026-07-02 03:04:05.123456', '2026-07-02 03:04:05.654321', '-12:30:00.5', '2026-07-02 03:04:05')";
        batch(&from, seed).await;
        for target in [MySql, MariaDb] {
            create(&admin(target), copy).await;
            let to = at(target, copy);
            let things = table(Some(database), "things", &columns);
            let outcome = transfer(&from, &to, things, TransferMode::CreateTable).await;
            assert_eq!(outcome.error, None, "{source:?} to {target:?}");
            let read = "SELECT CONCAT_WS(' / ', CAST(ts AS CHAR), CAST(dt AS CHAR), CAST(tm AS CHAR), \
                CAST(plain AS CHAR)) FROM things";
            let found = read_all(&to, read).await.concat();
            println!("· {source:?} to {target:?}: {found:?}");
            assert!(
                found[0].starts_with(
                    "2026-07-02 03:04:05.123456 / 2026-07-02 03:04:05.654321 / -12:30:00.5"
                ),
                "{found:?}"
            );
            assert!(found[0].contains("/ 2026-07-02 03:04:05"));
            drop_database(&admin(target), copy).await;
        }
        drop_database(&admin(source), database).await;
    }

    create(&admin(SqlServer), database).await;
    let from = at(SqlServer, database);
    let seed = "CREATE TABLE things (id int PRIMARY KEY, dt datetime2(7), o datetimeoffset(7), rv rowversion);; \
        INSERT INTO things (id, dt, o) VALUES (1, '2026-07-02 03:04:05.1234567', '2026-07-02 03:04:05.5 +05:30')";
    batch(&from, seed).await;
    let columns = [
        ("id", "int"),
        ("dt", "datetime2(7)"),
        ("o", "datetimeoffset(7)"),
        ("rv", "timestamp"),
    ];
    for (target, read, expected) in [
        (
            SqlServer,
            "SELECT CONCAT(CONVERT(varchar(40), dt, 121), ' / ', CONVERT(varchar(40), o, 121), ' / ', DATALENGTH(rv)) FROM things",
            "2026-07-02 03:04:05.1234567 / 2026-07-02 03:04:05.5000000 +05:30 / 8",
        ),
        (
            Postgres,
            "SELECT concat(dt, ' / ', o AT TIME ZONE 'UTC', ' / ', length(rv)) FROM things",
            "2026-07-02 03:04:05.123457 / 2026-07-01 21:34:05.5 / 8",
        ),
        (
            MySql,
            "SELECT CONCAT(CAST(dt AS CHAR), ' / ', CAST(o AS CHAR), ' / ', LENGTH(rv)) FROM things",
            "2026-07-02 03:04:05.123457 / 2026-07-01 21:34:05.500000 / 8",
        ),
    ] {
        create(&admin(target), copy).await;
        let to = at(target, copy);
        let things = table(Some("dbo"), "things", &columns);
        let outcome = transfer(&from, &to, things, TransferMode::CreateTable).await;
        assert_eq!(outcome.error, None, "SQL Server to {target:?}");
        let found = read_all(&to, read).await.concat();
        println!(
            "· SqlServer to {target:?}: {found:?}\n  {:?}",
            outcome.warnings
        );
        assert_eq!(found[0], expected, "{target:?}");
        let rounded = outcome
            .warnings
            .iter()
            .any(|w| w.contains("rounded to microseconds"));
        assert_eq!(rounded, target != SqlServer, "{target:?}");
        drop_database(&admin(target), copy).await;
    }
    drop_database(&admin(SqlServer), database).await;
}

async fn read_all(profile: &ConnectionProfile, sql: &str) -> Vec<Vec<String>> {
    use sqlly_services::QueryEvent;
    let services = Services::new();
    let handle = services
        .queries
        .execute_full_values(profile, None, sql, 256);
    let mut events = handle.await.unwrap().events;
    let mut all = Vec::new();
    while let Some(event) = events.recv().await {
        if let QueryEvent::Rows { rows, .. } = event {
            all.extend(rows.iter().map(|row| {
                let text = |cell: &CellValue| match cell {
                    CellValue::String(s) => s.clone(),
                    CellValue::I64(n) => n.to_string(),
                    CellValue::F64(f) => f.to_string(),
                    other => format!("{other:?}"),
                };
                row.iter().map(text).collect()
            }));
        }
    }
    all
}
