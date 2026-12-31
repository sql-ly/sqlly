//! Synthetic rows for the sample tenant, in the shape each query returns.

use chrono::{DateTime, Duration, Utc};

use super::rows::Rows;

const USERS: [&str; 3] = [
    "dana@larkspur.example",
    "omar@larkspur.example",
    "svc-reporting@larkspur.example",
];

/// (hash, text, usual time in ms, CPU per ms of run time)
const QUERIES: [(&str, &str, i64, i64); 4] = [
    (
        "0x1F0A",
        "SELECT region, SUM(amount) FROM dbo.fact_sales GROUP BY region",
        2400,
        6,
    ),
    (
        "0x2B7C",
        "SELECT TOP 100 * FROM dbo.dim_customer WHERE country = 'NZ'",
        700,
        2,
    ),
    (
        "0x3D55",
        "SELECT d.month, SUM(s.amount) FROM dbo.fact_sales s JOIN dbo.dim_date d ON d.id = s.date_id GROUP BY d.month",
        5200,
        8,
    ),
    (
        "0x4E91",
        "INSERT INTO dbo.agg_daily SELECT * FROM stage.agg_daily",
        9000,
        4,
    ),
];

fn iso(t: DateTime<Utc>) -> Option<String> {
    Some(t.format("%Y-%m-%dT%H:%M:%S%.3f").to_string())
}

fn text(v: impl ToString) -> Option<String> {
    Some(v.to_string())
}

pub fn live(now: DateTime<Utc>) -> Rows {
    let row = |id: i64,
               user: usize,
               status: &str,
               seconds: Option<i64>,
               blocked: i64,
               open: i64,
               query: usize| {
        let ran = seconds.is_some();
        vec![
            text(id),
            text(USERS[user]),
            text("SQLLY"),
            text(status),
            ran.then(|| "SELECT".to_string()),
            iso(now - Duration::minutes(40)),
            seconds.and_then(|s| iso(now - Duration::seconds(s))),
            seconds.map(|s| (s * 1000).to_string()),
            seconds.map(|s| (s * 3500).to_string()),
            (blocked > 0).then(|| "LCK_M_IX".to_string()),
            ran.then(|| blocked.to_string()),
            text(open),
            None,
            ran.then(|| QUERIES[query].1.to_string()),
        ]
    };
    Rows::new(
        &[
            "session_id",
            "login_name",
            "program_name",
            "status",
            "command",
            "login_time",
            "start_time",
            "elapsed_ms",
            "cpu_ms",
            "wait_type",
            "blocking_session_id",
            "open_transaction_count",
            "statement_id",
            "query_text",
        ],
        vec![
            row(63, 2, "suspended", Some(184), 71, 1, 3),
            row(58, 0, "running", Some(42), 0, 0, 2),
            row(71, 1, "sleeping", None, 0, 1, 0),
        ],
    )
}

pub fn history(now: DateTime<Utc>) -> Rows {
    let mut rows = Vec::new();
    for n in 0..60_i64 {
        let (hash, command, usual, cpu_rate) = QUERIES[(n % 4) as usize];
        // The newest entry is 18 minutes old: Query Insights lags.
        let end = now - Duration::minutes(18 + n * 23);
        let cache = match (n % 4, n % 3) {
            (1, 0) => 1,
            (1, _) => 2,
            _ => 0,
        };
        let hit = cache == 2;
        let elapsed = if hit { 90 } else { usual + (n * 37) % 400 };
        let failed = n == 7;
        // One query without CPU figures, to show a missing estimate.
        let cpu = (n != 11).then(|| if hit { 0 } else { elapsed * cpu_rate });
        rows.push(vec![
            iso(end - Duration::milliseconds(elapsed)),
            iso(end),
            text(if failed { "Failed" } else { "Succeeded" }),
            text(elapsed),
            cpu.map(|c| c.to_string()),
            text(if hit || n % 5 != 0 { 0.0 } else { 512.5 }),
            text(if hit { 0.0 } else { 220.25 }),
            text(if hit { 0.0 } else { 64.0 }),
            text((n * 113) % 5000),
            text(cache),
            text(0),
            text(USERS[(n % 3) as usize]),
            text("SQLLY"),
            text(if n % 4 == 3 { "NON SELECT" } else { "SELECT" }),
            None,
            text(if failed { 208 } else { 0 }),
            text(50 + n % 20),
            text(hash),
            text(format!("5f0c2d1a-0000-4c1e-9a77-{n:012}")),
            text(command),
        ]);
    }
    Rows::new(
        &[
            "start_time",
            "end_time",
            "status",
            "total_elapsed_time_ms",
            "allocated_cpu_time_ms",
            "data_scanned_remote_storage_mb",
            "data_scanned_memory_mb",
            "data_scanned_disk_mb",
            "row_count",
            "result_cache_hit",
            "is_accelerated",
            "login_name",
            "program_name",
            "sql_pool_name",
            "label",
            "error_code",
            "session_id",
            "query_hash",
            "statement_id",
            "command",
        ],
        rows,
    )
}

pub fn top_cpu() -> Rows {
    let rows = QUERIES
        .iter()
        .zip([(12, 0, 0), (9, 0, 6), (15, 1, 0), (15, 0, 0)])
        .map(|((hash, command, usual, rate), (runs, failed, hits))| {
            let elapsed = usual * (runs - hits);
            vec![
                text(hash),
                text(runs),
                text(failed),
                text(hits),
                text(elapsed * rate),
                text(elapsed),
                text(512.5),
                text(command),
            ]
        })
        .collect();
    let mut out = Rows::new(
        &[
            "query_hash",
            "runs",
            "failed_or_canceled",
            "cache_hits",
            "total_cpu_ms",
            "total_elapsed_ms",
            "remote_scanned_mb",
            "sample_command",
        ],
        rows,
    );
    out.rows
        .sort_by_key(|r| std::cmp::Reverse(r[4].as_deref().and_then(|c| c.parse::<i64>().ok())));
    out
}

pub fn long_running(now: DateTime<Utc>) -> Rows {
    let mut order = QUERIES;
    order.sort_by_key(|q| std::cmp::Reverse(q.2));
    Rows::new(
        &[
            "query_hash",
            "median_total_elapsed_time_ms",
            "number_of_runs",
            "last_run_start_time",
            "last_run_command",
        ],
        order
            .iter()
            .zip(1..)
            .map(|((hash, command, usual, _), n)| {
                vec![
                    text(hash),
                    text(usual),
                    text(10 + n),
                    iso(now - Duration::hours(n)),
                    text(command),
                ]
            })
            .collect(),
    )
}

pub fn frequent(now: DateTime<Utc>) -> Rows {
    Rows::new(
        &[
            "query_hash",
            "number_of_runs",
            "min_run_total_elapsed_time_ms",
            "max_run_total_elapsed_time_ms",
            "last_run_start_time",
            "last_run_command",
        ],
        QUERIES
            .iter()
            .zip(0..)
            .map(|((hash, command, usual, _), n)| {
                vec![
                    text(hash),
                    text(240 - n * 55),
                    text(usual / 2),
                    text(usual * 3),
                    iso(now - Duration::hours(n + 1)),
                    text(command),
                ]
            })
            .collect(),
    )
}

/// Runs for [`super::regression::compare`]: one shape does more work, one
/// waits, one is unchanged and one has too few runs.
pub fn regression_runs() -> Rows {
    let mut rows = Vec::new();
    let factors = [(3, 3), (1, 1), (2, 1), (1, 1)];
    for ((hash, command, usual, rate), (slower, more_cpu)) in QUERIES.into_iter().zip(factors) {
        for recent in [0_i64, 1] {
            let runs = if hash == "0x4E91" && recent == 1 {
                2
            } else {
                12
            };
            for n in 0..runs {
                let (time, cpu) = if recent == 1 {
                    (usual * slower, usual * rate * more_cpu)
                } else {
                    (usual, usual * rate)
                };
                rows.push(vec![
                    text(hash),
                    text(recent),
                    text(time + n * 11),
                    text(cpu + n * 11),
                    (n == 0).then(|| command.to_string()),
                ]);
            }
        }
    }
    Rows::new(
        &[
            "query_hash",
            "is_recent",
            "total_elapsed_time_ms",
            "allocated_cpu_time_ms",
            "command",
        ],
        rows,
    )
}

pub fn pools(now: DateTime<Utc>) -> Rows {
    let event = |minutes: i64, pool: &str, pressure: bool, used: i64| {
        vec![
            iso(now - Duration::minutes(minutes)),
            text(pool),
            text(pressure),
            text(50),
            text(pool == "SELECT"),
            text("F64"),
            text(used),
            text(16),
        ]
    };
    Rows::new(
        &[
            "event_time",
            "sql_pool_name",
            "is_pool_under_pressure",
            "max_resource_percentage",
            "is_optimized_for_reads",
            "current_workspace_capacity",
            "vnodes_used",
            "max_vnodes_available",
        ],
        vec![
            event(95, "SELECT", false, 4),
            event(118, "SELECT", true, 16),
            event(400, "NON SELECT", false, 3),
            event(431, "NON SELECT", true, 15),
            event(900, "SELECT", false, 6),
        ],
    )
}

/// Forty days of hourly use, busy in working hours and quiet at weekends.
pub fn capacity(now: DateTime<Utc>) -> Rows {
    use chrono::{Datelike, Timelike};
    let last = super::correlate::hour_of(now);
    let rows = (0..24 * 40_i64)
        .rev()
        .map(|back| {
            let hour = last - Duration::hours(back);
            let weekend = hour.weekday().num_days_from_monday() >= 5;
            let busy = (8..18).contains(&hour.hour()) && !weekend;
            let ripple = f64::from((hour.day() * 7 + hour.hour() * 3) % 20);
            let average = if busy {
                62.0 + ripple
            } else {
                14.0 + ripple / 2.0
            };
            vec![
                iso(hour),
                text(crate::sample::CAPACITY),
                text("Larkspur F64"),
                text("F64"),
                text(average),
                text(average * 1.4),
                text(120),
            ]
        })
        .collect();
    Rows::new(
        &[
            "hour",
            "capacity_id",
            "capacity_name",
            "sku",
            "average_pct",
            "peak_pct",
            "windows",
        ],
        rows,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{pools, regression};

    #[test]
    fn the_sample_shows_each_kind_of_finding() {
        let report = regression::compare(&regression_runs(), false);
        let causes: Vec<_> = report.slower.iter().map(|s| s.cause).collect();
        assert_eq!(
            causes,
            [regression::Cause::MoreWork, regression::Cause::Waiting]
        );
        assert_eq!(report.too_few_runs, 1);
        assert_eq!(pools::pressure(&super::pools(Utc::now())).len(), 2);
        assert_eq!(top_cpu().rows.len(), 4);
    }
}
