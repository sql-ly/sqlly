//! Dialect-dispatched execution-plan capture and parsing.
//!
//! SQL Server's ShowPlan XML path is untouched; this module adds the other
//! native engines, mapping every format into the SAME [`ExecutionPlan`] model
//! so the plan pane, findings, and search work identically:
//!
//! - PostgreSQL (`pg`): `EXPLAIN (ANALYZE, FORMAT JSON)` — a JSON array
//!   with a nested `Plan` tree. Costs are cumulative subtree costs like
//!   ShowPlan's.
//! - MySQL 8 (`mysql`): actual plans via `EXPLAIN ANALYZE` (TREE text, the
//!   only format that carries runtime statistics on MySQL); estimated plans
//!   via `EXPLAIN FORMAT=JSON` — a `query_block` tree whose operator
//!   wrappers nest `table` objects; costs live in `cost_info` as strings.
//! - MariaDB (`mysql`): actual plans via `ANALYZE FORMAT=JSON` (the MySQL
//!   JSON shape plus `r_rows` / `r_loops` / `r_total_time_ms` runtime fields
//!   per table); estimated plans via `EXPLAIN FORMAT=JSON`. Costs are absent
//!   on some MariaDB versions.
//! - SQLite (`sqlite`): `EXPLAIN QUERY PLAN` — `(id, parent, detail)` rows
//!   forming a forest; this parser accepts them as `id|parent|detail` lines.
//! - DuckDB (`duckdb`): `EXPLAIN (FORMAT JSON)` / `EXPLAIN ANALYZE (FORMAT
//!   JSON)` — a JSON operator tree (`name`, `children`, `extra_info`) with
//!   estimated cardinalities, plus per-operator timing and row counts on
//!   ANALYZE.
//! - ClickHouse (`clickhouse`): `EXPLAIN json = 1, indexes = 1` — a
//!   PostgreSQL-shaped JSON step tree (`Node Type`, `Plans`) whose read steps
//!   carry the index analysis (parts/granules pruned); estimated only.
//! - Oracle (`oracle`): `EXPLAIN PLAN … FOR` into `PLAN_TABLE`, read back
//!   as tab-separated rows (id, parent, operation, options, object, cost,
//!   cardinality, bytes, predicates). Estimated only: Oracle's runtime plan
//!   statistics live in `V$SQL_PLAN_STATISTICS_ALL` and are not captured.
//!
//! All parsers are recovering and typed: malformed input yields a
//! [`PlanError`](crate::plans::error::PlanError), never a panic, and unknown fields
//! are ignored. Full table scans surface as
//! [`PlanWarning::TableScan`](crate::plans::warning::PlanWarning::TableScan) so the
//! existing findings engine reports them across every dialect.

mod bigquery;
mod clickhouse;
mod clickhouse_text;
mod cockroach;
#[allow(dead_code)]
pub(crate) mod common;
mod duckdb;
mod duckdb_text;
mod mysql;
mod mysql_table;
mod mysql_v2;
mod oracle;
mod pg;
mod pg_structured;
mod pg_text;
mod snowflake;
mod spark;
mod sqlite;
mod sqlserver_text;
mod trino;

pub use bigquery::{looks_like_bigquery_query_plan, parse_bigquery_query_plan};
pub use clickhouse::parse_clickhouse_explain_json;
pub use clickhouse_text::{
    looks_like_clickhouse_explain_estimate, looks_like_clickhouse_explain_pipeline,
    looks_like_clickhouse_explain_text, parse_clickhouse_explain_estimate,
    parse_clickhouse_explain_pipeline, parse_clickhouse_explain_text,
};
pub use cockroach::{looks_like_cockroach_explain_text, parse_cockroach_explain_text};
pub use duckdb::parse_duckdb_explain_json;
pub use duckdb_text::{looks_like_duckdb_explain_text, parse_duckdb_explain_text};
pub use mysql::{parse_mysql_explain_analyze_tree, parse_mysql_explain_json};
pub use mysql_table::{looks_like_mysql_explain_table, parse_mysql_explain_table};
pub use mysql_v2::parse_mysql_explain_json_v2;
pub use oracle::{
    actual_capture_sql as oracle_actual_capture_sql, capture_sql as oracle_capture_sql,
    looks_like_oracle_xplan, parse_oracle_plan_lines, parse_oracle_xplan_plans,
    parse_oracle_xplan_text, plan_rows_sql as oracle_plan_rows_sql,
};
pub use pg::{parse_pg_explain_json, parse_pg_explain_json_multi};
pub use pg_structured::{
    looks_like_pg_explain_xml, looks_like_pg_explain_yaml, parse_pg_explain_xml,
    parse_pg_explain_yaml,
};
pub use pg_text::{
    looks_like_pg_explain_text, looks_like_pg_explain_text_without_costs, parse_pg_explain_text,
};
pub use snowflake::{
    looks_like_snowflake_explain_json, looks_like_snowflake_operator_stats,
    parse_snowflake_explain_json, parse_snowflake_operator_stats,
};
pub use spark::{looks_like_spark_explain_text, parse_spark_explain_text};
pub use sqlite::{
    looks_like_sqlite_bytecode, looks_like_sqlite_query_plan, parse_sqlite_query_plan_any,
    parse_sqlite_query_plan_rows, parse_sqlite_query_plan_text,
};
pub use sqlserver_text::{
    SqlServerMessageStats, extract_sqlserver_message_stats, looks_like_sqlserver_showplan_text,
    parse_sqlserver_showplan_text,
};
pub use trino::{looks_like_trino_explain_text, parse_trino_explain_text};

use crate::plans::error::PlanResult;
use crate::plans::model::ExecutionPlan;

/// The plan-capture family of a connection. Mirrors the engine families with
/// native drivers; the caller derives it from its connection kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PlanDialect {
    SqlServer,
    Postgres,
    MySql,
    MariaDb,
    Sqlite,
    DuckDb,
    ClickHouse,
    Oracle,
    Snowflake,
    BigQuery,
    Databricks,
    Redshift,
}

/// The SQL to run to capture a plan for `sql` on `dialect`. SQL Server,
/// PostgreSQL, MySQL 8, and MariaDB capture ACTUAL execution statistics (the
/// statement runs); SQLite produces estimated plans without executing.
pub fn explain_capture_sql(dialect: PlanDialect, sql: &str) -> String {
    crate::plans::explain_sql_with_options(
        dialect,
        &crate::plans::ExplainOptions::actual_defaults(),
        true,
        sql,
    )
}

/// Estimated (no-execution) plan capture: the optimizer is asked, the
/// statement never runs. SQL Server uses batch-isolated `SET SHOWPLAN_XML`;
/// PostgreSQL drops `ANALYZE`; MySQL and MariaDB fall back to
/// `EXPLAIN FORMAT=JSON`; SQLite plan captures never execute the statement
/// in the first place, so its form is identical to [`explain_capture_sql`].
pub fn estimated_capture_sql(dialect: PlanDialect, sql: &str) -> String {
    crate::plans::explain_sql_with_options(
        dialect,
        &crate::plans::ExplainOptions::estimated_defaults(),
        false,
        sql,
    )
}

/// Whether capturing an ACTUAL plan on `dialect` (via
/// [`explain_capture_sql`]) executes the statement, as opposed to only
/// asking the optimizer. The UI words its status line with this. Estimated
/// captures ([`estimated_capture_sql`]) never execute on any dialect.
pub fn capture_executes_statement(dialect: PlanDialect) -> bool {
    matches!(
        dialect,
        PlanDialect::SqlServer
            | PlanDialect::Postgres
            | PlanDialect::MySql
            | PlanDialect::MariaDb
            | PlanDialect::DuckDb
            | PlanDialect::Oracle
            | PlanDialect::BigQuery
    )
}

/// Parse one captured plan document for `dialect` into plans. SQL Server
/// documents may contain several statements; the other dialects produce one
/// plan per captured document.
///
/// MySQL routes by document shape: actual captures (`EXPLAIN ANALYZE`) are
/// TREE text starting with `->`, estimated captures (`EXPLAIN FORMAT=JSON`)
/// are a JSON object — so callers pass whatever the capture returned and
/// the right parser runs. MariaDB uses the JSON parser for both; actual
/// captures simply carry extra `r_*` runtime fields.
pub fn parse_captured_plan(dialect: PlanDialect, doc: &str) -> PlanResult<Vec<ExecutionPlan>> {
    let mut plans = parse_captured_document(dialect, doc)?;
    for plan in &mut plans {
        plan.dialect = Some(dialect);
        if !plan.has_actuals {
            plan.has_actuals = plan
                .nodes
                .iter()
                .any(|node| node.actual_rows.is_some() || node.actual_time_ms.is_some());
        }
    }
    Ok(plans)
}

fn parse_captured_document(dialect: PlanDialect, doc: &str) -> PlanResult<Vec<ExecutionPlan>> {
    match dialect {
        PlanDialect::SqlServer => crate::plans::parse_showplan_xml_multi(doc),
        PlanDialect::Postgres => parse_pg_explain_json_multi(doc),
        PlanDialect::MySql => {
            if doc.trim_start().starts_with(['{', '[']) {
                parse_mysql_explain_json(doc).map(|p| vec![p])
            } else {
                parse_mysql_explain_analyze_tree(doc).map(|p| vec![p])
            }
        }
        PlanDialect::MariaDb => parse_mysql_explain_json(doc).map(|p| vec![p]),
        PlanDialect::Sqlite => parse_sqlite_query_plan_text(doc).map(|p| vec![p]),
        PlanDialect::DuckDb => parse_duckdb_explain_json(doc).map(|p| vec![p]),
        PlanDialect::ClickHouse => {
            // ClickHouse captures may be `EXPLAIN json = 1`, `EXPLAIN ESTIMATE`,
            // `EXPLAIN PIPELINE`, `EXPLAIN AST`, `EXPLAIN QUERY TREE`, or
            // `EXPLAIN SYNTAX`; route by shape so every ClickHouseExplainMode reads.
            if looks_like_clickhouse_explain_estimate(doc) {
                parse_clickhouse_explain_estimate(doc).map(|p| vec![p])
            } else if let Ok(plan) = parse_clickhouse_explain_json(doc) {
                Ok(vec![plan])
            } else if looks_like_clickhouse_explain_pipeline(doc) {
                parse_clickhouse_explain_pipeline(doc).map(|p| vec![p])
            } else {
                parse_clickhouse_explain_text(doc).map(|p| vec![p])
            }
        }
        PlanDialect::Oracle => parse_oracle_plan_lines(doc).map(|p| vec![p]),
        PlanDialect::Snowflake => {
            if looks_like_snowflake_operator_stats(doc) {
                parse_snowflake_operator_stats(doc).map(|p| vec![p])
            } else {
                parse_snowflake_explain_json(doc).map(|p| vec![p])
            }
        }
        PlanDialect::BigQuery => parse_bigquery_query_plan(doc).map(|p| vec![p]),
        PlanDialect::Databricks => parse_spark_explain_text(doc).map(|p| vec![p]),
        PlanDialect::Redshift => parse_pg_explain_text(doc),
    }
}

#[cfg(test)]
mod tests {
    use super::mysql::fixtures::{MYSQL_ANALYZE_TREE, MYSQL_FULL_SCAN};
    use super::*;

    #[test]
    fn estimated_capture_isolates_showplan_batches_on_sql_server() {
        let sql = estimated_capture_sql(PlanDialect::SqlServer, "UPDATE t SET x = 1");
        // SET SHOWPLAN_XML must be alone in its batch: setup and teardown
        // ride their own GO-separated batches around the user SQL.
        assert_eq!(
            sql,
            "SET SHOWPLAN_XML ON;\nGO\nUPDATE t SET x = 1\nGO\nSET SHOWPLAN_XML OFF;"
        );
    }

    #[test]
    fn estimated_capture_drops_analyze_on_postgres() {
        let sql = estimated_capture_sql(PlanDialect::Postgres, "SELECT 1");
        assert_eq!(sql, "EXPLAIN (FORMAT JSON) SELECT 1");
        assert!(!sql.contains("ANALYZE"));
    }

    #[test]
    fn clickhouse_estimate_capture_reads_back_through_parse_captured_plan() {
        // The estimate capture prints a table, not a JSON document.
        let plans = parse_captured_plan(
            PlanDialect::ClickHouse,
            "database\ttable\tparts\trows\tmarks\ndefault\torders\t10\t10240\t10\n",
        )
        .unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(
            plans[0].source_format.as_deref(),
            Some("clickhouse-estimate")
        );
        assert_eq!(plans[0].estimates[0].rows, Some(10240.0));
        // The JSON plan capture still reads as before.
        let plans = parse_captured_plan(
            PlanDialect::ClickHouse,
            r#"[{"Plan": {"Node Type": "Expression", "Plans": [{"Node Type": "ReadFromMergeTree", "Description": "default.orders"}]}}]"#,
        )
        .unwrap();
        assert!(!plans[0].nodes.is_empty());
    }

    #[test]
    fn estimated_capture_matches_actual_on_engines_that_never_execute() {
        assert_eq!(
            estimated_capture_sql(PlanDialect::Sqlite, "SELECT 1"),
            explain_capture_sql(PlanDialect::Sqlite, "SELECT 1")
        );
    }

    #[test]
    fn mysql_and_mariadb_actual_captures_execute_and_estimated_stays_json() {
        assert_eq!(
            explain_capture_sql(PlanDialect::MySql, "SELECT 1"),
            "EXPLAIN ANALYZE SELECT 1"
        );
        assert_eq!(
            explain_capture_sql(PlanDialect::MariaDb, "SELECT 1"),
            "ANALYZE FORMAT=JSON SELECT 1"
        );
        for d in [PlanDialect::MySql, PlanDialect::MariaDb] {
            assert_eq!(
                estimated_capture_sql(d, "SELECT 1"),
                "EXPLAIN FORMAT=JSON SELECT 1"
            );
            assert!(capture_executes_statement(d));
        }
    }

    #[test]
    fn capture_sql_matches_each_engine() {
        assert!(
            explain_capture_sql(PlanDialect::Postgres, "SELECT 1")
                .starts_with("EXPLAIN (ANALYZE, FORMAT JSON)")
        );
        assert!(explain_capture_sql(PlanDialect::MySql, "SELECT 1").starts_with("EXPLAIN ANALYZE"));
        assert!(
            explain_capture_sql(PlanDialect::MariaDb, "SELECT 1")
                .starts_with("ANALYZE FORMAT=JSON")
        );
        assert!(
            explain_capture_sql(PlanDialect::Sqlite, "SELECT 1").starts_with("EXPLAIN QUERY PLAN")
        );
        assert!(
            explain_capture_sql(PlanDialect::SqlServer, "SELECT 1")
                .contains("SET STATISTICS XML ON")
        );
        assert!(capture_executes_statement(PlanDialect::SqlServer));
        assert!(capture_executes_statement(PlanDialect::Postgres));
        assert!(capture_executes_statement(PlanDialect::MySql));
        assert!(capture_executes_statement(PlanDialect::MariaDb));
        assert!(!capture_executes_statement(PlanDialect::Sqlite));
        // Oracle: the estimated capture is EXPLAIN PLAN (never runs the
        // statement); the actual capture runs it with row-source statistics
        // and reads V$SQL_PLAN_STATISTICS_ALL.
        assert!(capture_executes_statement(PlanDialect::Oracle));
        let estimated = estimated_capture_sql(PlanDialect::Oracle, "SELECT 1 FROM DUAL");
        assert!(estimated.starts_with("EXPLAIN PLAN SET STATEMENT_ID"));
        let actual = explain_capture_sql(PlanDialect::Oracle, "SELECT 1 FROM DUAL");
        assert!(actual.starts_with("ALTER SESSION SET STATISTICS_LEVEL = ALL;"));
        assert!(actual.contains("v$sql_plan_statistics_all"));
        assert_ne!(actual, estimated);
    }

    #[test]
    fn parse_captured_plan_routes_oracle_plan_lines() {
        let plans =
            parse_captured_plan(PlanDialect::Oracle, super::oracle::fixtures::ORACLE_JOIN).unwrap();
        assert_eq!(plans[0].statement_type, "EXPLAIN PLAN");
        assert_eq!(plans[0].nodes.len(), 5);
    }

    #[test]
    fn parse_captured_plan_routes_mysql_by_document_shape() {
        // Actual capture: TREE text → tree parser.
        let plans = parse_captured_plan(PlanDialect::MySql, MYSQL_ANALYZE_TREE).unwrap();
        assert_eq!(plans[0].statement_type, "EXPLAIN ANALYZE");
        assert_eq!(plans[0].nodes.len(), 4);
        // Estimated capture: JSON → existing JSON parser.
        let plans = parse_captured_plan(PlanDialect::MySql, MYSQL_FULL_SCAN).unwrap();
        assert_eq!(plans[0].statement_type, "EXPLAIN");
        assert_eq!(plans[0].nodes.len(), 2);
    }

    #[test]
    fn cloud_warehouse_capture_sql_and_parsing() {
        assert_eq!(
            estimated_capture_sql(PlanDialect::Snowflake, "SELECT 1"),
            "EXPLAIN USING JSON SELECT 1"
        );
        assert_eq!(
            explain_capture_sql(PlanDialect::Snowflake, "SELECT 1"),
            "EXPLAIN USING JSON SELECT 1"
        );
        assert!(!capture_executes_statement(PlanDialect::Snowflake));

        assert_eq!(
            explain_capture_sql(PlanDialect::BigQuery, "SELECT 1"),
            "SELECT 1"
        );
        assert!(capture_executes_statement(PlanDialect::BigQuery));

        assert_eq!(
            estimated_capture_sql(PlanDialect::Databricks, "SELECT 1"),
            "EXPLAIN FORMATTED SELECT 1"
        );
        assert!(!capture_executes_statement(PlanDialect::Databricks));

        assert_eq!(
            estimated_capture_sql(PlanDialect::Redshift, "SELECT 1"),
            "EXPLAIN SELECT 1"
        );
        assert!(!capture_executes_statement(PlanDialect::Redshift));

        // Snowflake estimated EXPLAIN USING JSON
        let sf_json = r#"{"GlobalStats":{"partitionsTotal":10,"partitionsAssigned":2,"bytesAssigned":4096},"Operations":[[{"id":0,"operation":"Result","parentOperators":[]},{"id":1,"operation":"TableScan","parentOperators":[0],"objects":["DB.PUBLIC.T"],"partitionsAssigned":2,"partitionsTotal":10,"bytesAssigned":4096}]]}"#;
        let plans = parse_captured_plan(PlanDialect::Snowflake, sf_json).unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].dialect, Some(PlanDialect::Snowflake));
        assert_eq!(plans[0].nodes.len(), 2);

        // Snowflake actual GET_QUERY_OPERATOR_STATS
        let sf_stats = r#"[{"OPERATOR_ID":0,"PARENT_OPERATORS":[],"OPERATOR_TYPE":"TableScan","OPERATOR_STATISTICS":{"output_rows":50}}]"#;
        let plans = parse_captured_plan(PlanDialect::Snowflake, sf_stats).unwrap();
        assert!(plans[0].has_actuals);
        assert_eq!(plans[0].nodes[0].actual_rows, Some(50.0));

        // BigQuery queryPlan
        let bq = r#"{"queryPlan":[{"id":"0","name":"S00: Input","recordsRead":"100","recordsWritten":"10","slotMs":"25"}]}"#;
        let plans = parse_captured_plan(PlanDialect::BigQuery, bq).unwrap();
        assert_eq!(plans[0].dialect, Some(PlanDialect::BigQuery));
        assert!(plans[0].has_actuals);

        // Databricks EXPLAIN FORMATTED (Spark text)
        let dbx = "== Physical Plan ==\n* Project (2)\n+- * Scan parquet db.t (1)\n";
        let plans = parse_captured_plan(PlanDialect::Databricks, dbx).unwrap();
        assert_eq!(plans[0].dialect, Some(PlanDialect::Databricks));
        assert!(!plans[0].nodes.is_empty());

        // Redshift EXPLAIN (pg_text with XN)
        let rs = "XN Hash Join DS_BCAST_INNER  (cost=0.04..10.14 rows=3 width=8)\n  Hash Cond: (\"outer\".a = \"inner\".a)\n  ->  XN Seq Scan on sales  (cost=0.00..0.03 rows=3 width=4)\n  ->  XN Hash  (cost=0.03..0.03 rows=3 width=4)\n        ->  XN Seq Scan on dim  (cost=0.00..0.03 rows=3 width=4)\n";
        let plans = parse_captured_plan(PlanDialect::Redshift, rs).unwrap();
        assert_eq!(plans[0].dialect, Some(PlanDialect::Redshift));
        assert_eq!(
            plans[0].nodes[0].property("Distribution"),
            Some("DS_BCAST_INNER")
        );
    }
}
