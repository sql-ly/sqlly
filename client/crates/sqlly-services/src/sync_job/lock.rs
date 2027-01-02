//! Holding off everyone else who writes to the target, from before its rows
//! are read until the run's transaction ends.
//!
//! The rows are read on one connection and written on another, so the lock
//! has to let readers through. `plans/killer/streams/sync/inventory.md` names
//! the vendor's page for each statement.

use sqlly_core::{DatabaseType, DisplayMessage};

use super::plan::Commit;
use super::say;
use crate::datacompare::proof::types::Dialect;

/// How long one statement waits for someone else's lock. SQLite waits as long
/// as its connection does, which is less.
pub const WAIT_SECONDS: u32 = 30;

pub const TABLES_LOCKED: &str = "services.sync.tables_locked";
pub const FILE_LOCKED: &str = "services.sync.file_locked";

/// Said by every plan that asks for the lock.
pub fn others_wait(dialect: Dialect) -> DisplayMessage {
    if dialect == Dialect::Sqlite {
        return say(
            FILE_LOCKED,
            "The target file is locked for the whole run. Everybody else who writes to it waits until the run ends, or gets an error.",
            &[],
        );
    }
    say(
        TABLES_LOCKED,
        "The target tables are locked for the whole run. Everybody else who writes to them waits until the run ends.",
        &[],
    )
}

/// Why the engine or the way of saving rules the lock out.
pub fn unfit(db: DatabaseType, commit: Commit) -> Option<DisplayMessage> {
    use DatabaseType as D;
    // Named one by one: engines that only speak the same protocol lock in
    // other ways, or accept the statement and lock nothing.
    let known = matches!(
        db,
        D::SqlServer
            | D::AzureSqlDatabase
            | D::Postgres
            | D::AmazonAuroraPostgres
            | D::AmazonRdsPostgres
            | D::AzurePostgresFlexible
            | D::CloudSqlPostgres
            | D::Neon
            | D::Supabase
            | D::MySql
            | D::MariaDb
            | D::AmazonRds
            | D::AzureMySqlFlexible
            | D::CloudSqlMySql
            | D::Oracle
            | D::Sqlite
    );
    if !known {
        return Some(no_way_on(db.display_name()));
    }
    (commit == Commit::PerTable).then(|| {
        say(
            "services.sync.lock_per_table",
            "The target cannot be locked while each table is saved on its own: the lock would end with the first table.",
            &[],
        )
    })
}

/// `engine` is its name, or what the server says of itself.
pub(super) fn no_way_on(engine: &str) -> DisplayMessage {
    say(
        "services.sync.lock_engine",
        "The target cannot be locked: SQLly has no safe way to do it on {engine_name}.",
        &[("engine_name", engine)],
    )
}

/// The server behind a connection may be another than its type says.
pub(super) fn other_server(version: &str) -> bool {
    let version = version.to_ascii_lowercase();
    if version.trim().is_empty() {
        return true;
    }
    [
        "cockroach",
        "-yb-",
        "redshift",
        "greenplum",
        "warehousepg",
        "tidb",
        "vitess",
        "planetscale",
        "singlestore",
        "aurora",
    ]
    .iter()
    .any(|name| version.contains(name))
}

/// Settings of the writing session, before its transaction begins.
pub(super) fn settings(dialect: Dialect) -> Vec<String> {
    match dialect {
        // Under any lower level, rows could still be added between the locked
        // ones.
        Dialect::MySql => vec![
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ".into(),
            format!("SET SESSION innodb_lock_wait_timeout = {WAIT_SECONDS}"),
            format!("SET SESSION lock_wait_timeout = {WAIT_SECONDS}"),
        ],
        Dialect::SqlServer => vec![format!("SET LOCK_TIMEOUT {}", WAIT_SECONDS * 1000)],
        Dialect::Postgres | Dialect::Oracle | Dialect::Sqlite => Vec::new(),
    }
}

/// The locks, first thing in the transaction. `names` are quoted.
pub(super) fn statements(dialect: Dialect, names: &[String]) -> Vec<String> {
    // Always in the same order, so two runs do not wait for each other.
    let mut names: Vec<&String> = names.iter().collect();
    names.sort();
    let each = |lock: fn(&str) -> String| names.iter().map(move |name| lock(name));
    match dialect {
        Dialect::Postgres => {
            let mut all = vec![format!("SET LOCAL lock_timeout = '{WAIT_SECONDS}s'")];
            all.extend(each(|name| format!("LOCK TABLE {name} IN EXCLUSIVE MODE")));
            all.push("SET LOCAL lock_timeout TO DEFAULT".into());
            all
        }
        Dialect::Oracle => {
            each(|name| format!("LOCK TABLE {name} IN EXCLUSIVE MODE WAIT {WAIT_SECONDS}"))
                .collect()
        }
        // A shared lock: writers need one that does not go with it, readers
        // do. With UPDLOCK it would be exclusive and stop our own reader.
        Dialect::SqlServer => {
            let mut all: Vec<String> = each(|name| {
                format!(
                    "DECLARE @held int; SELECT TOP (1) @held = 1 FROM {name} WITH (TABLOCK, HOLDLOCK) OPTION (EXPAND VIEWS)"
                )
            })
            .collect();
            all.push("SET LOCK_TIMEOUT -1".into());
            all
        }
        // Every row and every gap between them. LOCK TABLES would end the
        // transaction. SUM reads the rows, where COUNT(*) may take a shortcut.
        Dialect::MySql => each(|name| format!("SELECT SUM(1) FROM {name} FOR UPDATE")).collect(),
        // BEGIN IMMEDIATE has locked the file against writers already.
        Dialect::Sqlite => Vec::new(),
    }
}

pub(super) fn not_taken(reason: &str) -> DisplayMessage {
    say(
        "services.sync.lock_not_taken",
        "The target could not be locked, so nothing was changed: {reason}",
        &[("reason", reason)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(dialect: Dialect) -> Vec<String> {
        statements(dialect, &["b".to_string(), "a".to_string()])
    }

    #[test]
    fn readers_are_let_through_and_waiting_ends() {
        let pg = sql(Dialect::Postgres);
        assert_eq!(pg[0], "SET LOCAL lock_timeout = '30s'");
        assert_eq!(pg[1], "LOCK TABLE a IN EXCLUSIVE MODE");
        assert_eq!(pg[2], "LOCK TABLE b IN EXCLUSIVE MODE");
        assert_eq!(
            sql(Dialect::Oracle)[0],
            "LOCK TABLE a IN EXCLUSIVE MODE WAIT 30"
        );
        let tds = sql(Dialect::SqlServer);
        assert!(tds[0].contains("FROM a WITH (TABLOCK, HOLDLOCK)"));
        assert!(
            tds.iter()
                .all(|s| !s.contains("UPDLOCK") && !s.contains("TABLOCKX"))
        );
        assert_eq!(settings(Dialect::SqlServer), ["SET LOCK_TIMEOUT 30000"]);
        let mysql = sql(Dialect::MySql);
        assert_eq!(mysql[0], "SELECT SUM(1) FROM a FOR UPDATE");
        assert!(mysql.iter().all(|s| !s.contains("LOCK TABLES")));
        assert!(settings(Dialect::MySql)[0].ends_with("REPEATABLE READ"));
        assert!(sql(Dialect::Sqlite).is_empty());
    }

    #[test]
    fn the_lock_is_not_offered_where_it_would_be_a_promise_only() {
        for db in [
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::MySql,
            DatabaseType::Oracle,
            DatabaseType::Sqlite,
        ] {
            assert!(unfit(db, Commit::Whole).is_none(), "{db:?}");
            assert!(unfit(db, Commit::PerTable).is_some(), "{db:?}");
        }
        for db in [
            DatabaseType::CockroachDb,
            DatabaseType::YugabyteDb,
            DatabaseType::TiDb,
            DatabaseType::PlanetScale,
            DatabaseType::AmazonAurora,
            DatabaseType::WarehousePg,
        ] {
            assert!(unfit(db, Commit::Whole).is_some(), "{db:?}");
        }
        assert!(other_server(""));
        assert!(other_server("8.0.11-TiDB-v8.5.0"));
        assert!(other_server("PostgreSQL 15.2-YB-2024.2.2.1-b0 on x86_64"));
        assert!(!other_server("PostgreSQL 17.2 on x86_64-pc-linux-gnu"));
        assert!(!other_server("11.4.2-MariaDB"));
    }
}
