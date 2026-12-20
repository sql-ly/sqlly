//! Fabric SQL Query Profiler (FST-005) helpers: bounded Query Insights SQL a
//! user opens in a SQL tab. Nothing runs automatically.

/// A `SELECT TOP (limit)` over `queryinsights.exec_requests_history` for the
/// last `hours`, newest first, with a leading comment noting that Query
/// Insights data arrives with a delay and only covers what the identity may
/// see. Columns: start_time, end_time, total_elapsed_time_ms, status,
/// login_name, row_count, distributed_statement_id, command (first 4000 chars).
pub fn exec_requests_history_sql(limit: u32, hours: u32) -> String {
    let limit = clamp_limit(limit);
    let hours = hours.clamp(1, 720);
    format!(
        "-- Query Insights: requests from the last {hours} hour(s), newest first (top {limit}).
-- Query Insights data arrives with a delay (often several minutes) and only
-- covers requests this identity is allowed to see.
SELECT TOP ({limit})
    start_time,
    end_time,
    total_elapsed_time_ms,
    status,
    login_name,
    row_count,
    distributed_statement_id,
    LEFT(command, 4000) AS command
FROM queryinsights.exec_requests_history
WHERE start_time >= DATEADD(HOUR, -{hours}, GETUTCDATE())
ORDER BY start_time DESC;
"
    )
}

/// Longest-running query shapes over `queryinsights.long_running_queries`.
pub fn long_running_queries_sql(limit: u32) -> String {
    let limit = clamp_limit(limit);
    format!(
        "-- Query Insights: longest-running query shapes by median elapsed time (top {limit}).
-- Query Insights data arrives with a delay and only covers what this identity may see.
SELECT TOP ({limit})
    query_hash,
    median_total_elapsed_time_ms,
    number_of_runs,
    last_run_start_time,
    LEFT(last_run_command, 4000) AS last_run_command
FROM queryinsights.long_running_queries
ORDER BY median_total_elapsed_time_ms DESC;
"
    )
}

/// Most frequently run query shapes over `queryinsights.frequently_run_queries`.
pub fn frequently_run_queries_sql(limit: u32) -> String {
    let limit = clamp_limit(limit);
    format!(
        "-- Query Insights: most frequently run query shapes (top {limit}).
-- Query Insights data arrives with a delay and only covers what this identity may see.
SELECT TOP ({limit})
    query_hash,
    number_of_runs,
    min_run_total_elapsed_time_ms,
    max_run_total_elapsed_time_ms,
    last_run_start_time,
    LEFT(last_run_command, 4000) AS last_run_command
FROM queryinsights.frequently_run_queries
ORDER BY number_of_runs DESC;
"
    )
}

/// Currently running sessions and requests on a Fabric Warehouse or SQL analytics endpoint.
pub fn active_requests_sql(limit: u32) -> String {
    let limit = clamp_limit(limit);
    format!(
        "-- Active requests on this Fabric SQL endpoint (top {limit}, longest running first).
SELECT TOP ({limit})
    r.session_id,
    r.status,
    r.command,
    r.start_time,
    r.total_elapsed_time AS elapsed_ms,
    s.login_name,
    r.wait_type,
    r.blocking_session_id,
    LEFT(t.text, 4000) AS query_text
FROM sys.dm_exec_requests AS r
INNER JOIN sys.dm_exec_sessions AS s
    ON r.session_id = s.session_id
OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) AS t
WHERE r.session_id <> @@SPID
ORDER BY r.total_elapsed_time DESC;
"
    )
}

/// Recent KQL queries on an Eventhouse / KQL database.
pub fn kql_recent_queries(limit: u32) -> String {
    let limit = clamp_limit(limit);
    format!(
        "// Recent KQL queries on this Eventhouse / KQL database (top {limit}).\n\
         .show queries\n\
         | sort by StartedOn desc\n\
         | take {limit}\n\
         | project StartedOn, Duration, State, User, Database, Text = substring(Text, 0, 4000)\n"
    )
}

/// Recent ingestion failures on an Eventhouse / KQL database.
pub fn kql_ingestion_failures(limit: u32) -> String {
    let limit = clamp_limit(limit);
    format!(
        "// Recent ingestion failures on this Eventhouse / KQL database (top {limit}).\n\
         .show ingestion failures\n\
         | sort by FailedOn desc\n\
         | take {limit}\n\
         | project FailedOn, Table, FailureKind, ErrorCode, Details, OriginatesFromUpdatePolicy\n"
    )
}

/// Table storage and extent details on an Eventhouse / KQL database.
pub fn kql_table_details() -> String {
    "// Table storage, row counts, and extent details on this KQL database.\n\
     .show tables details\n\
     | project TableName, Folder, TotalRowCount, TotalOriginalSize, TotalExtentSize, TotalExtents, HotExtentSize, RetentionPolicy, CachingPolicy\n\
     | sort by TotalExtentSize desc\n"
        .to_string()
}

fn clamp_limit(limit: u32) -> u32 {
    limit.clamp(1, 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_history_clamps_and_uses_documented_columns() {
        let sql = exec_requests_history_sql(50, 24);
        assert!(sql.contains("SELECT TOP (50)"));
        assert!(sql.contains("DATEADD(HOUR, -24, GETUTCDATE())"));
        assert!(sql.contains("FROM queryinsights.exec_requests_history"));
        assert!(sql.contains("ORDER BY start_time DESC"));
        assert!(sql.contains("LEFT(command, 4000) AS command"));
        assert!(sql.starts_with("--") && sql.contains("delay"));
        for col in [
            "start_time",
            "end_time",
            "total_elapsed_time_ms",
            "status",
            "login_name",
            "row_count",
            "distributed_statement_id",
        ] {
            assert!(sql.contains(col), "missing {col}");
        }
        assert!(exec_requests_history_sql(0, 0).contains("TOP (1)"));
        assert!(exec_requests_history_sql(0, 0).contains("DATEADD(HOUR, -1,"));
        assert!(exec_requests_history_sql(u32::MAX, u32::MAX).contains("TOP (1000)"));
        assert!(exec_requests_history_sql(u32::MAX, u32::MAX).contains("DATEADD(HOUR, -720,"));
        assert!(exec_requests_history_sql(1000, 720).contains("TOP (1000)"));
    }

    #[test]
    fn long_running_clamps_and_orders_by_median() {
        let sql = long_running_queries_sql(25);
        assert!(sql.contains("SELECT TOP (25)"));
        assert!(sql.contains("FROM queryinsights.long_running_queries"));
        assert!(sql.contains("ORDER BY median_total_elapsed_time_ms DESC"));
        for col in [
            "query_hash",
            "number_of_runs",
            "last_run_start_time",
            "last_run_command",
        ] {
            assert!(sql.contains(col), "missing {col}");
        }
        assert!(long_running_queries_sql(0).contains("TOP (1)"));
        assert!(long_running_queries_sql(5000).contains("TOP (1000)"));
    }
}
