//! Where a transfer reads and writes, as the servers themselves say it, so
//! that no table is ever emptied or filled from itself.

use std::collections::HashMap;

use sqlly_core::{CellValue, ConnectionProfile, DisplayMessage, StudioResult};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

use super::plan::{
    TransferMode, TransferPlan, TransferTable, apply_casing, qualified_target, target_schema,
};
use super::run::table_label;
use super::sink::TransferSink;
use crate::query::QueryEvent;
use crate::services::Services;

/// One session's server and default schema.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    /// Differs between servers and between databases that hold their own
    /// schemas; empty for a database in memory, which no other session sees.
    server: String,
    /// Equal on two servers that may still share their data.
    cluster: String,
    schema: String,
    exact_names: bool,
}

/// `server`, `cluster`, default schema, and 1 where names differ by case.
/// `None` where a server cannot be told from another one with the same data.
fn place_sql(db: DatabaseType) -> Option<&'static str> {
    use DatabaseType::*;
    if matches!(
        db,
        TiDb | PlanetScale
            | AmazonAurora
            | AmazonAuroraPostgres
            | CockroachDb
            | YugabyteDb
            | Redshift
    ) {
        return None;
    }
    Some(match db.connection_kind() {
        // MariaDB skips the part in the comment and has no server_uuid.
        ConnectionKind::MySqlWire => {
            "SELECT CONCAT_WS('|', @@hostname, @@port, @@datadir /*!50700 , @@server_uuid */), '', \
             DATABASE(), @@lower_case_table_names = 0"
        }
        // A standby has the rows of its primary.
        ConnectionKind::PostgresWire => {
            "SELECT CASE WHEN pg_is_in_recovery() THEN NULL ELSE \
             (extract(epoch FROM pg_postmaster_start_time()) * 1000000)::bigint::text || '|' || \
             (SELECT oid::text FROM pg_database WHERE datname = current_database()) END, \
             '', current_schema()::text, 1"
        }
        ConnectionKind::Tds => {
            "SELECT CONCAT(@@SERVERNAME, '|', (SELECT CONVERT(varchar(30), create_date, 126) \
             FROM sys.databases WHERE name = 'tempdb'), '|', DB_ID()), '', SCHEMA_NAME(), \
             CASE WHEN CONVERT(varchar(128), DATABASEPROPERTYEX(DB_NAME(), 'Collation')) LIKE '%[_]CS%' \
             OR CONVERT(varchar(128), DATABASEPROPERTYEX(DB_NAME(), 'Collation')) LIKE '%[_]BIN%' \
             THEN 1 ELSE 0 END"
        }
        ConnectionKind::SqliteFile => {
            "SELECT file, '', 'main', 0 FROM pragma_database_list WHERE name = 'main'"
        }
        ConnectionKind::DuckDbFile => {
            "SELECT COALESCE((SELECT path FROM duckdb_databases() \
             WHERE database_name = current_database()), ''), '', current_schema(), 0"
        }
        // Every replica has a UUID of its own.
        ConnectionKind::ClickHouseHttp => {
            "SELECT toString(serverUUID()), if((SELECT count() FROM system.tables \
             WHERE engine LIKE 'Replicated%' OR engine LIKE 'Shared%') > 0, 'replicated', ''), \
             currentDatabase(), 1"
        }
        // The names alone are the same on every default installation.
        ConnectionKind::OracleNet => {
            "SELECT SYS_CONTEXT('USERENV', 'SERVER_HOST') || '|' || SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') \
             || '|' || SYS_CONTEXT('USERENV', 'CON_NAME'), \
             SYS_CONTEXT('USERENV', 'DB_NAME') || '|' || SYS_CONTEXT('USERENV', 'CON_NAME'), \
             SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA'), 1 FROM DUAL"
        }
        _ => return None,
    })
}

fn text(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Null => None,
        CellValue::String(s) => Some(s.clone()),
        CellValue::Bool(b) => Some(i32::from(*b).to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::Bytes(b) => String::from_utf8(b.clone()).ok(),
    }
}

/// The file itself, by whatever path or link it was opened.
fn file_identity(path: &str) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let file = std::fs::metadata(path).ok()?;
        Some(format!("{}:{}", file.dev(), file.ino()))
    }
    #[cfg(not(unix))]
    {
        let path = std::fs::canonicalize(path).ok()?;
        Some(path.to_string_lossy().to_lowercase())
    }
}

fn place(db: DatabaseType, row: &[CellValue]) -> Option<Place> {
    let [server, cluster, schema, exact] = row else {
        return None;
    };
    let mut server = text(server)?;
    let file = matches!(
        db.connection_kind(),
        ConnectionKind::SqliteFile | ConnectionKind::DuckDbFile
    );
    if server.is_empty() && db == DatabaseType::DuckDb {
        // This process has one database in memory for all its sessions.
        server = ":memory:".into();
    } else if file && !server.is_empty() {
        server = file_identity(&server)?;
    }
    Some(Place {
        server,
        cluster: text(cluster).unwrap_or_default(),
        schema: text(schema).unwrap_or_default(),
        exact_names: text(exact).is_none_or(|exact| exact != "0"),
    })
}

/// Whether another server has the rows of this MySQL or MariaDB server, or
/// this one has another's. Also when the server does not say.
const SHARES_ROWS: &str = "SHOW GLOBAL VARIABLES WHERE Variable_name IN \
    ('read_only', 'innodb_read_only', 'wsrep_on', 'group_replication_group_name')";

fn shares_rows(variables: Option<&[Vec<CellValue>]>) -> bool {
    let Some(rows) = variables.filter(|rows| !rows.is_empty()) else {
        return true;
    };
    let mut values = rows.iter().map(|row| row.get(1).and_then(text));
    values.any(|value| !matches!(value.as_deref(), Some("OFF" | "0" | "")))
}

async fn source_place(source: &Services, profile: &ConnectionProfile) -> Option<Place> {
    let sql = place_sql(profile.database_type)?;
    let rows = source_rows(source, profile, sql).await?;
    let mut found = place(profile.database_type, rows.first()?)?;
    if profile.database_type.connection_kind() == ConnectionKind::MySqlWire {
        let variables = source_rows(source, profile, SHARES_ROWS).await;
        if shares_rows(variables.as_deref()) {
            found.cluster = REPLICATED.into();
        }
    }
    Some(found)
}

const REPLICATED: &str = "replicated";

async fn source_rows(
    source: &Services,
    profile: &ConnectionProfile,
    sql: &str,
) -> Option<Vec<Vec<CellValue>>> {
    let started = source.queries.execute_full_values(profile, None, sql, 16);
    let mut events = started.await.ok()?.events;
    let mut found = Vec::new();
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::Rows { rows, .. } => found.extend(rows),
            QueryEvent::Error { .. } | QueryEvent::Cancelled => return None,
            _ => {}
        }
    }
    Some(found)
}

#[derive(Debug, PartialEq, Eq)]
enum Same {
    Yes,
    No,
    /// Another server that may keep its rows in step with this one. Rows
    /// deleted and copied in one transaction arrive there together.
    Copy,
    Unknown,
}

fn same_table(
    plan: &TransferPlan,
    from: &TransferTable,
    to: &TransferTable,
    source: Option<&Place>,
    target: Option<&Place>,
) -> Same {
    if plan.source.connection_kind() != plan.target.connection_kind() {
        return Same::No;
    }
    let exact = source
        .zip(target)
        .is_some_and(|(s, t)| s.exact_names && t.exact_names);
    let equal = |a: &str, b: &str| match exact {
        true => a == b,
        false => a.to_lowercase() == b.to_lowercase(),
    };
    if !equal(&from.name, &apply_casing(&to.name, plan.casing)) {
        return Same::No;
    }
    let one_schema = matches!(
        plan.target.connection_kind(),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp
    );
    if !one_schema {
        let from = from.schema.as_deref().filter(|s| !s.trim().is_empty());
        let from = from.or(source.map(|place| place.schema.as_str()));
        let to = target_schema(plan, to);
        let to = to.as_deref().or(target.map(|place| place.schema.as_str()));
        if from.zip(to).is_some_and(|(from, to)| !equal(from, to)) {
            return Same::No;
        }
    }
    match (source, target) {
        (Some(s), Some(t)) if s.server.is_empty() || t.server.is_empty() => Same::No,
        (Some(s), Some(t)) if s.server == t.server => Same::Yes,
        (Some(s), Some(t)) if s.cluster.is_empty() || s.cluster != t.cluster => Same::No,
        (Some(_), Some(_)) if plan.target.connection_kind() == ConnectionKind::MySqlWire => {
            Same::Copy
        }
        _ => Same::Unknown,
    }
}

/// Emptying this table could delete the rows of the source.
pub(super) fn maybe_same_table(table: &TransferTable) -> DisplayMessage {
    let table = table_label(table);
    DisplayMessage::new(
        "services.transfer.errors.maybe_same_table",
        format!(
            "SQLly cannot tell whether {table} on the target is the same table as the source, and emptying it could delete the source's rows. Nothing was changed. Make sure that the target is neither the source nor a copy that is kept in step with it. Then empty the target table yourself and use the append mode."
        ),
    )
    .with_arg("table_name", table)
}

/// Two source tables that end in one target table, by the names given.
fn colliding(plan: &TransferPlan, exact: bool) -> Option<(&TransferTable, &TransferTable)> {
    let mut seen: HashMap<String, &TransferTable> = HashMap::new();
    for table in &plan.tables {
        let mut target = qualified_target(plan, table);
        if !exact {
            target = target.to_lowercase();
        }
        if let Some(first) = seen.insert(target, table) {
            return Some((first, table));
        }
    }
    None
}

/// Refuse a transfer that would write into a table it reads, or empty a table
/// it has just filled. Runs before the first statement that writes. Returns
/// the tables that may be emptied in the transaction of the copy only.
pub(super) async fn refuse_own_source<'a>(
    source: &Services,
    source_profile: &ConnectionProfile,
    sink: &mut dyn TransferSink,
    plan: &'a TransferPlan,
) -> Result<Vec<&'a TransferTable>, DisplayMessage> {
    let replaces = matches!(
        plan.mode,
        TransferMode::TruncateThenInsert | TransferMode::CreateTable
    );
    let collides = replaces && colliding(plan, false).is_some();
    // Without a pair of equal names there is nothing to ask the servers.
    let possible = plan.tables.iter().any(|to| {
        let mut sources = plan.tables.iter();
        sources.any(|from| same_table(plan, from, to, None, None) != Same::No)
    });
    if !possible && !collides {
        return Ok(Vec::new());
    }
    let here = match possible {
        true => source_place(source, source_profile).await,
        false => None,
    };
    let there = match place_sql(plan.target) {
        Some(sql) => sink.query(sql).await.ok(),
        None => None,
    };
    let mut there = there.and_then(|rows| rows.first().and_then(|row| place(plan.target, row)));
    if plan.target.connection_kind() == ConnectionKind::MySqlWire
        && let Some(there) = &mut there
    {
        // What the source says about itself decides.
        there.cluster = REPLICATED.into();
    }
    let exact = there.as_ref().is_some_and(|there| there.exact_names);
    if let Some((first, second)) = colliding(plan, exact).filter(|_| replaces) {
        let (first, second) = (table_label(first), table_label(second));
        return Err(DisplayMessage::new(
            "services.transfer.errors.same_target",
            format!(
                "{first} and {second} would both go into the same target table, and the second would replace the first. Nothing was changed. Transfer them one at a time, into different schemas."
            ),
        )
        .with_arg("first_table", first)
        .with_arg("second_table", second));
    }
    let mut in_step = Vec::new();
    for to in &plan.tables {
        for from in &plan.tables {
            let table = table_label(from);
            let reason = match same_table(plan, from, to, here.as_ref(), there.as_ref()) {
                Same::Yes => DisplayMessage::new(
                    "services.transfer.errors.same_table",
                    format!(
                        "{table} is both the source and the target. Nothing was changed. Choose another target database or schema."
                    ),
                )
                .with_arg("table_name", table),
                Same::Unknown if plan.mode == TransferMode::TruncateThenInsert => {
                    maybe_same_table(from)
                }
                Same::Copy => {
                    in_step.push(to);
                    continue;
                }
                Same::No | Same::Unknown => continue,
            };
            return Err(reason);
        }
    }
    Ok(in_step)
}

/// How a MySQL or MariaDB table is emptied.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Emptying {
    /// In the transaction of the copy, so that a failure brings the rows back.
    Delete,
    /// Commits at once. The server refuses it for a table that a foreign key
    /// of another table points to, also when the login cannot see that table.
    Truncate,
    /// Deleting would change this other table.
    Changes(String),
}

/// The engine by its own version text: CockroachDB, YugabyteDB and Redshift can
/// be saved as PostgreSQL connections too. What it doesn't say stays as saved.
pub(super) async fn real_engine(sink: &mut dyn TransferSink, plan: &TransferPlan) -> DatabaseType {
    let creates = plan.mode == TransferMode::CreateTable;
    let matters = creates || plan.mode == TransferMode::TruncateThenInsert;
    if !matters || plan.target.connection_kind() != ConnectionKind::PostgresWire {
        return plan.target;
    }
    let rows = sink.query("SELECT version()").await.unwrap_or_default();
    let version = rows.first().and_then(|row| row.first()).and_then(text);
    let version = version.unwrap_or_default();
    if version.starts_with("CockroachDB") {
        DatabaseType::CockroachDb
    } else if version.contains("-YB-") {
        DatabaseType::YugabyteDb
    } else if version.contains("Redshift") {
        DatabaseType::Redshift
    } else {
        plan.target
    }
}

/// 1 when the storage engine of a MySQL table keeps transactions.
fn has_transactions(schema: &str, table: &str) -> String {
    format!(
        "(SELECT COUNT(*) FROM information_schema.TABLES t JOIN information_schema.ENGINES e \
         ON e.ENGINE = t.ENGINE WHERE t.TABLE_SCHEMA = {schema} AND t.TABLE_NAME = {table} \
         AND e.TRANSACTIONS = 'YES')"
    )
}

/// Whether a rollback surely takes rows out of this MySQL table again. Not
/// for a view, or for a table that the server doesn't show.
pub(super) async fn takes_rows_back(
    sink: &mut dyn TransferSink,
    schema: Option<&str>,
    table: &str,
) -> bool {
    let literal = |text: &str| DatabaseType::MySql.string_literal(text);
    let schema = schema.map_or("DATABASE()".to_string(), literal);
    let sql = format!("SELECT {}", has_transactions(&schema, &literal(table)));
    let rows = sink.query(&sql).await.unwrap_or_default();
    let found = rows.first().and_then(|row| row.first()).and_then(text);
    found.as_deref() == Some("1")
}

/// `DELETE` follows foreign keys and fires triggers, which `TRUNCATE` does
/// not. It is only used where the login sees that there are none. A key to the
/// table itself would refuse the `DELETE`, depending on the order of the rows.
pub(super) async fn emptying(
    sink: &mut dyn TransferSink,
    schema: Option<&str>,
    table: &str,
) -> StudioResult<Emptying> {
    let literal = |text: &str| DatabaseType::MySql.string_literal(text);
    let schema = schema.map_or("DATABASE()".to_string(), literal);
    let table = literal(table);
    let children = sink
        .query(&format!(
            "SELECT CONCAT(CONSTRAINT_SCHEMA, '.', TABLE_NAME) FROM information_schema.REFERENTIAL_CONSTRAINTS \
             WHERE UNIQUE_CONSTRAINT_SCHEMA = {schema} AND REFERENCED_TABLE_NAME = {table} \
             AND DELETE_RULE IN ('CASCADE', 'SET NULL', 'SET DEFAULT') \
             AND NOT (CONSTRAINT_SCHEMA = {schema} AND TABLE_NAME = {table}) LIMIT 1"
        ))
        .await?;
    if let Some(child) = children.first().and_then(|row| row.first()).and_then(text) {
        return Ok(Emptying::Changes(child));
    }
    let transactions = has_transactions(&schema, &table);
    let safe = sink
        .query(&format!(
            "SELECT {transactions} = 1 \
             AND NOT EXISTS (SELECT 1 FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = {schema} \
             AND EVENT_OBJECT_TABLE = {table} AND EVENT_MANIPULATION = 'DELETE') \
             AND NOT EXISTS (SELECT 1 FROM information_schema.REFERENTIAL_CONSTRAINTS \
             WHERE CONSTRAINT_SCHEMA = {schema} AND TABLE_NAME = {table} \
             AND UNIQUE_CONSTRAINT_SCHEMA = {schema} AND REFERENCED_TABLE_NAME = {table} \
             AND DELETE_RULE IN ('RESTRICT', 'NO ACTION')) \
             AND (SELECT COUNT(DISTINCT PRIVILEGE_TYPE) FROM information_schema.USER_PRIVILEGES \
             WHERE PRIVILEGE_TYPE IN ('SELECT', 'TRIGGER') AND GRANTEE = \
             CONCAT(QUOTE(SUBSTRING_INDEX(CURRENT_USER(), '@', CHAR_LENGTH(CURRENT_USER()) \
             - CHAR_LENGTH(REPLACE(CURRENT_USER(), '@', '')))), '@', \
             QUOTE(SUBSTRING_INDEX(CURRENT_USER(), '@', -1)))) = 2"
        ))
        .await?;
    // Global rights with exceptions can hide a table again.
    let exceptions = sink.query("SHOW VARIABLES LIKE 'partial_revokes'").await?;
    let exceptions = exceptions.first().and_then(|row| row.get(1)).and_then(text);
    let safe = safe.first().and_then(|row| row.first()).and_then(text);
    Ok(
        match safe.as_deref() == Some("1") && exceptions.as_deref() != Some("ON") {
            true => Emptying::Delete,
            false => Emptying::Truncate,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::plan::NameCasing;

    fn plan(db: DatabaseType, target_schema: Option<&str>, casing: NameCasing) -> TransferPlan {
        TransferPlan {
            source: db,
            target: db,
            target_schema: target_schema.map(Into::into),
            mode: TransferMode::TruncateThenInsert,
            casing,
            tables: vec![TransferTable {
                schema: Some("a".into()),
                name: "Kept".into(),
                columns: Vec::new(),
                depends_on: Vec::new(),
            }],
        }
    }

    fn at(server: &str, schema: &str) -> Place {
        Place {
            server: server.into(),
            cluster: String::new(),
            schema: schema.into(),
            exact_names: true,
        }
    }

    fn same(plan: &TransferPlan, source: Option<&Place>, target: Option<&Place>) -> Same {
        same_table(plan, &plan.tables[0], &plan.tables[0], source, target)
    }

    #[test]
    fn a_table_is_the_same_only_in_one_server_database_and_schema() {
        use DatabaseType::{MySql, Postgres};
        let blank = plan(MySql, None, NameCasing::AsIs);
        let (a, b) = (at("one", "a"), at("one", "b"));
        assert_eq!(same(&blank, Some(&a), Some(&b)), Same::No, "a to b");
        assert_eq!(same(&blank, Some(&a), Some(&a)), Same::Yes, "a to a");
        assert_eq!(same(&blank, Some(&a), Some(&at("two", "a"))), Same::No);
        let typed = plan(MySql, Some("a"), NameCasing::AsIs);
        assert_eq!(same(&typed, Some(&a), Some(&b)), Same::Yes, "typed a");
        let blank = plan(Postgres, None, NameCasing::AsIs);
        let public = at("one", "public");
        assert_eq!(same(&blank, Some(&public), Some(&public)), Same::Yes);
        let lower = plan(Postgres, None, NameCasing::Lower);
        assert_eq!(same(&lower, Some(&public), Some(&public)), Same::No);
        let folding = Place {
            exact_names: false,
            ..public
        };
        assert_eq!(same(&lower, Some(&folding), Some(&folding)), Same::Yes);
    }

    /// An empty schema gives the source's own table in the same database, on
    /// every engine.
    #[test]
    fn an_empty_schema_in_the_same_database_is_the_source() {
        use DatabaseType::*;
        for db in [
            SqlServer, Postgres, Oracle, DuckDb, Sqlite, MySql, MariaDb, ClickHouse,
        ] {
            let here = at("one", "a");
            let blank = plan(db, None, NameCasing::AsIs);
            assert_eq!(same(&blank, Some(&here), Some(&here)), Same::Yes, "{db:?}");
            let there = at("two", "a");
            assert_eq!(same(&blank, Some(&here), Some(&there)), Same::No, "{db:?}");
        }
        for db in [SqlServer, Postgres, Oracle, DuckDb] {
            let here = at("one", "a");
            let other = plan(db, Some("b"), NameCasing::AsIs);
            assert_eq!(same(&other, Some(&here), Some(&here)), Same::No, "{db:?}");
        }
    }

    #[test]
    fn a_replica_is_emptied_only_together_with_the_copy() {
        let replica = |server: &str| Place {
            cluster: REPLICATED.into(),
            ..at(server, "a")
        };
        let (here, there) = (replica("one"), replica("two"));
        for (db, expected) in [
            (DatabaseType::MySql, Same::Copy),
            (DatabaseType::MariaDb, Same::Copy),
            (DatabaseType::ClickHouse, Same::Unknown),
            (DatabaseType::Oracle, Same::Unknown),
        ] {
            let blank = plan(db, Some("a"), NameCasing::AsIs);
            assert_eq!(same(&blank, Some(&here), Some(&there)), expected, "{db:?}");
            assert_eq!(
                same(&blank, Some(&at("one", "a")), Some(&there)),
                Same::No,
                "{db:?}"
            );
        }
        let said = |rows: &[(&str, &str)]| -> Vec<Vec<CellValue>> {
            let cell = |text: &str| CellValue::String(text.into());
            rows.iter()
                .map(|(name, value)| vec![cell(name), cell(value)])
                .collect()
        };
        assert!(!shares_rows(Some(&said(&[
            ("read_only", "OFF"),
            ("wsrep_on", "OFF")
        ]))));
        assert!(shares_rows(Some(&said(&[("read_only", "ON")]))));
        assert!(shares_rows(Some(&said(&[
            ("read_only", "OFF"),
            ("wsrep_on", "ON")
        ]))));
        let group = ("group_replication_group_name", "aaaa");
        assert!(shares_rows(Some(&said(&[("read_only", "OFF"), group]))));
        assert!(shares_rows(Some(&[])) && shares_rows(None));
    }

    #[test]
    fn two_sources_of_one_target_are_found() {
        let mut two = plan(DatabaseType::MySql, Some("t"), NameCasing::AsIs);
        assert!(colliding(&two, false).is_none());
        let mut other = two.tables[0].clone();
        other.schema = Some("b".into());
        two.tables.push(other);
        assert!(colliding(&two, true).is_some());
        two.tables[1].name = "KEPT".into();
        assert!(colliding(&two, true).is_none());
        assert!(colliding(&two, false).is_some());
        two.casing = NameCasing::Lower;
        assert!(colliding(&two, true).is_some());
    }

    #[test]
    fn a_file_is_one_file_by_every_path() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shop.db");
        std::fs::write(&file, "x").unwrap();
        let identity = |path: &std::path::Path| file_identity(&path.to_string_lossy());
        let around = dir.path().join(".").join("shop.db");
        assert_eq!(identity(&around), identity(&file));
        #[cfg(unix)]
        {
            let link = dir.path().join("link.db");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(identity(&link), identity(&file));
            let hard = dir.path().join("hard.db");
            std::fs::hard_link(&file, &hard).unwrap();
            assert_eq!(identity(&hard), identity(&file));
        }
        let copy = dir.path().join("copy.db");
        std::fs::copy(&file, &copy).unwrap();
        assert_ne!(identity(&copy), identity(&file));
    }

    #[test]
    fn a_server_that_says_nothing_is_in_doubt() {
        let blank = plan(DatabaseType::TiDb, None, NameCasing::AsIs);
        assert_eq!(same(&blank, None, None), Same::Unknown);
        let other = plan(DatabaseType::TiDb, Some("b"), NameCasing::AsIs);
        assert_eq!(same(&other, None, None), Same::No);
        let oracle = plan(DatabaseType::Oracle, None, NameCasing::AsIs);
        let host = |host: &str| Place {
            cluster: "FREE".into(),
            ..at(host, "a")
        };
        let same = same(&oracle, Some(&host("x")), Some(&host("y")));
        assert_eq!(same, Same::Unknown);
    }

    #[test]
    fn a_database_in_memory_is_nobody_elses() {
        let files = plan(DatabaseType::Sqlite, None, NameCasing::AsIs);
        let memory = at("", "main");
        assert_eq!(same(&files, Some(&memory), Some(&memory)), Same::No);
        // DuckDB shares it between the sessions of this process.
        let row = ["", "", "main", "0"].map(|text| CellValue::String(text.into()));
        let memory = place(DatabaseType::DuckDb, &row).unwrap();
        let duck = plan(DatabaseType::DuckDb, None, NameCasing::AsIs);
        let main = Place {
            schema: "a".into(),
            ..memory
        };
        assert_eq!(same(&duck, Some(&main), Some(&main)), Same::Yes);
        assert_eq!(place(DatabaseType::Sqlite, &row).unwrap().server, "");
    }
}
