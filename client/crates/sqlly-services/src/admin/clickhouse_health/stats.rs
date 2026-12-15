//! Per-query runtime stats: given the `query_id` the driver assigns to every
//! statement, look up what its execution cost in `system.query_log` (rows and
//! bytes read/written/returned, memory, elapsed, ProfileEvents, Settings, and
//! exception), falling back to `system.user_query_log` when `system.query_log`
//! is denied or absent.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use sqlly_core::{CellValue, ServerStatistics};

use super::{
    HEALTH_MARKER, HealthQueryError, cell_string, cell_string_opt, cell_u64, sql_string_literal,
};

/// Which system log a stats row came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatsLogTable {
    QueryLog,
    UserQueryLog,
}

impl StatsLogTable {
    /// The fully qualified table name this variant reads.
    pub fn qualified_name(self) -> &'static str {
        match self {
            StatsLogTable::QueryLog => "system.query_log",
            StatsLogTable::UserQueryLog => "system.user_query_log",
        }
    }
}

/// One finished (or failed) execution's cost, as recorded by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryStats {
    pub query_id: String,
    /// The account that ran the statement, when the log exposes it.
    pub user: Option<String>,
    pub source: StatsLogTable,
    pub duration_ms: u64,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub written_rows: u64,
    #[serde(default)]
    pub written_bytes: u64,
    pub result_rows: u64,
    #[serde(default)]
    pub result_bytes: u64,
    /// Peak memory the query held, in bytes.
    pub memory_bytes: u64,
    /// `toJSONString(ProfileEvents)` when present.
    #[serde(default)]
    pub profile_events_json: Option<String>,
    /// `toJSONString(Settings)` when present.
    #[serde(default)]
    pub settings_json: Option<String>,
    /// The server's exception text for failed executions.
    pub exception: Option<String>,
    /// When the server logged the execution.
    pub event_time: Option<String>,
}

impl QueryStats {
    /// Convert ClickHouse log metrics into SQLLY's engine-neutral
    /// [`ServerStatistics`] model for the Execution Profiler.
    pub fn to_server_statistics(&self) -> ServerStatistics {
        let profile_events: Option<serde_json::Map<String, serde_json::Value>> = self
            .profile_events_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());

        let event_u64 = |key: &str| -> Option<u64> {
            let val = profile_events.as_ref()?.get(key)?;
            val.as_u64()
                .or_else(|| val.as_str().and_then(|s| s.parse().ok()))
        };

        let total_cpu_ms = event_u64("OSCPUVirtualTimeMicroseconds")
            .or_else(|| {
                match (
                    event_u64("UserTimeMicroseconds"),
                    event_u64("SystemTimeMicroseconds"),
                ) {
                    (Some(u), Some(s)) => Some(u.saturating_add(s)),
                    (Some(u), None) => Some(u),
                    (None, Some(s)) => Some(s),
                    (None, None) => None,
                }
            })
            .map(|us| us as f64 / 1_000.0);

        let memory_cache_hits = match (
            event_u64("MarkCacheHits"),
            event_u64("UncompressedCacheHits"),
        ) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let memory_cache_misses = match (
            event_u64("MarkCacheMisses"),
            event_u64("UncompressedCacheMisses"),
        ) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let raw_json = serde_json::json!({
            "query_id": self.query_id,
            "source": self.source.qualified_name(),
            "user": self.user,
            "event_time": self.event_time,
            "duration_ms": self.duration_ms,
            "read_rows": self.read_rows,
            "read_bytes": self.read_bytes,
            "written_rows": self.written_rows,
            "written_bytes": self.written_bytes,
            "result_rows": self.result_rows,
            "result_bytes": self.result_bytes,
            "memory_bytes": self.memory_bytes,
            "exception": self.exception,
            "profile_events": profile_events,
            "settings": self.settings_json.as_deref().and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()),
        })
        .to_string();

        ServerStatistics {
            request_id: Some(self.query_id.clone()),
            server_duration_ms: Some(self.duration_ms as f64),
            total_cpu_ms,
            peak_memory_bytes: Some(self.memory_bytes),
            memory_cache_hits,
            memory_cache_misses,
            rows_scanned: Some(self.read_rows),
            bytes_scanned: Some(self.read_bytes),
            rows_written: Some(self.written_rows),
            bytes_written: Some(self.written_bytes),
            result_rows: Some(self.result_rows),
            result_bytes: Some(self.result_bytes),
            raw_json,
            ..ServerStatistics::default()
        }
    }
}

/// The typed result of a stats lookup — absence states are values, not errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryStatsOutcome {
    Found(QueryStats),
    /// Retained for callers that inspect in-progress (`QueryStart`-only) rows.
    NotYetFlushed,
    /// The query id was not found in the query log after bounded retries.
    NotFound,
    /// Neither `system.query_log` nor `system.user_query_log` exists here.
    Unsupported {
        reason: String,
    },
    /// The connected user may not read either log table.
    PermissionDenied {
        reason: String,
    },
    /// The lookup itself failed for another reason.
    Failed {
        reason: String,
    },
}

/// Bounded retry behaviour for asynchronous ClickHouse log flush.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryStatsOptions {
    /// Total attempts per readable log table (minimum 1).
    pub attempts: u32,
    /// Base pause between attempts in milliseconds (attempt 1 waits `base`,
    /// attempt 2 waits `2 * base`, e.g. 250ms then 500ms).
    pub retry_delay_ms: u64,
}

impl Default for QueryStatsOptions {
    fn default() -> Self {
        Self {
            attempts: 3,
            retry_delay_ms: 250,
        }
    }
}

/// Look up one query's stats with the default bounded retry options.
pub async fn query_runtime_stats(
    runner: &dyn super::HealthQueryRunner,
    query_id: &str,
) -> QueryStatsOutcome {
    query_runtime_stats_with_retry(runner, query_id, &QueryStatsOptions::default()).await
}

/// Alias for [`query_runtime_stats_with_retry`].
pub async fn query_runtime_stats_with(
    runner: &dyn super::HealthQueryRunner,
    query_id: &str,
    options: &QueryStatsOptions,
) -> QueryStatsOutcome {
    query_runtime_stats_with_retry(runner, query_id, options).await
}

/// Look up one query's stats in `system.query_log`, falling back to
/// `system.user_query_log` on `PermissionDenied` or `Unsupported`, with bounded
/// retries (e.g. 250ms / 500ms) and returning [`QueryStatsOutcome::NotFound`]
/// cleanly when absent rather than wedging on idle servers or empty tables.
pub async fn query_runtime_stats_with_retry(
    runner: &dyn super::HealthQueryRunner,
    query_id: &str,
    options: &QueryStatsOptions,
) -> QueryStatsOutcome {
    if query_id.trim().is_empty() {
        return QueryStatsOutcome::NotFound;
    }
    let attempts = options.attempts.clamp(1, 10);
    let tables = [StatsLogTable::QueryLog, StatsLogTable::UserQueryLog];
    let mut last_error: Option<HealthQueryError> = None;

    for table in tables {
        let mut fallback_needed = false;
        for attempt in 0..attempts {
            let sql = stats_lookup_sql(table, query_id);
            match runner.query(&sql).await {
                Ok(rows) if !rows.is_empty() => match parse_stats(table, query_id, &rows) {
                    QueryStatsOutcome::NotYetFlushed if attempt + 1 < attempts => {
                        let delay = options
                            .retry_delay_ms
                            .saturating_mul(u64::from(attempt + 1));
                        pause(delay).await;
                    }
                    QueryStatsOutcome::NotYetFlushed => return QueryStatsOutcome::NotFound,
                    other => return other,
                },
                Ok(_) => {
                    if attempt + 1 < attempts {
                        let delay = options
                            .retry_delay_ms
                            .saturating_mul(u64::from(attempt + 1));
                        pause(delay).await;
                    }
                }
                Err(error) => {
                    match &error {
                        HealthQueryError::PermissionDenied { .. }
                        | HealthQueryError::Unsupported { .. } => {
                            // Keep PermissionDenied if `query_log` was denied and
                            // `user_query_log` does not exist on self-hosted CH.
                            if !matches!(
                                (&last_error, &error),
                                (
                                    Some(HealthQueryError::PermissionDenied { .. }),
                                    HealthQueryError::Unsupported { .. }
                                )
                            ) {
                                last_error = Some(error);
                            }
                            fallback_needed = true;
                            break;
                        }
                        HealthQueryError::Failed { reason } => {
                            return QueryStatsOutcome::Failed {
                                reason: reason.clone(),
                            };
                        }
                    }
                }
            }
        }
        if !fallback_needed {
            return QueryStatsOutcome::NotFound;
        }
    }

    match last_error {
        Some(HealthQueryError::PermissionDenied { reason }) => {
            QueryStatsOutcome::PermissionDenied { reason }
        }
        Some(HealthQueryError::Unsupported { reason }) => QueryStatsOutcome::Unsupported { reason },
        Some(HealthQueryError::Failed { reason }) => QueryStatsOutcome::Failed { reason },
        None => QueryStatsOutcome::NotFound,
    }
}

/// Bounded single-day partitioned lookup of an initial finished/failed query.
pub fn stats_lookup_sql(table: StatsLogTable, query_id: &str) -> String {
    format!(
        "{} SELECT user, query_duration_ms, read_rows, read_bytes, written_rows, written_bytes, \
         result_rows, result_bytes, memory_usage, exception, toString(event_time) AS event_time, \
         toString(type) AS type, toJSONString(ProfileEvents) AS profile_events_json, \
         toJSONString(Settings) AS settings_json \
         FROM {} WHERE is_initial_query = 1 \
         AND type IN ('QueryFinish', 'ExceptionWhileProcessing') \
         AND event_date >= today() - 1 AND query_id = {} \
         ORDER BY event_time DESC LIMIT 5",
        HEALTH_MARKER,
        table.qualified_name(),
        sql_string_literal(query_id)
    )
}

fn parse_stats(table: StatsLogTable, query_id: &str, rows: &[Vec<CellValue>]) -> QueryStatsOutcome {
    let finished = rows
        .iter()
        .find(|row| cell_string(row, 11) == "QueryFinish")
        .or_else(|| {
            rows.iter().find(|row| {
                cell_string(row, 11) == "ExceptionWhileProcessing"
                    || !cell_string(row, 9).is_empty()
            })
        });
    let Some(row) = finished else {
        return QueryStatsOutcome::NotYetFlushed;
    };
    QueryStatsOutcome::Found(QueryStats {
        query_id: query_id.to_string(),
        user: cell_string_opt(row, 0).filter(|s| !s.is_empty()),
        source: table,
        duration_ms: cell_u64(row, 1),
        read_rows: cell_u64(row, 2),
        read_bytes: cell_u64(row, 3),
        written_rows: cell_u64(row, 4),
        written_bytes: cell_u64(row, 5),
        result_rows: cell_u64(row, 6),
        result_bytes: cell_u64(row, 7),
        memory_bytes: cell_u64(row, 8),
        exception: cell_string_opt(row, 9).filter(|s| !s.is_empty()),
        event_time: cell_string_opt(row, 10).filter(|s| !s.is_empty()),
        profile_events_json: cell_string_opt(row, 12).filter(|s| !s.is_empty()),
        settings_json: cell_string_opt(row, 13).filter(|s| !s.is_empty()),
    })
}

async fn pause(delay_ms: u64) {
    if delay_ms == 0 {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = crate::remote::rt::timeout(
            Duration::from_millis(delay_ms),
            std::future::pending::<()>(),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::HealthQueryRunner;
    use super::*;
    use std::sync::Mutex;

    struct FakeRunner {
        answers: Mutex<Vec<Result<Vec<Vec<CellValue>>, HealthQueryError>>>,
        seen_sql: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn new(answers: Vec<Result<Vec<Vec<CellValue>>, HealthQueryError>>) -> Self {
            Self {
                answers: Mutex::new(answers),
                seen_sql: Mutex::new(Vec::new()),
            }
        }

        fn sql_seen(&self) -> Vec<String> {
            self.seen_sql.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl HealthQueryRunner for FakeRunner {
        async fn query(&self, sql: &str) -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
            self.seen_sql.lock().unwrap().push(sql.to_string());
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                return Ok(Vec::new());
            }
            answers.remove(0)
        }
    }

    fn denied() -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
        Err(HealthQueryError::PermissionDenied {
            reason: "Not enough privileges".to_string(),
        })
    }

    fn unavailable() -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
        Err(HealthQueryError::Unsupported {
            reason: "Table does not exist".to_string(),
        })
    }

    fn finish_row() -> Vec<CellValue> {
        [
            "default",                                                    // 0: user
            "123",                                                        // 1: query_duration_ms
            "42",                                                         // 2: read_rows
            "524288",                                                     // 3: read_bytes
            "7",                                                          // 4: written_rows
            "2048",                                                       // 5: written_bytes
            "1",                                                          // 6: result_rows
            "64",                                                         // 7: result_bytes
            "1048576",                                                    // 8: memory_usage
            "",                                                           // 9: exception
            "2026-12-14 10:00:00",                                        // 10: event_time
            "QueryFinish",                                                // 11: type
            r#"{"OSCPUVirtualTimeMicroseconds":2500,"MarkCacheHits":9}"#, // 12: ProfileEvents
            r#"{"max_threads":"8"}"#,                                     // 13: Settings
        ]
        .iter()
        .map(|value| CellValue::String(value.to_string()))
        .collect()
    }

    fn strict() -> QueryStatsOptions {
        QueryStatsOptions {
            attempts: 1,
            retry_delay_ms: 0,
        }
    }

    #[tokio::test]
    async fn finds_a_finished_query_and_converts_to_server_statistics() {
        let runner = FakeRunner::new(vec![Ok(vec![]), Ok(vec![finish_row()])]);
        let options = QueryStatsOptions {
            attempts: 2,
            retry_delay_ms: 0,
        };
        let outcome = query_runtime_stats_with_retry(&runner, "q-1", &options).await;
        let QueryStatsOutcome::Found(stats) = outcome else {
            panic!("expected Found, got {outcome:?}");
        };
        assert_eq!(stats.query_id, "q-1");
        assert_eq!(stats.source, StatsLogTable::QueryLog);
        assert_eq!(stats.user.as_deref(), Some("default"));
        assert_eq!(stats.duration_ms, 123);
        assert_eq!(stats.read_rows, 42);
        assert_eq!(stats.read_bytes, 524_288);
        assert_eq!(stats.written_rows, 7);
        assert_eq!(stats.written_bytes, 2_048);
        assert_eq!(stats.result_rows, 1);
        assert_eq!(stats.result_bytes, 64);
        assert_eq!(stats.memory_bytes, 1_048_576);
        assert_eq!(stats.exception, None);
        assert!(
            stats
                .profile_events_json
                .as_deref()
                .unwrap()
                .contains("MarkCacheHits")
        );
        assert!(
            stats
                .settings_json
                .as_deref()
                .unwrap()
                .contains("max_threads")
        );

        let server_stats = stats.to_server_statistics();
        assert_eq!(server_stats.request_id.as_deref(), Some("q-1"));
        assert_eq!(server_stats.server_duration_ms, Some(123.0));
        assert_eq!(server_stats.total_cpu_ms, Some(2.5));
        assert_eq!(server_stats.peak_memory_bytes, Some(1_048_576));
        assert_eq!(server_stats.memory_cache_hits, Some(9));
        assert_eq!(server_stats.rows_scanned, Some(42));
        assert_eq!(server_stats.bytes_scanned, Some(524_288));
        assert_eq!(server_stats.rows_written, Some(7));
        assert_eq!(server_stats.bytes_written, Some(2_048));
        assert_eq!(server_stats.result_rows, Some(1));
        assert_eq!(server_stats.result_bytes, Some(64));
        assert!(!server_stats.is_empty());
    }

    #[tokio::test]
    async fn empty_log_or_idle_server_returns_not_found_never_eternal_not_yet_flushed() {
        let runner = FakeRunner::new(vec![Ok(vec![]), Ok(vec![]), Ok(vec![])]);
        let options = QueryStatsOptions {
            attempts: 3,
            retry_delay_ms: 0,
        };
        let outcome = query_runtime_stats_with_retry(&runner, "missing-id", &options).await;
        assert_eq!(outcome, QueryStatsOutcome::NotFound);
        let seen = runner.sql_seen();
        assert_eq!(seen.len(), 3);
        assert!(
            !seen.iter().any(|s| s.contains("max(event_time)")),
            "must never run broken max(event_time) staleness query: {seen:?}"
        );
    }

    #[tokio::test]
    async fn falls_back_to_user_query_log_when_denied_or_unsupported() {
        let runner = FakeRunner::new(vec![denied(), Ok(vec![finish_row()])]);
        let outcome = query_runtime_stats_with_retry(&runner, "q-7", &strict()).await;
        let QueryStatsOutcome::Found(stats) = outcome else {
            panic!("expected Found, got {outcome:?}");
        };
        assert_eq!(stats.source, StatsLogTable::UserQueryLog);
    }

    #[tokio::test]
    async fn denied_query_log_plus_missing_user_query_log_preserves_permission_denied() {
        let runner = FakeRunner::new(vec![denied(), unavailable()]);
        let outcome = query_runtime_stats_with_retry(&runner, "q-8", &strict()).await;
        assert!(matches!(
            outcome,
            QueryStatsOutcome::PermissionDenied { .. }
        ));
    }

    #[tokio::test]
    async fn missing_both_tables_is_unsupported() {
        let runner = FakeRunner::new(vec![unavailable(), unavailable()]);
        let outcome = query_runtime_stats_with_retry(&runner, "q-9", &strict()).await;
        assert!(matches!(outcome, QueryStatsOutcome::Unsupported { .. }));
    }

    #[test]
    fn lookup_sql_filters_initial_finished_queries_and_escapes_id() {
        let sql = stats_lookup_sql(StatsLogTable::QueryLog, "id'; DROP TABLE x; --");
        assert!(sql.contains("'id''; DROP TABLE x; --'"), "{sql}");
        assert!(sql.contains("is_initial_query = 1"), "{sql}");
        assert!(
            sql.contains("type IN ('QueryFinish', 'ExceptionWhileProcessing')"),
            "{sql}"
        );
        assert!(sql.contains("toJSONString(ProfileEvents)"), "{sql}");
        assert!(sql.contains("toJSONString(Settings)"), "{sql}");
        assert!(sql.contains("written_bytes"), "{sql}");
        assert!(sql.contains("result_bytes"), "{sql}");
    }
}
