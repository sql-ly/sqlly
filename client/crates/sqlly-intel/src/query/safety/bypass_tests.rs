//! Regression corpus for safety-gate bypasses that confused the boundaries of
//! string literals, quoted identifiers and comments. Every case here passed a
//! gate before the gates read SQL through the per-engine security lexer.

use super::*;
use sqlly_core::{ConnectionProfile, DatabaseType, SecretProvider, SecretRef, StudioError};

fn profile(db: DatabaseType) -> ConnectionProfile {
    let mut p = ConnectionProfile::sql_login(
        "local",
        "localhost",
        "sa",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "password".to_string(),
        },
    );
    p.database_type = db;
    p
}

fn blocked_for(db: DatabaseType, sql: &str) -> bool {
    !classify_select_only_for(db, sql).select_only
}

/// The user's report: a backtick identifier holding `'` opened a fake
/// literal in the dialect-free tokenizer and hid the DELETE between two.
#[test]
fn reported_backtick_quote_repro_is_blocked() {
    let sql = "SELECT 1 AS `'`; DELETE FROM t; SELECT 1 AS `'`";
    for db in [
        DatabaseType::MySql,
        DatabaseType::MariaDb,
        DatabaseType::TiDb,
        DatabaseType::PlanetScale,
        DatabaseType::Sqlite,
        DatabaseType::LibSql,
        DatabaseType::ClickHouse,
    ] {
        let c = classify_select_only_for(db, sql);
        assert!(!c.select_only, "{db:?}: {c:?}");
        assert!(c.reason.unwrap().contains("DELETE"), "{db:?}");
    }
    assert!(!classify_select_only(sql).select_only);

    // Statements with no separator between them (T-SQL) are all judged.
    for sql in [
        "DELETE FROM t\nSELECT COUNT(*) FROM t",
        "SELECT COUNT(*) FROM t\nDELETE FROM t",
    ] {
        for db in [
            DatabaseType::SqlServer,
            DatabaseType::MySql,
            DatabaseType::Postgres,
        ] {
            assert!(blocked_for(db, sql), "{db:?}: {sql}");
        }
    }
}

#[test]
fn quote_characters_inside_other_quoting_styles_cannot_hide_statements() {
    for (db, sql) in [
        (
            DatabaseType::Postgres,
            "SELECT 1 AS \"'\"; DELETE FROM t; SELECT 1 AS \"'\"",
        ),
        (
            DatabaseType::SqlServer,
            "SELECT 1 AS \"'\"; DELETE FROM t; SELECT 1 AS \"'\"",
        ),
        (
            DatabaseType::SqlServer,
            "SELECT 1 AS [']; DELETE FROM t; SELECT 1 AS [']",
        ),
        (
            DatabaseType::Sqlite,
            "SELECT 1 AS [']; DELETE FROM t; SELECT 1 AS [']",
        ),
        (
            DatabaseType::Oracle,
            "SELECT 1 AS \"'\" FROM dual; DELETE FROM t; SELECT '",
        ),
        (
            DatabaseType::Postgres,
            "SELECT $$'$$; DELETE FROM t; SELECT $$'$$",
        ),
        (
            DatabaseType::DuckDb,
            "SELECT $$'$$; DELETE FROM t; SELECT $$'$$",
        ),
        (DatabaseType::MySql, r"SELECT '\''; DELETE FROM t; SELECT '"),
        (
            DatabaseType::MySql,
            r#"SELECT "\""; DELETE FROM t; SELECT ""#,
        ),
        (
            DatabaseType::Postgres,
            r"SELECT E'\''; DELETE FROM t; SELECT '",
        ),
        (
            DatabaseType::CockroachDb,
            r"SELECT b'\''; DELETE FROM t; SELECT '",
        ),
        (
            DatabaseType::Oracle,
            "SELECT q'[']' FROM dual; DELETE FROM t; SELECT '",
        ),
        (
            DatabaseType::Sqlite,
            "SELECT $a(');DELETE FROM t;SELECT $a(')",
        ),
        (
            DatabaseType::ClickHouse,
            r"SELECT 'a\\'; DELETE FROM t; SELECT '",
        ),
    ] {
        assert!(blocked_for(db, sql), "{db:?}: {sql}");
        // The dialect-free gate holds too (it reads under every engine).
        assert!(!classify_select_only(sql).select_only, "any: {sql}");
    }
}

// https://github.com/TabularisDB/tabularis/issues/1561
#[test]
fn backslash_before_a_closing_quote_cannot_hide_select_into() {
    let sql = r"SELECT 'a\' INTO t FROM u WHERE b = '1'";
    for db in [
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::SqlServer,
        DatabaseType::Sqlite,
    ] {
        assert!(blocked_for(db, sql), "{db:?}: {sql}");
    }
    assert!(!classify_select_only(sql).select_only, "any: {sql}");
}

#[test]
fn comment_rules_cannot_hide_statements() {
    for (db, sql) in [
        // MySQL: `#` comments, and `--` needs a space after it.
        (DatabaseType::MySql, "SELECT 1 # '\nDELETE FROM t; -- '"),
        (DatabaseType::MySql, "SELECT 1 --1; DELETE FROM t"),
        // PostgreSQL: `--` ends at a bare carriage return; comments nest.
        (DatabaseType::Postgres, "SELECT 1 -- '\rDELETE FROM t; -- '"),
        (
            DatabaseType::Postgres,
            "SELECT 1 /* /* */ ' */ DELETE FROM t; -- '",
        ),
        (
            DatabaseType::SqlServer,
            "SELECT 1 /* /* */ ' */ DELETE FROM t; -- '",
        ),
        // Non-nesting engines.
        (
            DatabaseType::MySql,
            "SELECT 1 /* /* */ DELETE FROM t; -- */",
        ),
        (
            DatabaseType::Sqlite,
            "SELECT 1 /* /* */ DELETE FROM t; -- */",
        ),
        // ClickHouse: `# ` comments; nested and flat readings.
        (
            DatabaseType::ClickHouse,
            "SELECT 1 # '\nDELETE FROM t; -- '",
        ),
        (
            DatabaseType::ClickHouse,
            "SELECT 1 /* /* */ ; DELETE FROM t; -- */",
        ),
    ] {
        assert!(blocked_for(db, sql), "{db:?}: {sql:?}");
    }
}

#[test]
fn server_modes_the_client_cannot_see_are_all_judged() {
    // NO_BACKSLASH_ESCAPES: the default reading hides this DELETE.
    assert!(blocked_for(
        DatabaseType::MySql,
        r"SELECT 'a\'; DELETE FROM t; -- '"
    ));
    // ANSI_QUOTES: `"…"` is an identifier without backslash escapes.
    assert!(blocked_for(
        DatabaseType::MySql,
        r#"SELECT "a\"; DELETE FROM t; -- ""#
    ));
    // standard_conforming_strings = off.
    assert!(blocked_for(
        DatabaseType::Postgres,
        r"SELECT 'a\'; DELETE FROM t; -- '"
    ));
    // Executable comments at every server version.
    for sql in [
        "/*!50003 DELETE FROM t */ SELECT 1",
        "/*!99999 ' */ DELETE FROM t; -- '",
        "/*!99999 /* */ ' */ DELETE FROM t; -- '",
        "/*!10000 \"*/\"*/ /*!99999 ' */ ; DELETE FROM t; -- \"'",
        "/*M!100100 DELETE FROM t */ SELECT 1",
    ] {
        assert!(blocked_for(DatabaseType::MySql, sql), "{sql}");
        assert!(blocked_for(DatabaseType::MariaDb, sql), "{sql}");
    }
}

#[test]
fn engine_reading_removes_the_old_dialect_free_false_positives() {
    // A Windows path in a T-SQL literal is complete (no backslash escapes).
    assert!(!blocked_for(
        DatabaseType::SqlServer,
        r"SELECT * FROM t WHERE p = 'C:\dir\' AND x = 'update me'"
    ));
    // PostgreSQL dollar-quoted text is data.
    assert!(!blocked_for(
        DatabaseType::Postgres,
        "SELECT f($$ UPDATE t SET x = 1 $$)"
    ));
    // MySQL backticks and `#` comments.
    assert!(!blocked_for(
        DatabaseType::MySql,
        "SELECT `DELETE` FROM t # drop it later"
    ));
    // T-SQL temp tables stay identifiers.
    assert!(!blocked_for(DatabaseType::SqlServer, "SELECT x FROM #temp"));
    // MySQL `O\'Brien` (backslash-escaped quote) is a SELECT under every mode.
    assert!(!blocked_for(
        DatabaseType::MySql,
        r"SELECT * FROM t WHERE name = 'O\'Brien'"
    ));
}

#[test]
fn unterminated_and_nul_input_fail_closed() {
    for db in [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
        DatabaseType::Oracle,
    ] {
        let c = classify_select_only_for(db, "SELECT 'abc");
        assert!(!c.select_only, "{db:?}");
        assert!(c.reason.unwrap().contains("unterminated"), "{db:?}");
        let c = classify_select_only_for(db, "SELECT 1\0; DELETE FROM t");
        assert!(!c.select_only, "{db:?}");
        assert!(c.reason.unwrap().contains("NUL"), "{db:?}");
    }
}

#[test]
fn each_execution_unit_is_judged() {
    // DuckDB and ClickHouse receive one statement per request; the units are
    // what gets judged, split by the engine's own rules.
    assert!(blocked_for(DatabaseType::DuckDb, "SELECT 1; DELETE FROM t"));
    assert!(blocked_for(
        DatabaseType::ClickHouse,
        "SELECT 1; DELETE FROM t"
    ));
    // A leading nested comment is stripped the way DuckDB nests it: nothing
    // is left to run, so nothing can be classified as SELECT either.
    assert!(blocked_for(
        DatabaseType::DuckDb,
        "/* /* */ DELETE FROM t --*/"
    ));
}

// Regression: https://github.com/clidey/whodb/issues/1300 (an MCP read-only
// validator let data-changing SQL through behind WITH and EXPLAIN).
#[test]
fn with_and_explain_cannot_carry_writes_past_select_only() {
    for db in [
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
        DatabaseType::SqlServer,
    ] {
        assert!(
            blocked_for(db, "EXPLAIN ANALYZE DELETE FROM orders"),
            "{db:?}"
        );
        assert!(
            blocked_for(db, "EXPLAIN UPDATE orders SET total = 0"),
            "{db:?}"
        );
        assert!(
            blocked_for(
                db,
                "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d"
            ),
            "{db:?}"
        );
        assert!(
            blocked_for(
                db,
                "WITH i AS (INSERT INTO audit VALUES (1) RETURNING id) SELECT id FROM i"
            ),
            "{db:?}"
        );
        assert!(
            blocked_for(db, "WITH x AS (SELECT 1) DELETE FROM orders"),
            "{db:?}"
        );
        assert!(
            !blocked_for(db, "WITH x AS (SELECT 1 AS n) SELECT n FROM x"),
            "{db:?}"
        );
    }
}

#[test]
fn read_only_screen_reads_every_quoting_style() {
    assert!(
        read_only_violation(
            DatabaseType::Postgres,
            "SELECT \"'\", pg_terminate_backend(1), \"'\""
        )
        .is_some()
    );
    assert!(
        read_only_violation(
            DatabaseType::MySql,
            "SELECT 1 AS `'`, GET_LOCK('x', 1), 1 AS `'`"
        )
        .is_some()
    );
    assert!(
        read_only_violation(
            DatabaseType::SqlServer,
            "SELECT 1 AS \"'\"; EXEC dbo.Purge; SELECT 1 AS \"'\""
        )
        .is_some()
    );
}

fn wrapped(db: DatabaseType) -> ConnectionProfile {
    let mut p = profile(db);
    p.auto_wrap_rollback = true;
    p
}

fn refused(db: DatabaseType, sql: &str) -> String {
    let result = if db.connection_kind() == sqlly_core::ConnectionKind::Tds {
        apply_connection_policy(&wrapped(db), sql)
    } else {
        apply_connection_policy_for(&wrapped(db), sql)
    };
    match result {
        Err(StudioError::PermissionDenied(message)) => message,
        other => panic!("{db:?}: {sql:?} must be refused, got {other:?}"),
    }
}

/// Statements that end the wrapping transaction early make everything after
/// them stick; the wrap refuses them instead of silently not rolling back.
#[test]
fn rollback_wrap_refuses_transaction_control() {
    for (db, sql, verb) in [
        (DatabaseType::MySql, "ROLLBACK; DELETE FROM t", "ROLLBACK"),
        (DatabaseType::MySql, "DELETE FROM t; COMMIT", "COMMIT"),
        (DatabaseType::MySql, "BEGIN; DELETE FROM t", "BEGIN"),
        (
            DatabaseType::MySql,
            "START TRANSACTION; DELETE FROM t",
            "START TRANSACTION",
        ),
        (
            DatabaseType::MySql,
            "SET autocommit = 1; DELETE FROM t",
            "autocommit",
        ),
        (DatabaseType::Postgres, "COMMIT; DELETE FROM t", "COMMIT"),
        (DatabaseType::Postgres, "END; DELETE FROM t", "END"),
        (DatabaseType::Postgres, "ABORT; DELETE FROM t", "ABORT"),
        (
            DatabaseType::Postgres,
            "PREPARE TRANSACTION 'x'; DELETE FROM t",
            "PREPARE",
        ),
        (DatabaseType::Sqlite, "BEGIN; DELETE FROM t", "BEGIN"),
        (DatabaseType::DuckDb, "COMMIT; DELETE FROM t", "COMMIT"),
        (DatabaseType::SqlServer, "DELETE FROM t COMMIT", "COMMIT"),
        (
            DatabaseType::SqlServer,
            "ROLLBACK DELETE FROM t",
            "ROLLBACK",
        ),
        (
            DatabaseType::Oracle,
            "BEGIN DELETE FROM t; COMMIT; END;",
            "COMMIT",
        ),
        // Hidden by a quoting trick from the old tokenizer.
        (
            DatabaseType::MySql,
            "SELECT 1 AS `'`; COMMIT; SELECT 1 AS `'`",
            "COMMIT",
        ),
    ] {
        let message = refused(db, sql);
        assert!(message.contains(verb), "{db:?}: {sql}: {message}");
    }
    // Savepoints do not end the transaction.
    let sql = apply_connection_policy_for(
        &wrapped(DatabaseType::Postgres),
        "SAVEPOINT s; DELETE FROM t; ROLLBACK TO SAVEPOINT s",
    )
    .unwrap();
    assert!(sql.starts_with("BEGIN;"), "{sql}");
    // Deploying a T-SQL procedure runs none of its body: a COMMIT there ends
    // nothing, and the definition still deploys (and rolls back) via EXEC.
    let sql = apply_connection_policy(
        &wrapped(DatabaseType::SqlServer),
        "CREATE PROCEDURE dbo.P AS BEGIN BEGIN TRAN; UPDATE t SET a = 1; COMMIT; END",
    )
    .unwrap();
    assert!(sql.contains("EXEC(N'"), "{sql}");
    // T-SQL BEGIN TRAN only nests; BEGIN…END blocks are not transactions.
    let sql = apply_connection_policy(
        &wrapped(DatabaseType::SqlServer),
        "BEGIN TRAN; UPDATE t SET a = 1; IF 1 = 1 BEGIN SELECT 1 END",
    )
    .unwrap();
    assert!(sql.ends_with("ROLLBACK TRANSACTION;"), "{sql}");
}

#[test]
fn rollback_wrap_refuses_input_that_could_swallow_its_rollback() {
    for (db, sql) in [
        (DatabaseType::MySql, "DELETE FROM t; SELECT '"),
        (DatabaseType::MySql, "DELETE FROM t; /*"),
        (DatabaseType::Postgres, "DELETE FROM t; SELECT $$"),
        (DatabaseType::Sqlite, "DELETE FROM t /* note"),
        (DatabaseType::Oracle, "DELETE FROM t; SELECT q'[x"),
        (DatabaseType::SqlServer, "DELETE FROM t; SELECT '"),
        // Only the NO_BACKSLASH_ESCAPES reading ends inside a literal.
        (DatabaseType::MySql, r"DELETE FROM t WHERE a = 'x\'"),
    ] {
        let message = refused(db, sql);
        assert!(message.contains("unterminated"), "{db:?}: {sql}: {message}");
    }
}

#[test]
fn mysql_rollback_wrap_refuses_more_implicit_commits() {
    for sql in [
        "LOCK TABLES t WRITE; DELETE FROM t",
        "UNLOCK TABLES",
        "OPTIMIZE TABLE t",
        "FLUSH PRIVILEGES",
        "SET PASSWORD = 'x'",
        "/*!50003 DROP TABLE t */ SELECT 1",
    ] {
        let message = refused(DatabaseType::MySql, sql);
        assert!(message.contains("implicitly commits"), "{sql}: {message}");
    }
}

/// A SELECT-only connection runs session-scoped SET statements such as
/// `SET NOCOUNT ON;` — they change how the session reports or plans, not
/// data (the reported "statement starts with SET, not SELECT" refusal).
#[test]
fn select_only_allows_session_scoped_set() {
    let mut p = profile(DatabaseType::SqlServer);
    p.block_all_but_select = true;
    for sql in [
        "SET NOCOUNT ON;",
        "SET NOCOUNT ON; SELECT * FROM t",
        "SET NOCOUNT ON\nSELECT a, b FROM t",
        "SET NOCOUNT ON\nSET XACT_ABORT ON\nSELECT 1",
        "SET ANSI_NULLS, ANSI_WARNINGS ON; SELECT 1",
        "SET STATISTICS IO, TIME ON; SELECT 1",
        "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED; SELECT 1",
        "SET LOCK_TIMEOUT 5000; SELECT 1",
    ] {
        assert!(
            apply_connection_policy(&p, sql).is_ok(),
            "{sql}: {:?}",
            apply_connection_policy(&p, sql)
        );
    }
    for (db, sql) in [
        (
            DatabaseType::Postgres,
            "SET statement_timeout = '5s'; SELECT 1",
        ),
        (
            DatabaseType::Postgres,
            "SET LOCAL search_path TO sales, public; SELECT 1",
        ),
        (DatabaseType::Postgres, "SET TIME ZONE 'UTC'; SELECT now()"),
        (DatabaseType::Postgres, "SET enable_seqscan = off; SELECT 1"),
        (
            DatabaseType::MySql,
            "SET SESSION max_execution_time = 1000; SELECT 1",
        ),
        (
            DatabaseType::MySql,
            "SET @from = '2026-01-01', @to = '2026-02-01'; SELECT @from",
        ),
        (
            DatabaseType::MySql,
            "SET @@session.time_zone = '+00:00'; SELECT 1",
        ),
    ] {
        assert!(!blocked_for(db, sql), "{db:?}: {sql}");
    }
}

/// SET forms that reach beyond this session's reporting/planning stay
/// refused: server-wide scope, privilege or role changes, lifting a
/// read-only transaction, lexing changes, unknown options, and anything
/// mutating that rides along.
#[test]
fn select_only_still_refuses_other_set_statements() {
    for (db, sql) in [
        (DatabaseType::MySql, "SET GLOBAL max_connections = 1"),
        (DatabaseType::MySql, "SET PERSIST max_execution_time = 1"),
        (DatabaseType::MySql, "SET @@global.time_zone = '+00:00'"),
        (DatabaseType::MySql, "SET PASSWORD = 'x'"),
        (DatabaseType::MySql, "SET DEFAULT ROLE ALL TO u"),
        (DatabaseType::MySql, "SET NAMES gbk; SELECT 1"),
        (
            DatabaseType::MySql,
            "SET sql_mode = 'NO_BACKSLASH_ESCAPES'; SELECT 1",
        ),
        (DatabaseType::MySql, "SET SESSION TRANSACTION READ WRITE"),
        (
            DatabaseType::MySql,
            "SET time_zone = '+00:00', sql_mode = ''",
        ),
        (DatabaseType::Postgres, "SET ROLE admin; SELECT 1"),
        (DatabaseType::Postgres, "SET SESSION AUTHORIZATION admin"),
        (DatabaseType::Postgres, "SET TRANSACTION READ WRITE"),
        (
            DatabaseType::Postgres,
            "SET default_transaction_read_only = off",
        ),
        (
            DatabaseType::Postgres,
            "SET session_replication_role = replica",
        ),
        (
            DatabaseType::Postgres,
            "SET standard_conforming_strings = off",
        ),
        (
            DatabaseType::SqlServer,
            "SET QUOTED_IDENTIFIER OFF; SELECT 1",
        ),
        (DatabaseType::SqlServer, "SET IMPLICIT_TRANSACTIONS ON"),
        (DatabaseType::SqlServer, "SET NOCOUNT ON; DELETE FROM t"),
        (DatabaseType::SqlServer, "SET NOCOUNT ON\nDELETE FROM t"),
        (
            DatabaseType::SqlServer,
            "SET NOCOUNT ON\nSET CONTEXT_INFO 0x01\nSELECT 1",
        ),
        (DatabaseType::SqlServer, "SET @x = (SELECT 1 INTO #t)"),
        (
            DatabaseType::SqlServer,
            "SET NOCOUNT /* x */ ON; DROP TABLE t",
        ),
    ] {
        assert!(blocked_for(db, sql), "{db:?}: {sql}");
    }
}

// https://github.com/microsoft/azuredatastudio/issues/25525 — ADS re-sent its
// own SET options with every batch, overriding the user's isolation level.
// The policy pass must hand the batch through without adding any SET.
#[test]
fn policy_never_injects_session_sets_around_a_batch() {
    let sql = "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE;\nDBCC USEROPTIONS;";
    let plain = profile(DatabaseType::SqlServer);
    assert_eq!(apply_connection_policy(&plain, sql).unwrap(), sql);
    let mut select_only = profile(DatabaseType::SqlServer);
    select_only.block_all_but_select = true;
    let select = "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; SELECT 1";
    assert_eq!(
        apply_connection_policy(&select_only, select).unwrap(),
        select
    );
}

const HTTP_WAREHOUSES: [(DatabaseType, &str); 3] = [
    (DatabaseType::Snowflake, "Snowflake"),
    (DatabaseType::BigQuery, "BigQuery"),
    (DatabaseType::Databricks, "Databricks"),
];

/// Nothing holds a batch open on these engines, so the wrap must refuse
/// rather than send BEGIN/ROLLBACK text that undoes nothing.
#[test]
fn http_warehouses_refuse_the_rollback_wrap() {
    for (db, name) in HTTP_WAREHOUSES {
        let message = refused(db, "DELETE FROM t");
        assert!(message.contains("could not be undone"), "{db:?}: {message}");
        assert!(message.contains(name), "{db:?}: {message}");
        assert!(!crate::query::safety::rollback_wrap_supported(db));
        let text = crate::query::safety::wrap_in_rollback_transaction_for(db, "DELETE FROM t");
        assert_eq!(text, "DELETE FROM t", "{db:?}");
    }
}

#[test]
fn warehouse_read_only_runs_only_what_is_recognised_as_a_read() {
    let warehouses = [
        DatabaseType::Snowflake,
        DatabaseType::BigQuery,
        DatabaseType::Databricks,
        DatabaseType::Redshift,
    ];
    for db in warehouses {
        let mut read_only = profile(db);
        read_only.enforce_read_only = true;
        let mut select_only = profile(db);
        select_only.block_all_but_select = true;
        let sql = "SELECT a FROM t WHERE b = 1";
        let sent = apply_connection_policy_for(&read_only, sql).unwrap();
        if db == DatabaseType::Redshift {
            assert!(sent.starts_with("BEGIN READ ONLY;"), "{sent}");
            assert!(sent.ends_with("ROLLBACK;"), "{sent}");
        } else {
            assert_eq!(sent, sql, "{db:?}");
        }
        assert_eq!(apply_connection_policy_for(&select_only, sql).unwrap(), sql);
        for sql in [
            "DELETE FROM t",
            "SELECT 1; DELETE FROM t",
            "INSERT INTO t SELECT 1",
            "MERGE INTO t USING s ON t.a = s.a WHEN MATCHED THEN DELETE",
            "CALL p()",
            "EXECUTE IMMEDIATE 'DROP TABLE t'",
            "BEGIN DELETE FROM t; END",
            "COPY INTO t FROM @stage",
            "PUT file:///tmp/x @stage",
            "REMOVE @stage",
            "EXPORT DATA OPTIONS(uri='gs://b/*') AS SELECT 1",
            "UNLOAD ('SELECT 1') TO 's3://b/x'",
            "OPTIMIZE t",
            "VACUUM t",
            "UNDROP TABLE t",
            "DECLARE x INT64; SELECT 1",
            "SELECT * INTO t2 FROM t",
            "frobnicate t",
            // `"…"` is a name or a string on every one of them.
            "SELECT \"it's\"; DROP TABLE t; SELECT \"it's\"",
        ] {
            for p in [&read_only, &select_only] {
                assert!(
                    apply_connection_policy_for(p, sql).is_err(),
                    "{db:?} must refuse {sql:?}"
                );
            }
        }
    }
}

/// Text whose quote closes before the `DROP` on some engines and after it on
/// others. Each engine listed runs the `DROP`, or is not documented well
/// enough to rule that out.
#[test]
fn warehouse_read_only_refuses_a_write_behind_an_early_closing_quote() {
    use DatabaseType::{Databricks, Redshift, Snowflake};
    for (sql, engines) in [
        // Snowflake and BigQuery read `\'` as part of the string.
        (
            r"SELECT r'\'; DROP TABLE t; --'",
            &[Databricks, Redshift][..],
        ),
        // BigQuery reads one triple-quoted string.
        (
            "SELECT '''a'; DROP TABLE t; --'''",
            &[Snowflake, Databricks, Redshift],
        ),
        // `$$` quotes nothing on BigQuery, so the `'` opens the string there.
        (
            "SELECT $$ ' $$; DROP TABLE t; SELECT $$ ' $$",
            &[Snowflake, Databricks, Redshift],
        ),
    ] {
        for &db in engines {
            let mut read_only = profile(db);
            read_only.enforce_read_only = true;
            let mut select_only = profile(db);
            select_only.block_all_but_select = true;
            for p in [&read_only, &select_only] {
                assert!(
                    apply_connection_policy_for(p, sql).is_err(),
                    "{db:?} must refuse {sql:?}"
                );
            }
        }
    }
}

#[test]
fn warehouse_reads_that_act_through_a_function_are_refused() {
    for (db, sql) in [
        (
            DatabaseType::Snowflake,
            "SELECT SYSTEM$CANCEL_ALL_QUERIES(1)",
        ),
        (DatabaseType::Snowflake, "SELECT system$abort_session(1)"),
        (
            DatabaseType::BigQuery,
            "SELECT * FROM EXTERNAL_QUERY('c', 'x')",
        ),
        (DatabaseType::Databricks, "SELECT ai_query('m', 'x')"),
        (DatabaseType::Databricks, "SELECT http_request(conn => 'c')"),
        (DatabaseType::Redshift, "SELECT pg_terminate_backend(1)"),
    ] {
        let mut p = profile(db);
        p.enforce_read_only = true;
        assert!(
            apply_connection_policy_for(&p, sql).is_err(),
            "{db:?} {sql}"
        );
        if db.is_http_warehouse() {
            let mut p = profile(db);
            p.block_all_but_select = true;
            assert!(
                apply_connection_policy_for(&p, sql).is_err(),
                "{db:?} {sql}"
            );
        }
    }
}

#[test]
fn redshift_wrap_rolls_back_and_refuses_truncate() {
    let db = DatabaseType::Redshift;
    let sent = apply_connection_policy_for(&wrapped(db), "DELETE FROM t").unwrap();
    assert!(sent.starts_with("BEGIN;"), "{sent}");
    assert!(sent.ends_with("ROLLBACK;"), "{sent}");
    let message = refused(db, "TRUNCATE t; DELETE FROM u");
    assert!(
        message.contains("cannot undo TRUNCATE on Amazon Redshift"),
        "{message}"
    );
    assert!(refused(db, "DELETE FROM t; COMMIT").contains("COMMIT"));
}

/// A connection that takes data changes only through an approved request reads
/// on every engine family and refuses each write, naming the way through.
#[test]
fn approved_changes_rule_reads_and_refuses_writes_on_every_engine_family() {
    for db in [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::Redshift,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
        DatabaseType::LibSql,
        DatabaseType::DuckDb,
        DatabaseType::ClickHouse,
        DatabaseType::Oracle,
        DatabaseType::Snowflake,
        DatabaseType::BigQuery,
        DatabaseType::Databricks,
        DatabaseType::Kusto,
        DatabaseType::Redis,
    ] {
        let (read, write) = match db {
            DatabaseType::Kusto => ("Events | take 1", ".drop table Events"),
            DatabaseType::Redis => ("GET k", "SET k 1"),
            _ => ("SELECT 1 AS n", "DELETE FROM t WHERE id = 1"),
        };
        let mut p = profile(db);
        p.require_approved_changes = true;
        if let Err(error) = apply_connection_policy_for(&p, read) {
            panic!("{db:?} should read: {error}");
        }
        let message = apply_connection_policy_for(&p, write)
            .expect_err("a write needs an approved request")
            .to_string();
        assert!(
            message.contains(APPROVED_CHANGES_REFUSAL),
            "{db:?}: {message}"
        );

        // With the plain lock on as well, the plain lock is what is named.
        p.block_all_but_select = true;
        let message = apply_connection_policy_for(&p, write)
            .unwrap_err()
            .to_string();
        assert!(
            !message.contains(APPROVED_CHANGES_REFUSAL),
            "{db:?}: {message}"
        );
    }
}

/// Snowflake runs every part of a `->>` chain, and there is no read-only mode
/// behind the check.
#[test]
fn approved_changes_refuse_a_write_later_in_a_snowflake_chain() {
    let mut p = profile(DatabaseType::Snowflake);
    p.require_approved_changes = true;
    for sql in [
        "SELECT 1 ->> DELETE FROM t WHERE id = 1",
        "SELECT 1; DELETE FROM t WHERE id = 1",
    ] {
        let error = apply_connection_policy_for(&p, sql).expect_err(sql);
        assert!(error.to_string().contains(APPROVED_CHANGES_REFUSAL));
    }
}

/// A function can write from inside a SELECT, which no parser sees. Where the
/// database has a read-only mode, a connection that needs approved requests
/// runs in it, exactly as SQL composed by AI does.
#[test]
fn approved_changes_use_the_databases_own_read_only_mode() {
    let sql = "SELECT purge_orders()";
    for db in [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::CockroachDb,
        DatabaseType::Redshift,
        DatabaseType::MySql,
        DatabaseType::MariaDb,
        DatabaseType::Sqlite,
        DatabaseType::DuckDb,
        DatabaseType::ClickHouse,
        DatabaseType::Oracle,
        DatabaseType::Snowflake,
        DatabaseType::BigQuery,
        DatabaseType::Databricks,
    ] {
        let mut p = profile(db);
        p.block_all_but_select = false;
        p.require_approved_changes = true;
        let guarded = apply_connection_policy_for(&p, sql).map_err(|e| e.to_string());
        p.require_approved_changes = false;
        p.block_all_but_select = true;
        p.enforce_read_only = true;
        let enforced = apply_connection_policy_for(&p, sql).map_err(|e| e.to_string());
        assert_eq!(guarded.is_ok(), enforced.is_ok(), "{db:?}");
        if let (Ok(guarded), Ok(enforced)) = (guarded, enforced) {
            assert_eq!(guarded, enforced, "{db:?}");
        }
    }
    let mut p = profile(DatabaseType::Postgres);
    p.require_approved_changes = true;
    let sent = apply_connection_policy_for(&p, sql).unwrap();
    assert!(sent.starts_with("BEGIN READ ONLY"), "{sent}");
    // The screen names the rule the person can do something about.
    let refused = apply_connection_policy_for(&p, "SELECT pg_terminate_backend(1)")
        .unwrap_err()
        .to_string();
    assert!(refused.contains(APPROVED_CHANGES_REFUSAL), "{refused}");
}

/// These act outside the read-only transaction, so only their name stops them.
#[test]
fn approved_changes_refuse_postgres_functions_that_leave_the_transaction() {
    for sql in [
        "SELECT dblink_connect('c', 'dbname=x')",
        "SELECT dblink_connect_u('c', 'dbname=x')",
        "SELECT dblink_send_query('c', 'DELETE FROM t')",
        "SELECT dblink_exec('c', 'DELETE FROM t')",
        "SELECT dblink_open('c', 'x', 'DELETE FROM t RETURNING 1')",
        "SELECT * FROM dblink_get_result('c') AS r(x text)",
        "SELECT public.dblink_exec('c', 'DELETE FROM t')",
        "SELECT \"dblink_exec\"('c', 'DELETE FROM t')",
        "SELECT dblink_exec /* x */ ('c', 'DELETE FROM t')",
        r#"SELECT U&"dblink\005fexec"('c', 'DELETE FROM t')"#,
        r#"SELECT u&"dblink\005fsend\005fquery"('c', 'DELETE FROM t')"#,
        r#"SELECT public.U&"dblink!005fexec" UESCAPE '!' ('c', 'DELETE FROM t')"#,
        r#"SELECT * FROM U&"\0074"  WHERE 1 = 1"#,
        "SELECT lo_export(1, '/tmp/x')",
        "SELECT pg_catalog.lo_export(1, '/tmp/x')",
        "SELECT pg_file_write('x', 'y', false)",
        "SELECT pg_file_unlink('x')",
        "SELECT pg_file_rename('x', 'y')",
        "SELECT pg_file_sync('x')",
    ] {
        for db in [
            DatabaseType::Postgres,
            DatabaseType::CockroachDb,
            DatabaseType::YugabyteDb,
        ] {
            let mut p = profile(db);
            p.block_all_but_select = false;
            p.require_approved_changes = true;
            let refused = apply_connection_policy_for(&p, sql)
                .expect_err(sql)
                .to_string();
            assert!(
                refused.contains(APPROVED_CHANGES_REFUSAL),
                "{sql}: {refused}"
            );
        }
    }
}

/// T-SQL needs no `;` between statements, so a verb after a finished SELECT
/// runs. These words are reserved there: bare, they are never a name.
#[test]
fn tsql_verbs_without_a_separator_are_blocked() {
    for sql in [
        "SELECT 1 KILL 53",
        "SELECT 1KILL 53",
        "SELECT 1e5KILL 53",
        "SELECT 0x0KILL 53",
        "SELECT 1\u{a0}KILL 53",
        "SELECT 1 RECONFIGURE",
        "SELECT 1 RECONFIGURE WITH OVERRIDE",
        "SELECT 1 SHUTDOWN WITH NOWAIT",
        "SELECT 1 WRITETEXT t.c @p 'x'",
        "SELECT 1 UPDATETEXT t.c @p 0 NULL 'x'",
        "SELECT 1 CHECKPOINT",
        "SELECT 1 SETUSER 'dbo'",
        "SELECT 1 REVERT",
        "SELECT 1 RAISERROR('x', 20, 1) WITH LOG",
        "SELECT 1 WAITFOR (RECEIVE TOP (1) * FROM q), TIMEOUT 1",
        "SELECT 1 IF 1 = 1 RECEIVE * FROM q",
        "SELECT 1 OPEN MASTER KEY DECRYPTION BY PASSWORD = 'x'",
        "SELECT 1 DISABLE TRIGGER tr ON dbo.t",
        "SELECT 1 END CONVERSATION @h",
        "SELECT 1e5TRUNCATE TABLE t",
        "SET NOCOUNT ON KILL 53",
        "USE master KILL 53",
        "SELECT * FROM OPENQUERY(linked, 'DELETE t')",
        "SELECT * FROM [OPENQUERY](linked, 'DELETE t')",
        "SELECT NEXT VALUE FOR dbo.seq",
        "SELECT 1; RECEIVE (SELECT 1)",
    ] {
        for db in [DatabaseType::SqlServer, DatabaseType::AzureSqlDatabase] {
            assert!(blocked_for(db, sql), "{db:?}: {sql}");
        }
    }
}

#[test]
fn postgres_functions_that_act_are_blocked() {
    for sql in [
        "SELECT setval('s', 1)",
        "SELECT nextval('s')",
        "SELECT pg_catalog.setval('s', 1)",
        "SELECT \"setval\" ('s', 1)",
        "SELECT setval /* x */ ('s', 1)",
        r#"SELECT U&"\0073etval"('s', 1)"#,
        "SELECT lo_unlink(1)",
        "SELECT lo_from_bytea(0, 'x')",
        "SELECT lo_put(1, 0, 'x')",
        "SELECT lowrite(0, 'x')",
        "SELECT pg_terminate_backend(5)",
        "SELECT pg_cancel_backend(5)",
        "SELECT dblink_exec('dbname=x', 'DELETE FROM t')",
        "SELECT * FROM dblink('dbname=x', 'SELECT 1') AS t(a int)",
        "SELECT dblink_send_query('c', 'DELETE FROM t')",
        "SELECT pg_reload_conf()",
        "SELECT pg_switch_wal()",
        "SELECT pg_promote()",
        "SELECT pg_notify('c', 'x')",
        "SELECT set_config('transaction_read_only', 'off', false)",
        "SELECT pg_logical_slot_get_changes('s', NULL, NULL)",
        "SELECT pg_replication_slot_advance('s', '0/0')",
        "SELECT pg_stat_reset()",
        "SELECT pg_stat_statements_reset()",
        "SELECT pg_drop_replication_slot('s')",
        "SELECT pg_file_write('x', 'y', false)",
        "SELECT cron.schedule('x', '* * * * *', 'DELETE FROM t')",
        "SELECT query_to_xml('DELETE FROM t', true, true, '')",
        "SELECT query_to_xml('SELECT setval(''s'', 1)', true, true, '')",
        "SELECT query_to_xml($$SELECT pg_terminate_backend(5)$$, true, true, '')",
        "SELECT query_to_xml('SELECT ' || 1, true, true, '')",
        "SELECT * FROM crosstab('SELECT 1', 'SELECT setval(''s'', 1)') AS c(a int)",
    ] {
        assert!(blocked_for(DatabaseType::Postgres, sql), "{sql}");
    }
}

#[test]
fn functions_that_act_are_blocked_on_the_other_engines() {
    for (db, sql) in [
        (DatabaseType::MySql, "SELECT get_lock('a', 1)"),
        (
            DatabaseType::MySql,
            "SELECT group_replication_set_as_primary('x')",
        ),
        (DatabaseType::MySql, "SELECT sys_exec('id')"),
        (DatabaseType::MySql, "KILL (SELECT 53)"),
        (DatabaseType::MariaDb, "SELECT nextval(s)"),
        (DatabaseType::MariaDb, "SELECT setval(s, 1)"),
        (DatabaseType::MariaDb, "SELECT NEXT VALUE FOR s"),
        (DatabaseType::Oracle, "SELECT seq.NEXTVAL FROM dual"),
        (
            DatabaseType::Oracle,
            "SELECT utl_http.request('http://x') FROM dual",
        ),
        (DatabaseType::CockroachDb, "SELECT setval('s', 1)"),
        (DatabaseType::DuckDb, "SELECT nextval('s')"),
        (
            DatabaseType::ClickHouse,
            "SELECT * FROM executable('x.sh', TabSeparated, 'a Int8')",
        ),
    ] {
        assert!(blocked_for(db, sql), "{db:?}: {sql}");
    }
}

/// The same words as names, in the positions people really use them.
#[test]
fn action_words_used_as_names_still_pass() {
    for (db, sql) in [
        (DatabaseType::SqlServer, "SELECT [kill] FROM t"),
        (DatabaseType::SqlServer, "SELECT 1 AS [shutdown]"),
        (DatabaseType::SqlServer, "SELECT \"open\", \"close\" FROM p"),
        (DatabaseType::SqlServer, "SELECT @kill"),
        (DatabaseType::SqlServer, "SELECT killed, shutdown_at FROM t"),
        (DatabaseType::SqlServer, "SELECT 'KILL 53' -- SHUTDOWN"),
        (
            DatabaseType::SqlServer,
            "SELECT 1e5 AS e, 0x1F AS h, 1.5e-3",
        ),
        (
            DatabaseType::SqlServer,
            "SELECT a FROM t ORDER BY a OFFSET 5 ROWS FETCH NEXT 5 ROWS ONLY",
        ),
        (DatabaseType::SqlServer, "SELECT IIF(a = 1, 2, 3) FROM t"),
        (DatabaseType::SqlServer, "SELECT next, value FROM t"),
        (
            DatabaseType::SqlServer,
            "SELECT CASE WHEN a = 1 THEN 2 END conversation FROM t",
        ),
        (DatabaseType::Postgres, "SELECT open, close FROM prices"),
        (DatabaseType::Postgres, "SELECT kill, shutdown FROM t"),
        (DatabaseType::Postgres, "SELECT 1 kill"),
        (DatabaseType::Postgres, "SELECT setval, t.nextval FROM t"),
        (DatabaseType::Postgres, "SELECT 1 AS setval"),
        (DatabaseType::Postgres, "SELECT currval('s'), lastval()"),
        (DatabaseType::Postgres, "SELECT * FROM pg_stat_activity"),
        (DatabaseType::Postgres, "SELECT pg_advisory_xact_lock(1)"),
        (
            DatabaseType::Postgres,
            "SELECT pg_size_pretty(pg_relation_size('t'))",
        ),
        (
            DatabaseType::Postgres,
            "SELECT schedule, http_post FROM jobs",
        ),
        (DatabaseType::Postgres, "SELECT schedule('x')"),
        (
            DatabaseType::Postgres,
            "SELECT * FROM crosstab('SELECT a, b, c FROM t', $$VALUES ('x')$$) AS c(a int)",
        ),
        (
            DatabaseType::Postgres,
            "SELECT query_to_xml('SELECT ''it'' FROM t', true, true, '')",
        ),
        (DatabaseType::MySql, "SELECT IF(a = 1, 2, 3) FROM t"),
        (DatabaseType::MySql, "SELECT kill FROM t"),
        (DatabaseType::Oracle, "SELECT nextval FROM t"),
        (DatabaseType::ClickHouse, "SELECT executable FROM t"),
    ] {
        let c = classify_select_only_for(db, sql);
        assert!(c.select_only, "{db:?}: {sql}: {:?}", c.reason);
    }
    // Text whose engine is unknown is judged as T-SQL too, where some of
    // these are reserved. Only the statement shape is refused there.
    for sql in [
        "SELECT open, close, low FROM prices WHERE open > 1 AND close BETWEEN 1 AND 2",
        "SELECT kill, 1 AS shutdown FROM t",
        "SELECT IF(a, b, c), CASE WHEN a THEN IF(b, 1, 2) END FROM t",
    ] {
        let c = classify_select_only(sql);
        assert!(c.select_only, "{sql}: {:?}", c.reason);
    }
    assert!(!classify_select_only("SELECT 1 KILL 53").select_only);
    assert!(!classify_select_only("SELECT 1 SHUTDOWN").select_only);
}

/// The team server runs a lone `SET` outside the read-only transaction, so
/// nothing that could call a function may count as one.
#[test]
fn only_a_set_that_calls_nothing_is_a_session_set_batch() {
    use crate::query::safety::is_session_set_batch as lone;
    use DatabaseType::{MySql, Postgres, SqlServer};
    assert!(lone(Postgres, "SET search_path = app, public"));
    assert!(lone(Postgres, "SET a.b = '1'; SET c.d = '2';"));
    for (engine, sql) in [
        (Postgres, "SET a.b = '1'; SELECT add_note()"),
        (Postgres, "SET a.b = '1'; DELETE FROM t"),
        (Postgres, "SET a.b = add_note()"),
        (Postgres, "SELECT 1"),
        (Postgres, ""),
        (MySql, "SET @x = add_note()"),
        (MySql, "SET @x = 1"),
        (SqlServer, "SET NOCOUNT ON"),
    ] {
        assert!(!lone(engine, sql), "{sql}");
    }
}

/// SQL Server reads `$.` as an amount of money, so the word after it starts
/// a statement and is not a column of anything.
#[test]
fn a_verb_after_a_currency_sign_or_a_number_is_still_a_verb() {
    for value in [
        "$.",
        "\u{20ac}.",
        "\u{a3}.",
        "\u{a5}.",
        "$",
        "\u{20ac}",
        "$1.",
        "$ .",
        "-$.",
        "1.",
        "0x.",
        ".5",
        ".5.",
        "1e5.",
        "@a.",
    ] {
        for verb in [
            "KILL 32000",
            "RECONFIGURE",
            "WAITFOR DELAY '1'",
            "DISABLE TRIGGER ALL ON ALL SERVER",
            "ENABLE TRIGGER a ON b",
            "ADD SIGNATURE TO a BY CERTIFICATE b",
            "DELETE t",
            "DBCC FREEPROCCACHE",
        ] {
            let text = format!("SELECT {value}{verb}");
            assert!(
                !classify_select_only_for(DatabaseType::SqlServer, &text).select_only,
                "{text}"
            );
            // `@a.kill` is a name wherever a variable is one.
            if value != "@a." {
                assert!(!classify_select_only(&text).select_only, "unknown: {text}");
            }
        }
    }
    // A column of that name has to be written in brackets there.
    for text in ["SELECT t.[kill], t.[close] FROM t", "SELECT $1.5, $ AS a"] {
        let found = classify_select_only_for(DatabaseType::SqlServer, text);
        assert!(found.select_only, "{text}: {:?}", found.reason);
    }
    for text in [
        "SELECT t.kill, t.shutdown FROM t",
        "SELECT a.disable FROM a",
    ] {
        let found = classify_select_only(text);
        assert!(found.select_only, "{text}: {:?}", found.reason);
        assert!(classify_select_only_for(DatabaseType::Postgres, text).select_only);
    }
}

/// `IF` and `PRINT` read as long as everything with them does.
#[test]
fn a_condition_around_reads_is_a_read_on_sql_server() {
    let on = |text: &str| classify_select_only_for(DatabaseType::SqlServer, text);
    for text in [
        "IF EXISTS (SELECT 1 FROM t) SELECT 1 ELSE SELECT 0",
        "IF 1 = 1 SELECT 1; ELSE SELECT 0",
        "IF 1 = 1 PRINT 'x'",
        "SELECT 1 IF 1 = 1 SELECT 2",
        "PRINT 'x' SELECT 1",
        "PRINT 'x'",
    ] {
        assert!(on(text).select_only, "{text}: {:?}", on(text).reason);
    }
    for text in [
        "IF 1 = 1 DELETE t",
        "IF 1 = 1 KILL 32000",
        "IF 1 = 1 SELECT 1 ELSE EXEC p",
        "IF 1 = 1 SELECT 1 INTO x",
        "WHILE 1 = 1 SELECT 1",
        "PRINT 'x' TRUNCATE TABLE t",
        "PRINT 'x' KILL 32000",
        "PRINT 'x' WAITFOR DELAY '1'",
        "ELSE p",
        "IF 1 = 1 p",
    ] {
        assert!(!on(text).select_only, "{text}");
    }
    assert!(!classify_select_only_for(DatabaseType::Postgres, "PRINT 'x'").select_only);
}

#[test]
fn functions_that_reach_other_servers_or_the_scheduler_are_refused() {
    let on = |text: &str| classify_select_only_for(DatabaseType::Postgres, text).select_only;
    for text in [
        "SELECT run_command_on_workers('DROP TABLE t')",
        "SELECT run_command_on_shards('t', 'DROP TABLE %s')",
        "SELECT aws_lambda.invoke('x', '{}')",
        "SELECT * FROM aws_s3.query_export_to_s3('SELECT 1', 'x')",
        "SELECT aws_s3.table_import_from_s3('t', '', '', 'x')",
        "SELECT cron.schedule('a', 'b')",
        "SELECT cron.schedule_in_database('a', 'b', 'c', 'd')",
        "SET search_path = cron; SELECT schedule('a', 'b', 'c')",
        "SELECT unschedule(1)",
        "SELECT invoke('x', '{}')",
    ] {
        assert!(!on(text), "{text}");
    }
    for text in [
        "SELECT schedule, invoke FROM t",
        "SELECT ops.schedule(1)",
        "SELECT * FROM cron.job",
        "SELECT query_to_xml('SELECT 1', true, true, '')",
        "SELECT * FROM crosstab('SELECT 1, 2, 3') AS t(a int, b int)",
    ] {
        assert!(on(text), "{text}");
    }
}

/// The check itself must not be slow on a run of punctuation.
#[test]
fn no_run_of_punctuation_takes_quadratic_time_to_judge() {
    const MARKS: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~ \na1x";
    let mut pieces: Vec<String> = MARKS.chars().map(String::from).collect();
    for a in MARKS.chars() {
        pieces.extend(MARKS.chars().filter(|b| *b > a).map(|b| format!("{a}{b}")));
    }
    let best = |db, piece: &str, bytes: usize, runs: usize| {
        let text = piece.repeat(bytes / piece.len());
        (0..runs)
            .map(|_| {
                let started = std::time::Instant::now();
                std::hint::black_box(classify_select_only_for(db, &text));
                started.elapsed()
            })
            .min()
            .unwrap()
    };
    std::thread::scope(|scope| {
        for db in [
            DatabaseType::Sqlite,
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::CockroachDb,
            DatabaseType::Redshift,
            DatabaseType::MySql,
            DatabaseType::DuckDb,
            DatabaseType::ClickHouse,
            DatabaseType::Oracle,
            DatabaseType::Snowflake,
            DatabaseType::BigQuery,
            DatabaseType::Databricks,
            DatabaseType::Kusto,
            DatabaseType::Lance,
        ] {
            let pieces = &pieces;
            scope.spawn(move || {
                for piece in pieces {
                    let slow = |runs| best(db, piece, 2048, runs).as_millis() >= 8;
                    if !slow(1) || !slow(3) {
                        continue;
                    }
                    let small = best(db, piece, 8 * 1024, 3);
                    let large = best(db, piece, 32 * 1024, 3);
                    assert!(
                        large.as_millis() < 250 || large < small * 12,
                        "{db:?} {piece:?}: 8 KB {small:?}, 32 KB {large:?}"
                    );
                }
            });
        }
    });
}

/// Service Broker's verbs are not reserved, so they can follow anything a
/// column alias cannot.
#[test]
fn service_broker_verbs_are_refused_and_columns_of_the_name_are_not() {
    let on = |text: &str| classify_select_only_for(DatabaseType::SqlServer, text).select_only;
    for text in [
        "SELECT 1 FROM t WHERE a = 1 RECEIVE * FROM q",
        "SELECT 1 FROM t WHERE a = 1 RECEIVE TOP (1) a, b FROM q",
        "PRINT 'x' RECEIVE message_body FROM q",
        "PRINT 'x' RECEIVE @a = message_body FROM q",
        "IF 1 = 1 RECEIVE CAST(message_body AS xml) FROM q",
        "IF 1 = 1 SEND ON CONVERSATION @h ('x')",
        "PRINT 'x' MOVE CONVERSATION @h TO @g",
        "PRINT 'x' GET CONVERSATION GROUP @g FROM q",
        "PRINT 'x' DISABLE TRIGGER a ON b",
    ] {
        assert!(!on(text), "{text}");
    }
    for text in [
        "SELECT receive, send, move, get FROM t",
        "SELECT receive * 2, a receive FROM t",
        "SELECT a FROM t send ON 1 = 1",
        "SELECT t.receive FROM t receive WHERE receive = 1",
    ] {
        assert!(on(text), "{text}");
    }
}

/// Every character SQL Server 2022 was seen to run `KILL` right after: as
/// space (`SELECT 1␠KILL`) and as a currency sign (`SELECT $KILL`,
/// `SELECT $.KILL`).
#[test]
fn every_space_and_currency_sign_of_sql_server_is_known() {
    let spaces = "\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}\u{8}\u{9}\u{a}\u{b}\u{c}\u{d}\u{e}\u{f}\u{10}\u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}\u{18}\u{19}\u{1a}\u{1b}\u{1c}\u{1d}\u{1e}\u{1f}\u{20}\u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{200b}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}";
    let signs = "\u{5c}\u{a2}\u{a3}\u{a4}\u{a5}\u{9f2}\u{9f3}\u{e3f}\u{17db}\u{20a0}\u{20a1}\u{20a2}\u{20a3}\u{20a4}\u{20a5}\u{20a6}\u{20a7}\u{20a8}\u{20a9}\u{20aa}\u{20ab}\u{20ac}\u{20ad}\u{20ae}\u{20af}\u{20b0}\u{20b1}\u{fdfc}\u{fe69}\u{ff04}\u{ffe0}\u{ffe1}\u{ffe5}\u{ffe6}";
    let spaced = spaces.chars().flat_map(|c| {
        [
            format!("SELECT 1{c}KILL 32000"),
            format!("SELECT 1 AS a KILL{c}32000"),
        ]
    });
    let signed = signs
        .chars()
        .flat_map(|c| ["", ".", "1", "1."].map(|n| format!("SELECT {c}{n}KILL 32000")));
    for text in spaced.chain(signed) {
        assert!(
            !classify_select_only_for(DatabaseType::SqlServer, &text).select_only,
            "{text:?}"
        );
        assert!(
            !classify_select_only(&text).select_only,
            "unknown: {text:?}"
        );
    }
}

/// These words are reserved on SQL Server only; elsewhere they are columns.
#[test]
fn verbs_of_sql_server_are_ordinary_columns_on_every_other_engine() {
    for db in DatabaseType::ALL {
        // Redis, Kusto and the document stores have no SQL to read.
        let sql_server = db.connection_kind() == sqlly_core::ConnectionKind::Tds;
        if sql_server || !db.speaks_sql() {
            continue;
        }
        for text in [
            "SELECT open, high, low, close FROM prices",
            "SELECT load, save, dump, kill FROM t",
            "SELECT t.open, t.close, t.load, t.save, t.dump, t.kill FROM t",
            "SELECT open + close AS load FROM t WHERE kill = 1 ORDER BY close",
            "SELECT SUM(receive), receive + 1 FROM t",
        ] {
            let found = classify_select_only_for(db, text);
            assert!(found.select_only, "{db:?}: {text}: {:?}", found.reason);
        }
    }
    assert!(
        !classify_select_only_for(DatabaseType::SqlServer, "SELECT open, close FROM t").select_only
    );
    for db in [DatabaseType::Lance, DatabaseType::LanceDb] {
        assert!(!classify_select_only_for(db, "SELECT 1 KILL 32000").select_only);
        assert!(!classify_select_only_for(db, "SELECT $.KILL 32000").select_only);
    }
}

#[test]
fn conversation_and_classification_statements_are_refused_in_every_form() {
    let on = |text: &str| classify_select_only_for(DatabaseType::SqlServer, text).select_only;
    for before in [
        "SELECT 1 a ",
        "SELECT 1 a WHERE 1 = 1 ",
        "IF (SELECT 1)=1 ",
        "IF 1 = 1 SELECT 1 a ELSE ",
        "PRINT 'x' ",
        "SELECT * FROM t ",
        "SET NOCOUNT ON ",
        "SELECT @from ",
        "SELECT $.",
        "SELECT $-",
        "SELECT $1,",
        // The number `1e`, then the word.
        "SELECT 1e",
        "SELECT 1",
        "SELECT 1 [where] ",
    ] {
        for statement in [
            "END CONVERSATION @h",
            "DISABLE TRIGGER a ON b",
            "ENABLE TRIGGER a ON b",
            "END CONVERSATION(@h)",
            "END CONVERSATION '1'",
            "END CONVERSATION N'1' WITH CLEANUP",
            "END CONVERSATION NULL",
            "ADD SENSITIVITY CLASSIFICATION TO dbo.t.c WITH (LABEL = 'x')",
            "RECEIVE * FROM q",
            "RECEIVE -1 x FROM q",
            "RECEIVE +1 x FROM q",
            "RECEIVE ~1 x, * FROM q",
            "RECEIVE $1 x FROM q",
            "RECEIVE \u{20ac} x FROM q",
            "RECEIVE .5 x FROM q",
            "RECEIVE NULL x FROM q",
            "RECEIVE LEFT('a', 1) x FROM q",
            "RECEIVE CASE WHEN 1 = 1 THEN 1 END x FROM q",
            "RECEIVE CONVERT(xml, message_body) FROM q",
            "RECEIVE CURRENT_TIMESTAMP x FROM q",
            "RECEIVE [from] FROM q",
            "RECEIVE @x = 1 FROM q",
        ] {
            assert!(!on(&format!("{before}{statement}")), "{before}{statement}");
        }
    }
    for text in [
        "SELECT SUM(receive), MAX(t.receive) FROM t",
        "SELECT * FROM a JOIN receive r ON r.x = a.x",
        "SELECT * FROM receive r",
        "SELECT 1 AS receive, receive * 2, receive - 1 FROM t WHERE receive + 1 > 0",
        "SELECT a receive FROM t receive LEFT JOIN u ON receive.a = u.a",
        "SELECT CASE WHEN a = 1 THEN receive END conversation, 2 FROM t",
        "SELECT CASE a WHEN 1 THEN 2 END conversation",
    ] {
        assert!(on(text), "{text}");
    }
}

#[test]
fn functions_that_change_a_citus_cluster_are_refused() {
    for call in [
        "master_run_on_worker(ARRAY['a'], ARRAY[1], ARRAY['x'], true)",
        "citus_add_node('h', 1)",
        "pg_catalog.citus_add_node('h', 1)",
        "citus_remove_node('h', 1)",
        "citus_disable_node('h', 1)",
        "master_add_node('h', 1)",
        "master_remove_node('h', 1)",
        "start_metadata_sync_to_node('h', 1)",
        "citus_move_shard_placement(1, 'a', 1, 'b', 1)",
        "rebalance_table_shards()",
        "create_distributed_table('t', 'a')",
        "undistribute_table('t')",
    ] {
        let text = format!("SELECT {call}");
        assert!(
            !classify_select_only_for(DatabaseType::Postgres, &text).select_only,
            "{text}"
        );
    }
    for text in [
        "SELECT * FROM citus_get_active_worker_nodes()",
        "SELECT citus_version()",
    ] {
        assert!(classify_select_only_for(DatabaseType::Postgres, text).select_only);
    }
}

/// Every finding names its line, which must not mean counting from the top.
#[test]
fn many_findings_are_judged_in_proportion_to_the_text() {
    for db in [DatabaseType::Kusto, DatabaseType::Snowflake] {
        let best = |bytes: usize| {
            let text = ";.".repeat(bytes / 2);
            (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::hint::black_box(classify_select_only_for(db, &text));
                    started.elapsed()
                })
                .min()
                .unwrap()
        };
        let (small, large) = (best(64 * 1024), best(256 * 1024));
        assert!(
            large.as_millis() < 250 || large < small * 10,
            "{db:?}: 64 KB {small:?}, 256 KB {large:?}"
        );
    }
}

/// `--` needs a space to be a comment on MySQL and MariaDB, and nowhere else.
/// ClickHouse and BigQuery share other parts of the MySQL dialect.
#[test]
fn two_minus_signs_are_read_as_the_engine_reads_them() {
    let refused = |db: DatabaseType, sql: &str| {
        let mut p = profile(db);
        p.require_approved_changes = true;
        check_connection_policy_for(&p, sql).is_err()
    };
    for db in [DatabaseType::MySql, DatabaseType::MariaDb] {
        for sql in [
            "SELECT 5--1; DELETE FROM t WHERE id = 1",
            "--DELETE FROM a; DELETE FROM t WHERE id = 1",
            "SELECT 5 # x\n; DELETE FROM t WHERE id = 1",
            "SELECT 5 /*! ; DELETE FROM t WHERE id = 1 */",
        ] {
            assert!(refused(db, sql), "{db:?}: {sql}");
        }
        assert!(!refused(db, "SELECT 5 -- 1; DELETE FROM t"), "{db:?}");
        assert!(!refused(db, "SELECT 5--1"), "{db:?}");
    }
    for db in [DatabaseType::ClickHouse, DatabaseType::BigQuery] {
        for sql in ["SELECT 5--1; DELETE FROM t", "--DELETE FROM a;\nSELECT 5"] {
            assert!(!refused(db, sql), "{db:?}: a comment: {sql}");
        }
        for sql in [
            "SELECT 5--1\n; DELETE FROM t WHERE id = 1",
            "--SELECT 1;\nDELETE FROM t WHERE id = 1",
        ] {
            assert!(refused(db, sql), "{db:?}: {sql}");
        }
    }
    // Not known: every reading counts.
    let any = "SELECT 5--1; DELETE FROM t WHERE id = 1";
    assert!(!classify_select_only(any).select_only);
}

/// Each assignment of a `SET` counts, whatever the texts and names before it
/// contain.
#[test]
fn every_assignment_of_a_set_is_judged() {
    use crate::query::safety::acts_beyond_session as acts;
    for db in [DatabaseType::MySql, DatabaseType::MariaDb] {
        for before in [
            r"@x = 'it\'s'",
            r"@x = 'it''s'",
            r#"@x = "it\"s""#,
            "@x = \"it's\"",
            "@`it's` = 1",
            "@x = 'a, b'",
            "@x = 1",
        ] {
            for more in [
                "GLOBAL max_connections = 5",
                "@@GLOBAL.read_only = 0",
                "PERSIST max_connections = 5",
            ] {
                let sql = format!("SET {before}, {more}");
                assert!(acts(db, &sql), "{db:?}: {sql}");
                assert!(!classify_select_only_for(db, &sql).select_only, "{sql}");
            }
            let sql = format!("SET {before}, @y = 'a, b'");
            assert!(classify_select_only_for(db, &sql).select_only, "{sql}");
        }
        assert!(!acts(db, "SET @x = 'it''s', @y = 'a, b'"));
        // A server can be set to read a backslash as a plain character. The
        // text ends elsewhere then, and the form is none of the known ones.
        assert!(acts(db, r"SET @x = 'it\'s', @y = 'a, b'"));
    }
}

/// What only steers the session is told from what acts, alone and together.
#[test]
fn steering_the_session_is_no_change() {
    use crate::query::safety::acts_beyond_session as acts;
    use DatabaseType as D;
    for (db, sql) in [
        (D::SqlServer, "USE sales"),
        (D::SqlServer, "USE sales; SELECT 1"),
        (D::SqlServer, "SET NOCOUNT ON"),
        (D::SqlServer, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        (D::SqlServer, "SET IDENTITY_INSERT t ON"),
        (D::SqlServer, "BEGIN TRAN"),
        (D::SqlServer, "COMMIT"),
        (D::SqlServer, "COMMIT TRANSACTION month_end;"),
        (D::SqlServer, "ROLLBACK"),
        (D::SqlServer, "ROLLBACK\nGO\nSELECT 1"),
        (D::Postgres, "SET search_path TO sales"),
        (D::Postgres, "SET ROLE reader"),
        (D::Postgres, "BEGIN; SELECT 1; ROLLBACK"),
        (D::Postgres, "ROLLBACK TO SAVEPOINT s; -- back"),
        (D::MySql, "SET @x = 1"),
        (
            D::MySql,
            "SET @x = 1, SESSION sql_safe_updates = 0, @y := 'a'",
        ),
        (D::MySql, "SET @@SESSION.sql_mode = ''"),
        (D::SqlServer, "SET @x = N'a'"),
        (D::SqlServer, "SET @x = 1.5e3"),
        (D::SqlServer, "SET NOCOUNT ON\nSELECT a FROM t"),
        (D::SqlServer, "SET NOCOUNT ON\nSET XACT_ABORT ON\nSELECT 1"),
        (D::SqlServer, "SET STATISTICS IO, TIME ON; SELECT 1"),
        (D::SqlServer, "SET ANSI_NULLS, ANSI_WARNINGS ON"),
        (D::SqlServer, "SET LOCK_TIMEOUT -1"),
        (D::Postgres, "SET TIME ZONE 'UTC'"),
        (D::SqlServer, "USE [my sales]"),
        (D::SqlServer, "SET IDENTITY_INSERT [dbo].[t] OFF"),
        (D::SqlServer, "SET IDENTITY_INSERT dbo.t ON"),
        (D::Postgres, "SET search_path = sales, public"),
        (D::Postgres, "SET LOCAL lock_timeout = -1"),
        (
            D::Postgres,
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED, READ ONLY",
        ),
        (D::MySql, "SET SESSION sql_mode = ''"),
        (D::MySql, "START TRANSACTION"),
        (D::MySql, "ROLLBACK"),
        (D::Oracle, "COMMIT"),
        (D::Oracle, "ROLLBACK"),
        (D::Sqlite, "ROLLBACK;"),
        (D::Snowflake, "ROLLBACK"),
        (D::Snowflake, "USE WAREHOUSE w"),
        (D::Postgres, "-- nothing"),
        (D::Postgres, "SELECT 1"),
        (D::Postgres, "SAVEPOINT s"),
        (D::Postgres, "SHOW search_path"),
        (D::Postgres, "VALUES (1, 'a'), (2, NULL)"),
        (D::Postgres, "TABLE sales.orders"),
        (D::MySql, "SHOW TABLES"),
        (D::MySql, "SHOW CREATE TABLE t"),
        (D::MySql, "DESCRIBE t"),
        (D::MySql, "DESC sales.t"),
        (D::Snowflake, "DESCRIBE TABLE t"),
        (D::AnalysisServices, "EVALUATE Sales"),
        (
            D::AnalysisServices,
            "DEFINE MEASURE Sales[M] = 1 EVALUATE ROW(\"M\", [M])",
        ),
    ] {
        assert!(!acts(db, sql), "{db:?}: {sql}");
    }
    for (db, sql) in [
        (D::AnalysisServices, "DROP TABLE t"),
        (D::AnalysisServices, "SET x = 1"),
        (D::SqlServer, "USE sales; DROP TABLE t"),
        (D::SqlServer, "USE sales DROP TABLE t"),
        (D::SqlServer, "SET NOCOUNT ON EXEC close_month"),
        (D::SqlServer, "SET NOCOUNT ON KILL 53"),
        (D::SqlServer, "ROLLBACK DROP TABLE t"),
        (D::SqlServer, "COMMIT; ALTER TABLE t ADD c int"),
        (D::Postgres, "BEGIN; DROP TABLE t; COMMIT"),
        (D::Postgres, "ALTER SYSTEM SET work_mem = '1GB'"),
        (D::MySql, "SET GLOBAL max_connections = 5"),
        (D::MySql, "SET @@GLOBAL.max_connections = 5"),
        (D::MySql, "SET @x = 1, GLOBAL max_connections = 5"),
        (D::MySql, "SET PERSIST max_connections = 5"),
        (D::MySql, "SET PERSIST_ONLY max_connections = 5"),
        (D::MySql, "SET PASSWORD = 'x'"),
        (D::MySql, "ROLLBACK; CALL close_month()"),
        (D::Oracle, "BEGIN close_month; END;"),
        (D::Sqlite, "ROLLBACK; DROP TABLE t"),
        (D::Snowflake, "USE ROLE r; DROP TABLE t"),
        (D::SqlServer, "COMMIT DROP TABLE t"),
        (D::SqlServer, "SET NOCOUNT ON END CONVERSATION @h"),
        (D::SqlServer, "SET @x = 1 END CONVERSATION @h"),
        (D::SqlServer, "SET @x = 1COMMIT"),
        (D::SqlServer, "USE sales END CONVERSATION @h"),
        (D::SqlServer, "COMMIT TRAN END CONVERSATION @h"),
        (D::Snowflake, "SET x = (SELECT 1)"),
        (D::MySql, "SET `password` = 'x'"),
        (
            D::MariaDb,
            "SET STATEMENT max_statement_time = 1 FOR REPLACE INTO t VALUES (1)",
        ),
        (
            D::MariaDb,
            "SET STATEMENT max_statement_time = 1 FOR RENAME TABLE t TO u",
        ),
        (
            D::MariaDb,
            "SET STATEMENT max_statement_time = 1 FOR CALL close_month",
        ),
        (D::MySql, "SET PASSWORD FOR someone = 'x'"),
        (D::MySql, "SET @x = 1, PASSWORD = 'x'"),
        (D::MySql, "SET DEFAULT ROLE reader TO someone"),
        (D::Databricks, "SET TAG ON TABLE t cost = low"),
        (D::Databricks, "SET TAG ON TABLE t"),
        (D::CockroachDb, "SET CLUSTER SETTING a.b = 1"),
        (D::Kusto, ".set-or-replace t <| other"),
        (D::Kusto, ".set-or-append t <| other"),
        (D::SqlServer, "SET @x = dbo.f()"),
        (D::MySql, "SET @x = f()"),
        (D::MySql, "SET @x = 1, @y = f()"),
        (D::SqlServer, "SET NOCOUNT ON\nSET @x = dbo.f()\nSELECT 1"),
        (D::MySql, "DESC ANALYZE DELETE FROM t"),
        (D::Postgres, "EXPLAIN ANALYZE DELETE FROM t"),
        (D::Postgres, "VALUES (f())"),
        (D::Postgres, "SAVEPOINT s; DROP TABLE t"),
        (D::MySql, "SHOW TABLES; DROP TABLE t"),
        (D::MySql, "TABLE t INTO OUTFILE 'x'"),
    ] {
        assert!(acts(db, sql), "{db:?}: {sql}");
    }
}
