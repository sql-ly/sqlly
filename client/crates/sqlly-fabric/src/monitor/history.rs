//! Finished queries from `queryinsights.exec_requests_history`.
//! <https://learn.microsoft.com/en-us/sql/relational-databases/system-views/queryinsights-exec-requests-history-transact-sql?view=fabric>

use chrono::{DateTime, Duration, Utc};

use super::cost::{self, NoEstimate};
use super::query_text::{EXAMPLE_LIMIT, QueryText, TEXT_LIMIT};
use super::rows::Rows;
use super::{INSIGHTS_DELAY_MINUTES, INSIGHTS_KEEP_DAYS};

/// Which finished queries to read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Window {
    LastHours(u32),
    /// Queries that ran at any moment of the interval.
    Overlapping(DateTime<Utc>, DateTime<Utc>),
}

impl Window {
    fn condition(self) -> String {
        match self {
            Self::LastHours(hours) => format!(
                "start_time >= DATEADD(HOUR, -{}, GETUTCDATE())",
                hours.clamp(1, 720)
            ),
            Self::Overlapping(from, to) => {
                let f = |t: DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%S").to_string();
                format!("start_time < '{}' AND end_time > '{}'", f(to), f(from))
            }
        }
    }
}

/// Which columns to ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Columns {
    /// Query text, which can hold personal data.
    pub text: bool,
    /// `is_accelerated`, which an item may not have yet.
    pub acceleration: bool,
}

/// Finished queries, newest first.
pub fn history_sql(window: Window, limit: u32, columns: Columns) -> String {
    let limit = limit.clamp(1, 10_000);
    let acceleration = if columns.acceleration {
        "\n    is_accelerated,"
    } else {
        ""
    };
    let text = if columns.text {
        format!(",\n    LEFT(command, {TEXT_LIMIT}) AS command")
    } else {
        String::new()
    };
    format!(
        "SELECT TOP ({limit})
    CONVERT(varchar(23), start_time, 126) AS start_time,
    CONVERT(varchar(23), end_time, 126) AS end_time,
    status,
    total_elapsed_time_ms,
    allocated_cpu_time_ms,
    data_scanned_remote_storage_mb,
    data_scanned_memory_mb,
    data_scanned_disk_mb,
    row_count,
    result_cache_hit,{acceleration}
    login_name,
    program_name,
    sql_pool_name,
    label,
    error_code,
    session_id,
    query_hash,
    CONVERT(varchar(36), distributed_statement_id) AS statement_id{text}
FROM queryinsights.exec_requests_history
WHERE {}
ORDER BY start_time DESC;
",
        window.condition()
    )
}

/// Query shapes that used the most CPU in the last `hours`.
pub fn top_cpu_sql(hours: u32, limit: u32) -> String {
    format!(
        "SELECT TOP ({})
    query_hash,
    COUNT(*) AS runs,
    SUM(CASE WHEN status <> 'Succeeded' THEN 1 ELSE 0 END) AS failed_or_canceled,
    SUM(CASE WHEN result_cache_hit = 2 THEN 1 ELSE 0 END) AS cache_hits,
    SUM(allocated_cpu_time_ms) AS total_cpu_ms,
    SUM(CAST(total_elapsed_time_ms AS bigint)) AS total_elapsed_ms,
    SUM(data_scanned_remote_storage_mb) AS remote_scanned_mb,
    MAX(LEFT(command, {EXAMPLE_LIMIT})) AS sample_command
FROM queryinsights.exec_requests_history
WHERE {}
GROUP BY query_hash
ORDER BY SUM(allocated_cpu_time_ms) DESC;
",
        limit.clamp(1, 1000),
        Window::LastHours(hours).condition()
    )
}

/// `result_cache_hit` as documented: 2 used the cache, 1 filled it, 0 is
/// neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheUse {
    Hit,
    Filled,
    NotUsed,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HistoryRow {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub status: Option<String>,
    pub elapsed_ms: Option<i64>,
    pub cpu_ms: Option<i64>,
    pub remote_mb: Option<f64>,
    pub memory_mb: Option<f64>,
    pub disk_mb: Option<f64>,
    pub cache: Option<CacheUse>,
    pub accelerated: Option<bool>,
    pub login: Option<String>,
    pub pool: Option<String>,
    pub query_hash: Option<String>,
    pub statement_id: Option<String>,
    pub command: Option<QueryText>,
}

impl HistoryRow {
    pub fn cu_seconds(&self) -> Result<f64, NoEstimate> {
        cost::cu_seconds(self.cpu_ms, self.accelerated)
    }

    pub fn succeeded(&self) -> bool {
        self.status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("succeeded"))
    }
}

/// One entry per row, in order.
pub fn read(rows: &Rows) -> Vec<HistoryRow> {
    rows.iter()
        .map(|r| HistoryRow {
            start: r.time("start_time"),
            end: r.time("end_time"),
            status: r.string("status"),
            elapsed_ms: r.whole("total_elapsed_time_ms"),
            cpu_ms: r.whole("allocated_cpu_time_ms"),
            remote_mb: r.number("data_scanned_remote_storage_mb"),
            memory_mb: r.number("data_scanned_memory_mb"),
            disk_mb: r.number("data_scanned_disk_mb"),
            cache: match r.whole("result_cache_hit") {
                Some(2) => Some(CacheUse::Hit),
                Some(1) => Some(CacheUse::Filled),
                Some(0) => Some(CacheUse::NotUsed),
                _ => None,
            },
            accelerated: r.flag("is_accelerated"),
            login: r.string("login_name"),
            pool: r.string("sql_pool_name"),
            query_hash: r.string("query_hash"),
            statement_id: r.string("statement_id"),
            command: QueryText::read(&r, "command", TEXT_LIMIT),
        })
        .collect()
}

/// How current a history listing is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    /// The newest finished query, this many minutes before the read.
    Newest { at: DateTime<Utc>, minutes: i64 },
    /// Nothing listed. That does not prove nothing ran: the last
    /// [`INSIGHTS_DELAY_MINUTES`] may not have been reported yet.
    Nothing,
}

pub fn freshness(rows: &[HistoryRow], read_at: DateTime<Utc>) -> Freshness {
    match rows.iter().filter_map(|r| r.end).max() {
        Some(at) => Freshness::Newest {
            at,
            minutes: (read_at - at).num_minutes().max(0),
        },
        None => Freshness::Nothing,
    }
}

/// The part of `from..to` Query Insights can no longer or not yet answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gaps {
    pub starts_before_retention: bool,
    pub ends_inside_delay: bool,
}

pub fn gaps(from: DateTime<Utc>, to: DateTime<Utc>, now: DateTime<Utc>) -> Gaps {
    Gaps {
        starts_before_retention: from < now - Duration::days(INSIGHTS_KEEP_DAYS),
        ends_inside_delay: to > now - Duration::minutes(INSIGHTS_DELAY_MINUTES),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheSummary {
    pub hits: usize,
    pub filled: usize,
    pub not_used: usize,
    pub unknown: usize,
}

pub fn cache_summary(rows: &[HistoryRow]) -> CacheSummary {
    let mut out = CacheSummary::default();
    for row in rows {
        match row.cache {
            Some(CacheUse::Hit) => out.hits += 1,
            Some(CacheUse::Filled) => out.filled += 1,
            Some(CacheUse::NotUsed) => out.not_used += 1,
            None => out.unknown += 1,
        }
    }
    out
}

/// Why a run's time may not be comparable with another run's.
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/result-set-caching>
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunNote {
    /// Answered from the result cache: measures the cache, not the query.
    FromResultCache,
    /// Did the full work and filled the cache, so the next identical run
    /// may be answered from it.
    FilledResultCache,
    /// Read from OneLake; a later run can find the data in memory or on
    /// local disk and be faster.
    ColdRead,
    /// Read only data already in memory or on local disk.
    WarmRead,
}

pub fn run_notes(row: &HistoryRow) -> Vec<RunNote> {
    let mut out = Vec::new();
    match row.cache {
        // A cached answer scans nothing, so scan notes would mislead.
        Some(CacheUse::Hit) => return vec![RunNote::FromResultCache],
        Some(CacheUse::Filled) => out.push(RunNote::FilledResultCache),
        _ => {}
    }
    let local = row.memory_mb.unwrap_or(0.0) + row.disk_mb.unwrap_or(0.0);
    match row.remote_mb {
        Some(mb) if mb > 0.0 => out.push(RunNote::ColdRead),
        Some(_) if local > 0.0 => out.push(RunNote::WarmRead),
        _ => {}
    }
    out
}

/// Added to the end of a query, keeps it out of the result cache.
pub const NO_RESULT_CACHE_HINT: &str = "OPTION (USE HINT ('DISABLE_RESULT_SET_CACHE'))";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::sample;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap()
    }

    #[test]
    fn text_and_acceleration_are_asked_for_only_when_wanted() {
        let bare = Columns {
            text: false,
            acceleration: false,
        };
        let sql = history_sql(Window::LastHours(24), 100, bare);
        assert!(!sql.contains("command") && !sql.contains("is_accelerated"));
        let all = Columns {
            text: true,
            acceleration: true,
        };
        let sql = history_sql(Window::LastHours(9999), 0, all);
        assert!(sql.contains("AS command") && sql.contains("is_accelerated"));
        assert!(sql.contains("TOP (1)") && sql.contains("HOUR, -720"));
    }

    #[test]
    fn a_run_without_a_status_is_not_counted_as_failed() {
        assert!(top_cpu_sql(24, 10).contains("WHEN status <> 'Succeeded' THEN 1 ELSE 0"));
    }

    #[test]
    fn an_interval_matches_by_overlap() {
        let sql = history_sql(
            Window::Overlapping(now() - Duration::hours(1), now()),
            10,
            Columns {
                text: false,
                acceleration: true,
            },
        );
        assert!(
            sql.contains("start_time < '2026-12-20T10:00:00' AND end_time > '2026-12-20T09:00:00'")
        );
    }

    #[test]
    fn freshness_uses_the_newest_end_and_never_goes_negative() {
        let row = |minutes: i64| HistoryRow {
            end: Some(now() - Duration::minutes(minutes)),
            ..HistoryRow::default()
        };
        assert_eq!(
            freshness(&[row(90), row(20), HistoryRow::default()], now()),
            Freshness::Newest {
                at: now() - Duration::minutes(20),
                minutes: 20
            }
        );
        assert!(matches!(
            freshness(&[row(-3)], now()),
            Freshness::Newest { minutes: 0, .. }
        ));
        assert_eq!(freshness(&[], now()), Freshness::Nothing);
    }

    #[test]
    fn gaps_name_both_ends() {
        let g = gaps(now() - Duration::days(31), now(), now());
        assert!(g.starts_before_retention && g.ends_inside_delay);
        let g = gaps(now() - Duration::days(2), now() - Duration::days(1), now());
        assert_eq!(g, Gaps::default());
    }

    #[test]
    fn a_cached_answer_gets_no_scan_note() {
        let mut row = HistoryRow {
            cache: Some(CacheUse::Hit),
            remote_mb: Some(5.0),
            ..HistoryRow::default()
        };
        assert_eq!(run_notes(&row), [RunNote::FromResultCache]);
        row.cache = Some(CacheUse::Filled);
        assert_eq!(
            run_notes(&row),
            [RunNote::FilledResultCache, RunNote::ColdRead]
        );
        row.cache = None;
        row.remote_mb = Some(0.0);
        assert!(run_notes(&row).is_empty(), "nothing scanned anywhere");
        row.disk_mb = Some(2.0);
        assert_eq!(run_notes(&row), [RunNote::WarmRead]);
    }

    #[test]
    fn the_sample_reads_whole() {
        let rows = read(&sample::history(now()));
        assert!(rows.len() > 20);
        assert!(rows.iter().all(|r| r.start.is_some() && r.end.is_some()));
        let cache = cache_summary(&rows);
        assert!(cache.hits > 0 && cache.unknown == 0);
        assert!(
            rows.iter().any(|r| r.cu_seconds().is_err()),
            "one has no CPU"
        );
    }
}
