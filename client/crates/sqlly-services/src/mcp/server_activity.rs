//! Live server health & slow-query snapshot (`inspect_server_activity`).
//!
//! Supplies strictly read-only, dialect-specific diagnostic queries for active
//! sessions, lock/blocking chains, slow-query summaries, and connection/pool
//! counters, plus Markdown report rendering. Pure data and formatting — safe on
//! both native and `wasm32` targets.

use serde::{Deserialize, Serialize};
use sqlly_lang::sqlmodel::DatabaseType;

/// Dialect-specific, strictly read-only diagnostic queries for one engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerActivityQueries {
    pub active_queries_sql: Option<&'static str>,
    pub lock_waits_sql: Option<&'static str>,
    pub slow_queries_sql: Option<&'static str>,
    pub pool_stats_sql: Option<&'static str>,
    pub engine_note: Option<&'static str>,
}

/// Captured server activity snapshot returned by `inspect_server_activity`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerActivityReport {
    pub connection: String,
    pub engine: String,
    pub captured_at: String,
    pub active_queries: Vec<serde_json::Value>,
    pub lock_waits: Vec<serde_json::Value>,
    pub slow_queries: Vec<serde_json::Value>,
    pub pool_stats: Vec<serde_json::Value>,
    pub notes: Vec<String>,
}

const PG_ACTIVE_QUERIES: &str = "\
SELECT pid, usename AS username, datname AS database_name, state, \
wait_event_type, wait_event, \
ROUND(EXTRACT(EPOCH FROM (clock_timestamp() - query_start)) * 1000)::bigint AS elapsed_ms, \
LEFT(query, 300) AS query \
FROM pg_stat_activity \
WHERE state <> 'idle' AND pid <> pg_backend_pid() \
ORDER BY query_start ASC \
LIMIT 50";

const PG_LOCK_WAITS: &str = "\
SELECT blocked.pid AS blocked_pid, \
blocked_act.usename AS blocked_user, \
blocking.pid AS blocking_pid, \
blocking_act.usename AS blocking_user, \
blocked.locktype, \
blocked.mode AS blocked_mode, \
LEFT(blocked_act.query, 300) AS blocked_query, \
LEFT(blocking_act.query, 300) AS blocking_query \
FROM pg_locks blocked \
JOIN pg_stat_activity blocked_act ON blocked_act.pid = blocked.pid \
JOIN pg_locks blocking ON blocking.locktype = blocked.locktype \
  AND blocking.database IS NOT DISTINCT FROM blocked.database \
  AND blocking.relation IS NOT DISTINCT FROM blocked.relation \
  AND blocking.page IS NOT DISTINCT FROM blocked.page \
  AND blocking.tuple IS NOT DISTINCT FROM blocked.tuple \
  AND blocking.virtualxid IS NOT DISTINCT FROM blocked.virtualxid \
  AND blocking.transactionid IS NOT DISTINCT FROM blocked.transactionid \
  AND blocking.classid IS NOT DISTINCT FROM blocked.classid \
  AND blocking.objid IS NOT DISTINCT FROM blocked.objid \
  AND blocking.objsubid IS NOT DISTINCT FROM blocked.objsubid \
  AND blocking.pid <> blocked.pid \
JOIN pg_stat_activity blocking_act ON blocking_act.pid = blocking.pid \
WHERE NOT blocked.granted AND blocking.granted \
LIMIT 50";

const PG_SLOW_QUERIES: &str = "\
SELECT queryid, calls, \
ROUND(total_exec_time::numeric, 2) AS total_ms, \
ROUND(mean_exec_time::numeric, 2) AS mean_ms, \
rows, LEFT(query, 300) AS query \
FROM pg_stat_statements \
ORDER BY mean_exec_time DESC \
LIMIT 20";

const PG_POOL_STATS: &str = "\
SELECT COALESCE(state, 'background') AS state, \
COUNT(*) AS connections, \
(SELECT setting::int FROM pg_settings WHERE name = 'max_connections') AS max_connections \
FROM pg_stat_activity \
GROUP BY state \
ORDER BY connections DESC";

const MSSQL_ACTIVE_QUERIES: &str = "\
SELECT TOP 50 r.session_id, s.login_name, DB_NAME(r.database_id) AS database_name, \
r.status, r.command, r.wait_type, r.wait_time AS wait_time_ms, \
r.total_elapsed_time AS elapsed_ms, r.blocking_session_id, \
LEFT(t.text, 300) AS query \
FROM sys.dm_exec_requests r \
JOIN sys.dm_exec_sessions s ON s.session_id = r.session_id \
OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) t \
WHERE r.session_id <> @@SPID \
ORDER BY r.total_elapsed_time DESC";

const MSSQL_LOCK_WAITS: &str = "\
SELECT TOP 50 r.session_id AS blocked_session_id, \
s.login_name AS blocked_login, \
r.blocking_session_id, \
bs.login_name AS blocking_login, \
r.wait_type, r.wait_time AS wait_time_ms, \
LEFT(bt.text, 300) AS blocked_query \
FROM sys.dm_exec_requests r \
JOIN sys.dm_exec_sessions s ON s.session_id = r.session_id \
LEFT JOIN sys.dm_exec_sessions bs ON bs.session_id = r.blocking_session_id \
OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) bt \
WHERE r.blocking_session_id <> 0 \
ORDER BY r.wait_time DESC";

const MSSQL_SLOW_QUERIES: &str = "\
SELECT TOP 20 qs.execution_count AS calls, \
CAST(qs.total_elapsed_time / 1000.0 AS DECIMAL(18, 2)) AS total_ms, \
CAST((qs.total_elapsed_time / NULLIF(qs.execution_count, 0)) / 1000.0 AS DECIMAL(18, 2)) AS mean_ms, \
qs.total_logical_reads, \
LEFT(t.text, 300) AS query \
FROM sys.dm_exec_query_stats qs \
CROSS APPLY sys.dm_exec_sql_text(qs.sql_handle) t \
ORDER BY mean_ms DESC";

const MSSQL_POOL_STATS: &str = "\
SELECT status, COUNT(*) AS session_count \
FROM sys.dm_exec_sessions \
WHERE is_user_process = 1 \
GROUP BY status \
ORDER BY session_count DESC";

const MYSQL_ACTIVE_QUERIES: &str = "\
SELECT ID AS session_id, USER AS username, HOST, DB AS database_name, \
COMMAND, TIME AS elapsed_sec, STATE, LEFT(INFO, 300) AS query \
FROM INFORMATION_SCHEMA.PROCESSLIST \
WHERE COMMAND <> 'Sleep' AND ID <> CONNECTION_ID() \
ORDER BY TIME DESC \
LIMIT 50";

const MYSQL_LOCK_WAITS: &str = "\
SELECT w.REQUESTING_ENGINE_TRANSACTION_ID AS waiting_trx_id, \
w.BLOCKING_ENGINE_TRANSACTION_ID AS blocking_trx_id, \
r.trx_mysql_thread_id AS waiting_thread, \
b.trx_mysql_thread_id AS blocking_thread, \
LEFT(r.trx_query, 300) AS waiting_query, \
LEFT(b.trx_query, 300) AS blocking_query \
FROM performance_schema.data_lock_waits w \
JOIN INFORMATION_SCHEMA.INNODB_TRX r ON r.trx_id = w.REQUESTING_ENGINE_TRANSACTION_ID \
JOIN INFORMATION_SCHEMA.INNODB_TRX b ON b.trx_id = w.BLOCKING_ENGINE_TRANSACTION_ID \
LIMIT 50";

const MYSQL_SLOW_QUERIES: &str = "\
SELECT SCHEMA_NAME, COUNT_STAR AS calls, \
ROUND(SUM_TIMER_WAIT / 1000000000, 2) AS total_ms, \
ROUND(AVG_TIMER_WAIT / 1000000000, 2) AS mean_ms, \
LEFT(DIGEST_TEXT, 300) AS query \
FROM performance_schema.events_statements_summary_by_digest \
WHERE DIGEST_TEXT IS NOT NULL \
ORDER BY AVG_TIMER_WAIT DESC \
LIMIT 20";

const MYSQL_POOL_STATS: &str = "\
SELECT VARIABLE_NAME, VARIABLE_VALUE \
FROM performance_schema.global_status \
WHERE VARIABLE_NAME LIKE 'Threads_%' \
ORDER BY VARIABLE_NAME";

const CLICKHOUSE_ACTIVE_QUERIES: &str = "\
SELECT query_id, user, current_database AS database_name, \
ROUND(elapsed * 1000, 2) AS elapsed_ms, \
read_rows, memory_usage, substring(query, 1, 300) AS query \
FROM system.processes \
ORDER BY elapsed DESC \
LIMIT 50";

const CLICKHOUSE_SLOW_QUERIES: &str = "\
SELECT query_id, user, current_database AS database_name, \
query_duration_ms, read_rows, memory_usage, \
substring(query, 1, 300) AS query \
FROM system.query_log \
WHERE type = 'QueryFinish' \
ORDER BY query_duration_ms DESC \
LIMIT 20";

const CLICKHOUSE_POOL_STATS: &str = "\
SELECT metric, value, description \
FROM system.metrics \
WHERE metric IN ('TCPConnection', 'HTTPConnection', 'Query', 'BackgroundPoolTask') \
ORDER BY metric";

const ORACLE_ACTIVE_QUERIES: &str = "\
SELECT s.sid, s.serial#, s.username, s.status, s.blocking_session, \
s.seconds_in_wait, SUBSTR(q.sql_text, 1, 300) AS query \
FROM v$session s \
LEFT JOIN v$sql q ON s.sql_id = q.sql_id \
WHERE s.type = 'USER' AND s.status = 'ACTIVE' \
FETCH FIRST 50 ROWS ONLY";

const ORACLE_LOCK_WAITS: &str = "\
SELECT sid, serial#, username, blocking_session, event, seconds_in_wait \
FROM v$session \
WHERE blocking_session IS NOT NULL \
FETCH FIRST 50 ROWS ONLY";

const ORACLE_SLOW_QUERIES: &str = "\
SELECT sql_id, executions AS calls, \
ROUND(elapsed_time / 1000, 2) AS total_ms, \
ROUND((elapsed_time / GREATEST(executions, 1)) / 1000, 2) AS mean_ms, \
SUBSTR(sql_text, 1, 300) AS query \
FROM v$sql \
WHERE executions > 0 \
ORDER BY mean_ms DESC \
FETCH FIRST 20 ROWS ONLY";

const ORACLE_POOL_STATS: &str = "\
SELECT status, COUNT(*) AS session_count \
FROM v$session \
WHERE type = 'USER' \
GROUP BY status \
ORDER BY session_count DESC";

const SQLITE_POOL_STATS: &str = "\
SELECT 'journal_mode' AS metric, CAST(journal_mode AS TEXT) AS value FROM pragma_journal_mode() \
UNION ALL \
SELECT 'page_count', CAST(page_count AS TEXT) FROM pragma_page_count() \
UNION ALL \
SELECT 'page_size', CAST(page_size AS TEXT) FROM pragma_page_size()";

const DUCKDB_POOL_STATS: &str = "\
SELECT tag, memory_usage_bytes, temporary_storage_bytes \
FROM duckdb_memory() \
ORDER BY memory_usage_bytes DESC";

/// Return strictly read-only server activity diagnostic queries for `db_type`.
pub fn activity_queries_for(db_type: DatabaseType) -> ServerActivityQueries {
    match db_type {
        DatabaseType::Postgres
        | DatabaseType::AmazonAuroraPostgres
        | DatabaseType::AmazonRdsPostgres
        | DatabaseType::AzurePostgresFlexible
        | DatabaseType::CloudSqlPostgres
        | DatabaseType::Neon
        | DatabaseType::Supabase
        | DatabaseType::YugabyteDb
        | DatabaseType::WarehousePg => ServerActivityQueries {
            active_queries_sql: Some(PG_ACTIVE_QUERIES),
            lock_waits_sql: Some(PG_LOCK_WAITS),
            slow_queries_sql: Some(PG_SLOW_QUERIES),
            pool_stats_sql: Some(PG_POOL_STATS),
            engine_note: Some(
                "Slow queries require the pg_stat_statements extension; missing extension errors are handled gracefully.",
            ),
        },
        DatabaseType::CockroachDb => ServerActivityQueries {
            active_queries_sql: Some(PG_ACTIVE_QUERIES),
            lock_waits_sql: Some(PG_LOCK_WAITS),
            slow_queries_sql: Some(PG_SLOW_QUERIES),
            pool_stats_sql: Some(PG_POOL_STATS),
            engine_note: Some(
                "CockroachDB exposes PostgreSQL-compatible pg_stat_activity views; pg_stat_statements may be unavailable.",
            ),
        },
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => ServerActivityQueries {
            active_queries_sql: Some(MSSQL_ACTIVE_QUERIES),
            lock_waits_sql: Some(MSSQL_LOCK_WAITS),
            slow_queries_sql: Some(MSSQL_SLOW_QUERIES),
            pool_stats_sql: Some(MSSQL_POOL_STATS),
            engine_note: Some(
                "Requires VIEW SERVER STATE (or VIEW DATABASE PERFORMANCE STATE on Azure SQL).",
            ),
        },
        DatabaseType::MySql
        | DatabaseType::MariaDb
        | DatabaseType::AmazonAurora
        | DatabaseType::AmazonRds
        | DatabaseType::AzureMySqlFlexible
        | DatabaseType::CloudSqlMySql
        | DatabaseType::PlanetScale
        | DatabaseType::TiDb => ServerActivityQueries {
            active_queries_sql: Some(MYSQL_ACTIVE_QUERIES),
            lock_waits_sql: Some(MYSQL_LOCK_WAITS),
            slow_queries_sql: Some(MYSQL_SLOW_QUERIES),
            pool_stats_sql: Some(MYSQL_POOL_STATS),
            engine_note: Some(
                "Lock waits and slow query digests require performance_schema to be enabled.",
            ),
        },
        DatabaseType::ClickHouse => ServerActivityQueries {
            active_queries_sql: Some(CLICKHOUSE_ACTIVE_QUERIES),
            lock_waits_sql: None,
            slow_queries_sql: Some(CLICKHOUSE_SLOW_QUERIES),
            pool_stats_sql: Some(CLICKHOUSE_POOL_STATS),
            engine_note: Some(
                "ClickHouse does not use row-level lock wait chains; system.query_log must be enabled for slow query history.",
            ),
        },
        DatabaseType::Oracle => ServerActivityQueries {
            active_queries_sql: Some(ORACLE_ACTIVE_QUERIES),
            lock_waits_sql: Some(ORACLE_LOCK_WAITS),
            slow_queries_sql: Some(ORACLE_SLOW_QUERIES),
            pool_stats_sql: Some(ORACLE_POOL_STATS),
            engine_note: Some(
                "Oracle activity views require SELECT privileges on V$SESSION and V$SQL.",
            ),
        },
        DatabaseType::Sqlite | DatabaseType::LibSql => ServerActivityQueries {
            active_queries_sql: None,
            lock_waits_sql: None,
            slow_queries_sql: None,
            pool_stats_sql: Some(SQLITE_POOL_STATS),
            engine_note: Some(
                "SQLite/libSQL is an embedded database without multi-session activity, lock-wait, or slow-query system views.",
            ),
        },
        DatabaseType::DuckDb => ServerActivityQueries {
            active_queries_sql: None,
            lock_waits_sql: None,
            slow_queries_sql: None,
            pool_stats_sql: Some(DUCKDB_POOL_STATS),
            engine_note: Some(
                "DuckDB is an in-process analytical engine without multi-session activity or lock-wait views.",
            ),
        },
        _ => ServerActivityQueries {
            active_queries_sql: None,
            lock_waits_sql: None,
            slow_queries_sql: None,
            pool_stats_sql: None,
            engine_note: Some(
                "Live server activity snapshots are not implemented for this database engine.",
            ),
        },
    }
}

/// The columns that hold what somebody ran.
const QUERY_TEXT: [&str; 4] = ["query", "blocked_query", "blocking_query", "waiting_query"];

/// The columns that say in which database that was. Not every query above can.
const QUERY_DATABASE: [&str; 2] = ["database_name", "schema_name"];

/// The queries above keep this many characters of a text.
const QUERY_TEXT_CHARS: usize = 300;

/// What stands for a query that is not shown.
pub(crate) const QUERY_HELD_BACK: &str = "[not shown because of the MCP table policy]";

/// Leave out the text of queries that `may_show` does not accept: it names
/// tables and quotes values of other people's work. A text that was cut may
/// name more tables than can be seen. `may_show` gets the database of the row,
/// if it has one, and the text. Returns how many were left out.
pub(crate) fn hold_back_queries(
    rows: &mut [serde_json::Value],
    may_show: impl Fn(Option<&str>, &str) -> bool,
) -> usize {
    let mut held_back = 0;
    let is =
        |column: &str, names: &[&str]| names.iter().any(|own| column.eq_ignore_ascii_case(own));
    for row in rows.iter_mut().filter_map(serde_json::Value::as_object_mut) {
        let database = row
            .iter()
            .find(|(column, _)| is(column, &QUERY_DATABASE))
            .and_then(|(_, value)| value.as_str())
            .filter(|name| !name.trim().is_empty() && *name != "NULL")
            .map(str::to_string);
        for (column, value) in row.iter_mut() {
            if !is(column, &QUERY_TEXT) {
                continue;
            }
            let shown = value.as_str().is_some_and(|text| {
                text.trim().is_empty()
                    || (text.chars().count() < QUERY_TEXT_CHARS
                        && may_show(database.as_deref(), text))
            });
            if !shown {
                *value = QUERY_HELD_BACK.into();
                held_back += 1;
            }
        }
    }
    held_back
}

/// Render a [`ServerActivityReport`] as concise GitHub-flavored Markdown.
pub fn format_server_activity_markdown(report: &ServerActivityReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Server Activity: {} ({})\n\n",
        report.connection, report.engine
    ));
    out.push_str(&format!("Captured at: `{}`\n", report.captured_at));

    append_section(&mut out, "Active Queries", &report.active_queries);
    append_section(&mut out, "Lock Waits", &report.lock_waits);
    append_section(&mut out, "Slow Queries", &report.slow_queries);
    append_section(&mut out, "Connection / Pool Stats", &report.pool_stats);

    if !report.notes.is_empty() {
        out.push_str("\n## Notes\n\n");
        for note in &report.notes {
            out.push_str(&format!("- {note}\n"));
        }
    }

    out
}

fn append_section(out: &mut String, title: &str, rows: &[serde_json::Value]) {
    out.push_str(&format!("\n## {title} ({})\n\n", rows.len()));
    if rows.is_empty() {
        out.push_str("_None reported._\n");
        return;
    }

    // Collect union of keys across object rows in deterministic order (first-seen order).
    let mut columns: Vec<String> = Vec::new();
    for row in rows {
        if let Some(obj) = row.as_object() {
            for key in obj.keys() {
                if !columns.iter().any(|existing| existing == key) {
                    columns.push(key.clone());
                }
            }
        }
    }

    if columns.is_empty() {
        for row in rows {
            out.push_str(&format!("- {}\n", format_cell(row)));
        }
        return;
    }

    out.push('|');
    for col in &columns {
        out.push(' ');
        out.push_str(&escape_md_cell(col));
        out.push_str(" |");
    }
    out.push('\n');

    out.push('|');
    for _ in &columns {
        out.push_str(" --- |");
    }
    out.push('\n');

    for row in rows {
        out.push('|');
        for col in &columns {
            let cell = row
                .as_object()
                .and_then(|obj| obj.get(col))
                .map(format_cell)
                .unwrap_or_default();
            out.push(' ');
            out.push_str(&escape_md_cell(&cell));
            out.push_str(" |");
        }
        out.push('\n');
    }
}

fn format_cell(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Null => "NULL".into(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn escape_md_cell(text: &str) -> String {
    text.replace("\r\n", " ")
        .replace(['\n', '\r'], " ")
        .replace('|', "\\|")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every query of an engine that returns somebody's SQL is known to the
    /// table lists by the name of its column.
    #[test]
    fn a_query_outside_the_table_lists_is_not_shown() {
        let row = |column: &str, text: &str| serde_json::json!({ "pid": "7", column: text });
        for column in [
            "query",
            "QUERY",
            "blocked_query",
            "blocking_query",
            "waiting_query",
        ] {
            let long = format!("SELECT 1 {}", " ".repeat(QUERY_TEXT_CHARS));
            let mut rows = vec![
                row(column, "SELECT * FROM orders"),
                row(column, "SELECT * FROM salaries WHERE name = 'Ada'"),
                row(column, &long),
                row(column, ""),
            ];
            let held_back = hold_back_queries(&mut rows, |_, sql| !sql.contains("salaries"));
            assert_eq!(held_back, 2, "{column}");
            assert_eq!(rows[0][column], "SELECT * FROM orders");
            assert_eq!(rows[1][column], QUERY_HELD_BACK);
            assert_eq!(rows[2][column], QUERY_HELD_BACK);
            assert_eq!(rows[1]["pid"], "7");
        }
    }

    #[test]
    fn every_text_that_is_read_has_a_known_column() {
        for engine in DatabaseType::ALL {
            let queries = activity_queries_for(engine);
            for sql in [
                queries.active_queries_sql,
                queries.lock_waits_sql,
                queries.slow_queries_sql,
                queries.pool_stats_sql,
            ]
            .into_iter()
            .flatten()
            {
                // Each text is cut to the same length, then named.
                for (at, _) in sql
                    .match_indices(" 300) AS ")
                    .chain(sql.match_indices(", 300) AS "))
                {
                    let name = sql[at..].split(" AS ").nth(1).unwrap_or_default();
                    let name = name.split([' ', ',']).next().unwrap_or_default();
                    assert!(QUERY_TEXT.contains(&name), "{engine:?}: {name}");
                }
                let texts = ["sql_text", "DIGEST_TEXT", "INFO,", "trx_query", "query,"];
                if texts.iter().any(|own| sql.contains(own)) {
                    assert!(sql.contains("300) AS "), "{engine:?}: {sql}");
                }
            }
        }
    }
    use serde_json::json;
    use sqlly_intel::query::safety::classify_select_only_for;

    #[test]
    fn postgres_and_cockroach_have_all_four_readonly_queries() {
        for db in [DatabaseType::Postgres, DatabaseType::CockroachDb] {
            let q = activity_queries_for(db);
            assert!(q.active_queries_sql.unwrap().contains("pg_stat_activity"));
            assert!(q.lock_waits_sql.unwrap().contains("pg_locks"));
            assert!(q.slow_queries_sql.unwrap().contains("pg_stat_statements"));
            assert!(q.pool_stats_sql.unwrap().contains("max_connections"));
            for sql in [
                q.active_queries_sql.unwrap(),
                q.lock_waits_sql.unwrap(),
                q.slow_queries_sql.unwrap(),
                q.pool_stats_sql.unwrap(),
            ] {
                assert!(
                    classify_select_only_for(db, sql).select_only,
                    "expected read-only SQL for {db:?}: {sql}"
                );
            }
        }
    }

    #[test]
    fn sql_server_and_azure_sql_queries_are_readonly() {
        for db in [DatabaseType::SqlServer, DatabaseType::AzureSqlDatabase] {
            let q = activity_queries_for(db);
            assert!(q.active_queries_sql.unwrap().contains("dm_exec_requests"));
            assert!(
                q.lock_waits_sql
                    .unwrap()
                    .contains("blocking_session_id <> 0")
            );
            assert!(q.slow_queries_sql.unwrap().contains("dm_exec_query_stats"));
            assert!(q.pool_stats_sql.unwrap().contains("dm_exec_sessions"));
            for sql in [
                q.active_queries_sql.unwrap(),
                q.lock_waits_sql.unwrap(),
                q.slow_queries_sql.unwrap(),
                q.pool_stats_sql.unwrap(),
            ] {
                assert!(
                    classify_select_only_for(db, sql).select_only,
                    "expected read-only SQL for {db:?}: {sql}"
                );
            }
        }
    }

    #[test]
    fn mysql_and_mariadb_queries_are_readonly() {
        for db in [DatabaseType::MySql, DatabaseType::MariaDb] {
            let q = activity_queries_for(db);
            assert!(q.active_queries_sql.unwrap().contains("PROCESSLIST"));
            assert!(q.lock_waits_sql.unwrap().contains("data_lock_waits"));
            assert!(
                q.slow_queries_sql
                    .unwrap()
                    .contains("events_statements_summary_by_digest")
            );
            assert!(q.pool_stats_sql.unwrap().contains("Threads_%"));
            for sql in [
                q.active_queries_sql.unwrap(),
                q.lock_waits_sql.unwrap(),
                q.slow_queries_sql.unwrap(),
                q.pool_stats_sql.unwrap(),
            ] {
                assert!(
                    classify_select_only_for(db, sql).select_only,
                    "expected read-only SQL for {db:?}: {sql}"
                );
            }
        }
    }

    #[test]
    fn clickhouse_sqlite_duckdb_and_unsupported_engines_behave_honestly() {
        let ch = activity_queries_for(DatabaseType::ClickHouse);
        assert!(ch.active_queries_sql.unwrap().contains("system.processes"));
        assert!(ch.lock_waits_sql.is_none());
        assert!(ch.slow_queries_sql.unwrap().contains("system.query_log"));
        assert!(ch.pool_stats_sql.unwrap().contains("system.metrics"));

        let sqlite = activity_queries_for(DatabaseType::Sqlite);
        assert!(sqlite.active_queries_sql.is_none());
        assert!(sqlite.pool_stats_sql.is_some());
        assert!(sqlite.engine_note.is_some());

        let duck = activity_queries_for(DatabaseType::DuckDb);
        assert!(duck.pool_stats_sql.unwrap().contains("duckdb_memory"));
        assert!(duck.engine_note.is_some());

        let redis = activity_queries_for(DatabaseType::Redis);
        assert!(redis.active_queries_sql.is_none());
        assert!(redis.pool_stats_sql.is_none());
        assert!(redis.engine_note.is_some());
    }

    #[test]
    fn markdown_formatter_renders_tables_escapes_pipes_and_handles_empty() {
        let report = ServerActivityReport {
            connection: "prod-pg".into(),
            engine: "Postgres".into(),
            captured_at: "2026-12-20T12:00:00Z".into(),
            active_queries: vec![json!({
                "pid": 42,
                "query": "SELECT a | b\nFROM t"
            })],
            lock_waits: vec![],
            slow_queries: vec![json!({"calls": 10, "mean_ms": 125.5})],
            pool_stats: vec![json!({"state": "active", "connections": 4})],
            notes: vec!["pg_stat_statements enabled".into()],
        };
        let md = format_server_activity_markdown(&report).replace("\r\n", "\n");
        assert!(md.contains("# Server Activity: prod-pg (Postgres)"));
        assert!(md.contains("## Active Queries (1)"));
        assert!(md.contains("SELECT a \\| b FROM t"));
        assert!(md.contains("## Lock Waits (0)\n\n_None reported._"));
        assert!(md.contains("## Slow Queries (1)"));
        assert!(md.contains("## Connection / Pool Stats (1)"));
        assert!(md.contains("## Notes\n\n- pg_stat_statements enabled"));
    }
}
