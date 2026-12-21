//! What a run cost, from `sys_query_history`.
//!
//! The view exists on provisioned clusters and on Serverless and shows every
//! user their own queries. It is read once, after a run, on the session that
//! ran it: the `stl_*` views are missing on Serverless and are not used.

use std::collections::BTreeMap;

use sqlly_core::ServerStatistics;

/// Characters of query text compared. The view pads and may truncate it.
const COMPARED: usize = 200;

/// A row as column name to value; `None` is SQL `NULL`.
pub type NamedRow = BTreeMap<String, Option<String>>;

/// One statement the driver ran.
#[derive(Debug, Clone, PartialEq)]
pub struct Executed {
    pub statement: String,
    pub client_ms: f64,
}

/// Bytes in one Redshift local-disk spill block (`spilled_block_local_disk` is
/// reported in 1 MB blocks).
const SPILL_BLOCK_BYTES: u64 = 1024 * 1024;

/// Look up the last user query id on Serverless / newer Redshift clusters.
pub fn last_user_query_id_sql() -> &'static str {
    "SELECT LAST_USER_QUERY_ID() AS query_id"
}

/// Look up the last user query id via the classic Redshift session function.
pub fn pg_last_query_id_sql() -> &'static str {
    "SELECT PG_LAST_QUERY_ID() AS query_id"
}

/// Parse a positive numeric query id returned by `LAST_USER_QUERY_ID()` or
/// `PG_LAST_QUERY_ID()`. Returns `None` for `-1`, `0`, `NULL`, or junk.
pub fn parse_last_query_id(rows: &[NamedRow]) -> Option<String> {
    let raw = rows.first().and_then(|row| {
        value(row, "query_id").or_else(|| {
            row.values()
                .next()
                .and_then(|v| v.as_deref())
                .map(str::trim)
        })
    })?;
    let id = raw.parse::<u64>().ok().filter(|id| *id > 0)?;
    Some(id.to_string())
}

/// Exact single-statement lookup in `sys_query_history` by `query_id`,
/// including Serverless `compute_capacity` (RPU).
pub fn history_by_id_sql_with_capacity(query_id: &str) -> Option<String> {
    let id = query_id.trim().parse::<u64>().ok().filter(|id| *id > 0)?;
    Some(format!(
        "SELECT query_id, TRIM(query_type) AS query_type, TRIM(status) AS status, result_cache_hit, elapsed_time, queue_time, execution_time, compile_time, planning_time, lock_wait_time, returned_rows, returned_bytes, TRIM(compute_type) AS compute_type, compute_capacity, SUBSTRING(query_text, 1, {COMPARED}) AS query_text FROM sys_query_history WHERE query_id = {id} LIMIT 1"
    ))
}

/// Exact single-statement lookup in `sys_query_history` by `query_id`
/// (Provisioned-safe fallback when `compute_capacity` is absent).
pub fn history_by_id_sql(query_id: &str) -> Option<String> {
    let id = query_id.trim().parse::<u64>().ok().filter(|id| *id > 0)?;
    Some(format!(
        "SELECT query_id, TRIM(query_type) AS query_type, TRIM(status) AS status, result_cache_hit, elapsed_time, queue_time, execution_time, compile_time, planning_time, lock_wait_time, returned_rows, returned_bytes, TRIM(compute_type) AS compute_type, SUBSTRING(query_text, 1, {COMPARED}) AS query_text FROM sys_query_history WHERE query_id = {id} LIMIT 1"
    ))
}

/// The history of this session's latest statements, newest first, including
/// Serverless `compute_capacity` (RPU).
pub fn history_sql_with_capacity(statements: usize) -> String {
    format!(
        "SELECT query_id, TRIM(query_type) AS query_type, TRIM(status) AS status, result_cache_hit, elapsed_time, queue_time, execution_time, compile_time, planning_time, lock_wait_time, returned_rows, returned_bytes, TRIM(compute_type) AS compute_type, compute_capacity, SUBSTRING(query_text, 1, {COMPARED}) AS query_text FROM sys_query_history WHERE session_id = pg_backend_pid() ORDER BY start_time DESC LIMIT {statements}"
    )
}

/// The history of this session's latest statements, newest first
/// (Provisioned-safe fallback when `compute_capacity` is absent).
pub fn history_sql(statements: usize) -> String {
    format!(
        "SELECT query_id, TRIM(query_type) AS query_type, TRIM(status) AS status, result_cache_hit, elapsed_time, queue_time, execution_time, compile_time, planning_time, lock_wait_time, returned_rows, returned_bytes, TRIM(compute_type) AS compute_type, SUBSTRING(query_text, 1, {COMPARED}) AS query_text FROM sys_query_history WHERE session_id = pg_backend_pid() ORDER BY start_time DESC LIMIT {statements}"
    )
}

/// Optional `sys_query_detail` rollup for spill and scan metrics across one or
/// more known `query_id`s. Returns `None` when there are no valid numeric ids.
pub fn detail_sql(query_ids: &[String]) -> Option<String> {
    let valid: Vec<String> = query_ids
        .iter()
        .filter_map(|id| id.trim().parse::<u64>().ok().filter(|n| *n > 0))
        .map(|n| n.to_string())
        .collect();
    if valid.is_empty() {
        return None;
    }
    Some(format!(
        "SELECT query_id, SUM(spilled_block_local_disk) AS spilled_block_local_disk, SUM(io_read_bytes) AS io_read_bytes, SUM(input_rows) AS input_rows FROM sys_query_detail WHERE query_id IN ({}) GROUP BY query_id",
        valid.join(", ")
    ))
}

/// Build [`ServerStatistics`] from a single matched `sys_query_history` row.
pub fn statistics_for_row(row: Option<&NamedRow>, client_ms: f64) -> ServerStatistics {
    statistics(row, client_ms)
}

/// Merge `sys_query_detail` spill and scan metrics into matching
/// [`ServerStatistics`] entries (keyed by `request_id` == `query_id`).
pub fn attach_detail(stats: &mut [ServerStatistics], details: &[NamedRow]) {
    if details.is_empty() {
        return;
    }
    for entry in stats {
        let Some(request_id) = entry.request_id.as_deref() else {
            continue;
        };
        let Some(detail) = details
            .iter()
            .find(|row| value(row, "query_id") == Some(request_id))
        else {
            continue;
        };
        let count = |column| value(detail, column).and_then(|v| v.parse::<u64>().ok());
        if let Some(blocks) = count("spilled_block_local_disk") {
            entry.bytes_spilled = Some(blocks.saturating_mul(SPILL_BLOCK_BYTES));
        }
        if let Some(bytes) = count("io_read_bytes") {
            entry.bytes_scanned = Some(bytes);
        }
        if let Some(rows) = count("input_rows") {
            entry.rows_scanned = Some(rows);
        }
        // Merge the detail fields into raw_json so nothing is lost.
        let mut raw: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&entry.raw_json).unwrap_or_default();
        for key in ["spilled_block_local_disk", "io_read_bytes", "input_rows"] {
            if let Some(val) = value(detail, key) {
                raw.insert(key.to_string(), serde_json::Value::String(val.to_string()));
            }
        }
        if let Ok(serialized) = serde_json::to_string(&raw) {
            entry.raw_json = serialized;
        }
    }
}

/// Statistics per executed statement, in the order they ran. A statement the
/// history does not show yet still reports the time SQLly measured.
pub fn match_history(executed: &[Executed], history: &[NamedRow]) -> Vec<ServerStatistics> {
    let mut unused: Vec<&NamedRow> = history.iter().collect();
    let mut out: Vec<ServerStatistics> = executed
        .iter()
        .rev()
        .map(|run| {
            let wanted = comparable(&run.statement);
            let found = unused.iter().position(|row| {
                let stored = value(row, "query_text").unwrap_or_default();
                let text = comparable(stored);
                // Only a text the view cut short may match by its beginning,
                // or `select 1` would claim the row of `select 10`.
                let cut = stored.chars().count() >= COMPARED;
                text == wanted || (cut && wanted.starts_with(&text))
            });
            let row = found.map(|at| unused.remove(at));
            statistics(row, run.client_ms)
        })
        .collect();
    out.reverse();
    out
}

/// Whitespace collapsed and cut to one length. The older history views write
/// a line break as the two characters `\n`, so that spelling counts too.
fn comparable(text: &str) -> String {
    let text = text.replace("\\n", " ").replace("\\t", " ");
    let words: Vec<&str> = text
        .trim_end_matches([';', ' '])
        .split_whitespace()
        .collect();
    words.join(" ").chars().take(COMPARED / 2).collect()
}

fn value<'a>(row: &'a NamedRow, column: &str) -> Option<&'a str> {
    let text = row.get(column)?.as_deref()?.trim();
    (!text.is_empty()).then_some(text)
}

fn statistics(row: Option<&NamedRow>, client_ms: f64) -> ServerStatistics {
    let mut out = ServerStatistics {
        client_duration_ms: Some(client_ms),
        ..Default::default()
    };
    let Some(row) = row else {
        return out;
    };
    let text = |column| value(row, column).map(str::to_string);
    let count = |column| value(row, column).and_then(|v| v.parse::<u64>().ok());
    // The view counts in microseconds.
    let millis = |column| count(column).map(|us| us as f64 / 1000.0);
    out.request_id = text("query_id");
    out.statement_type = text("query_type");
    out.compute_name = match (
        text("compute_type"),
        count("compute_capacity").filter(|rpu| *rpu > 0),
    ) {
        (Some(kind), Some(rpu)) => Some(format!("{kind} ({rpu} RPU)")),
        (None, Some(rpu)) => Some(format!("{rpu} RPU")),
        (kind, None) => kind,
    };
    out.server_duration_ms = millis("elapsed_time");
    out.queued_ms = millis("queue_time");
    out.result_rows = count("returned_rows");
    out.result_bytes = count("returned_bytes");
    out.cache_hit = match value(row, "result_cache_hit") {
        Some("t" | "true") => Some(true),
        Some("f" | "false") => Some(false),
        _ => None,
    };
    let reported: BTreeMap<&str, &str> = row
        .keys()
        .filter(|column| column.as_str() != "query_text")
        .filter_map(|column| Some((column.as_str(), value(row, column)?)))
        .collect();
    out.raw_json = serde_json::to_string(&reported).unwrap_or_default();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(fields: &[(&str, &str)]) -> NamedRow {
        fields
            .iter()
            .map(|(name, value)| (name.to_string(), Some(value.to_string())))
            .collect()
    }

    fn ran(statement: &str) -> Executed {
        Executed {
            statement: statement.into(),
            client_ms: 12.5,
        }
    }

    #[test]
    fn rows_are_matched_to_statements_by_text() {
        let history = [
            row(&[("query_id", "3"), ("query_text", "select 2   ")]),
            row(&[("query_id", "2"), ("query_text", "select pg_sleep(1)")]),
            row(&[("query_id", "1"), ("query_text", "select\\n1")]),
        ];
        let out = match_history(
            &[ran("select\n  1"), ran("select 2"), ran("select 3")],
            &history,
        );
        let ids: Vec<_> = out.iter().map(|s| s.request_id.as_deref()).collect();
        assert_eq!(ids, [Some("1"), Some("3"), None]);
        assert!(out.iter().all(|s| s.client_duration_ms == Some(12.5)));
    }

    #[test]
    fn a_shorter_statement_does_not_claim_a_longer_one() {
        let history = [row(&[("query_id", "1"), ("query_text", "select 1")])];
        let out = match_history(&[ran("select 10")], &history);
        assert_eq!(out[0].request_id, None);
        let long = format!("select '{}'", "x".repeat(400));
        let cut: String = long.chars().take(COMPARED).collect();
        let history = [row(&[("query_id", "2"), ("query_text", &cut)])];
        let out = match_history(&[ran(&long)], &history);
        assert_eq!(out[0].request_id.as_deref(), Some("2"));
    }

    #[test]
    fn a_repeated_statement_uses_each_row_once() {
        let history = [
            row(&[("query_id", "8"), ("query_text", "select 1")]),
            row(&[("query_id", "7"), ("query_text", "select 1")]),
        ];
        let out = match_history(&[ran("select 1"), ran("select 1")], &history);
        let ids: Vec<_> = out.iter().map(|s| s.request_id.as_deref()).collect();
        assert_eq!(ids, [Some("7"), Some("8")]);
    }

    #[test]
    fn microseconds_become_milliseconds_and_missing_values_stay_unknown() {
        let mut history = row(&[
            ("query_id", "760705"),
            ("query_type", "SELECT"),
            ("result_cache_hit", "f"),
            ("elapsed_time", "61321"),
            ("queue_time", "0"),
            ("returned_rows", "10"),
            ("compute_type", "primary"),
            ("query_text", "select 1"),
        ]);
        history.insert("returned_bytes".into(), None);
        let out = match_history(&[ran("select 1")], &[history]).remove(0);
        assert_eq!(out.request_id.as_deref(), Some("760705"));
        assert_eq!(out.server_duration_ms, Some(61.321));
        assert_eq!(out.queued_ms, Some(0.0));
        assert_eq!(out.cache_hit, Some(false));
        assert_eq!(out.result_rows, Some(10));
        assert_eq!(out.result_bytes, None);
        assert_eq!(out.bytes_billed, None);
        assert_eq!(out.bytes_spilled, None);
        assert_eq!(out.compute_name.as_deref(), Some("primary"));
        assert!(out.raw_json.contains("\"elapsed_time\":\"61321\""));
        assert!(!out.raw_json.contains("query_text"));
    }

    #[test]
    fn a_malformed_row_reports_nothing_wrong() {
        let history = row(&[
            ("query_text", "select 1"),
            ("elapsed_time", "soon"),
            ("result_cache_hit", "maybe"),
        ]);
        let out = match_history(&[ran("select 1")], &[history]).remove(0);
        assert_eq!(out.server_duration_ms, None);
        assert_eq!(out.cache_hit, None);
    }

    #[test]
    fn the_history_query_reads_one_documented_view() {
        let sql = history_sql(2);
        assert!(sql.contains("FROM sys_query_history") && sql.ends_with("LIMIT 2"));
        assert!(!sql.contains("stl_") && !sql.contains("stv_"));
    }

    #[test]
    fn exact_query_id_and_detail_rollup_are_validated_and_merged() {
        assert_eq!(
            parse_last_query_id(&[row(&[("query_id", "760705")])]).as_deref(),
            Some("760705")
        );
        assert_eq!(parse_last_query_id(&[row(&[("query_id", "-1")])]), None);
        assert_eq!(parse_last_query_id(&[row(&[("query_id", "0")])]), None);
        assert_eq!(
            parse_last_query_id(&[row(&[("query_id", "1; DROP")])]),
            None
        );

        let by_id = history_by_id_sql("760705").unwrap();
        assert!(by_id.contains("WHERE query_id = 760705 LIMIT 1"));
        assert!(history_by_id_sql("bad").is_none());

        let detail = detail_sql(&["760705".into(), "bad".into(), "760706".into()]).unwrap();
        assert!(detail.contains("FROM sys_query_detail WHERE query_id IN (760705, 760706)"));
        assert!(detail.contains("spilled_block_local_disk"));
        assert!(detail_sql(&["-1".into()]).is_none());

        let history = row(&[
            ("query_id", "760705"),
            ("elapsed_time", "50000"),
            ("query_text", "select 1"),
        ]);
        let mut stats = vec![statistics_for_row(Some(&history), 10.0)];
        let details = [row(&[
            ("query_id", "760705"),
            ("spilled_block_local_disk", "3"),
            ("io_read_bytes", "8192"),
            ("input_rows", "400"),
        ])];
        attach_detail(&mut stats, &details);
        assert_eq!(stats[0].bytes_spilled, Some(3 * 1024 * 1024));
        assert_eq!(stats[0].bytes_scanned, Some(8192));
        assert_eq!(stats[0].rows_scanned, Some(400));
        assert!(
            stats[0]
                .raw_json
                .contains("\"spilled_block_local_disk\":\"3\"")
        );
        assert!(stats[0].raw_json.contains("\"io_read_bytes\":\"8192\""));
    }

    #[test]
    fn serverless_compute_capacity_rpu_is_captured_in_fields_and_raw_json() {
        assert!(
            history_sql_with_capacity(2).contains("compute_capacity")
                && !history_sql(2).contains("compute_capacity")
        );
        assert!(
            history_by_id_sql_with_capacity("42")
                .unwrap()
                .contains("compute_capacity")
        );
        let serverless = row(&[
            ("query_id", "99"),
            ("elapsed_time", "250000"),
            ("compute_type", "primary"),
            ("compute_capacity", "128"),
            ("query_text", "select 1"),
        ]);
        let stats = statistics_for_row(Some(&serverless), 300.0);
        assert_eq!(stats.compute_name.as_deref(), Some("primary (128 RPU)"));
        assert_eq!(stats.server_duration_ms, Some(250.0));
        assert!(stats.raw_json.contains("\"compute_capacity\":\"128\""));
        assert!(stats.raw_json.contains("\"elapsed_time\":\"250000\""));

        let rpu_only = row(&[
            ("query_id", "100"),
            ("compute_capacity", "64"),
            ("query_text", "select 1"),
        ]);
        assert_eq!(
            statistics_for_row(Some(&rpu_only), 10.0)
                .compute_name
                .as_deref(),
            Some("64 RPU")
        );
    }
}
