//! A data change in parentheses (`WITH a AS (DELETE …) SELECT …`) is judged as
//! a change by every rule that decides what a connection may run, however
//! harmless the rest of the statement is.

use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_intel::query::safety::{
    check_connection_policy_for, classify_select_only_for, is_single_statement_for,
};

const CHANGES: [&str; 6] = [
    "WITH a AS (DELETE FROM t RETURNING *) SELECT count(*) FROM a;",
    "WITH a AS (UPDATE t SET x = 1 RETURNING *) SELECT count(*) FROM a;",
    "WITH a AS (UPDATE t SET x = 1 WHERE id = 2 RETURNING id) UPDATE t SET x = 2 WHERE id = 1;",
    "WITH a AS (WITH b AS (SELECT 1 AS id) DELETE FROM t RETURNING *) SELECT count(*) FROM a;",
    "WITH a AS MATERIALIZED (INSERT INTO t VALUES (1) RETURNING *) SELECT count(*) FROM a;",
    "INSERT INTO log SELECT id FROM (DELETE FROM t OUTPUT deleted.id) AS x;",
];

const ENGINES: [DatabaseType; 7] = [
    DatabaseType::Postgres,
    DatabaseType::Redshift,
    DatabaseType::SqlServer,
    DatabaseType::Sqlite,
    DatabaseType::LibSql,
    DatabaseType::DuckDb,
    DatabaseType::MySql,
];

fn profile(db: DatabaseType) -> ConnectionProfile {
    let password = SecretRef {
        provider: SecretProvider::InMemory,
        key: "k".into(),
    };
    let mut profile = ConnectionProfile::sql_login("p", "h", "u", password);
    profile.database_type = db;
    profile
}

#[test]
fn a_change_inside_a_with_is_never_a_read() {
    for db in ENGINES {
        for sql in CHANGES {
            assert!(
                !classify_select_only_for(db, sql).select_only,
                "{db:?}: {sql}"
            );
        }
        assert!(
            classify_select_only_for(db, "WITH a AS (SELECT 1 AS x) SELECT x FROM a").select_only
        );
    }
}

#[test]
fn a_change_inside_a_with_is_refused_where_changes_are() {
    for db in ENGINES {
        let mut select_only = profile(db);
        select_only.block_all_but_select = true;
        let mut approved_only = profile(db);
        approved_only.require_approved_changes = true;
        for rule in [select_only, approved_only] {
            for sql in CHANGES {
                assert!(
                    check_connection_policy_for(&rule, sql).is_err(),
                    "{db:?}: {sql}"
                );
            }
            assert!(check_connection_policy_for(&rule, "SELECT 1").is_ok());
        }
    }
}

/// `EXPLAIN ANALYZE` and the like go in front of a single statement. DuckDB
/// and libSQL never took one with a change in parentheses.
#[test]
fn nothing_goes_in_front_of_a_change_inside_a_with() {
    for db in [DatabaseType::DuckDb, DatabaseType::LibSql] {
        for sql in CHANGES {
            assert!(!is_single_statement_for(db, sql), "{db:?}: {sql}");
        }
        assert!(is_single_statement_for(
            db,
            "WITH a AS (SELECT 1 AS x) SELECT x FROM a"
        ));
        assert!(is_single_statement_for(db, "DELETE FROM t WHERE id = 1"));
    }
}
