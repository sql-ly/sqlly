//! Plan against plan for a SQL database in Fabric, which keeps Query Store.
//! <https://learn.microsoft.com/en-us/sql/relational-databases/system-catalog-views/sys-query-store-runtime-stats-transact-sql>

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::query_text::{EXAMPLE_LIMIT, QueryText};
use super::rows::Rows;

/// Rows the read returns at most.
pub const ROW_CAP: usize = 5_000;
/// Successful runs each plan needs before two plans are compared.
pub const MIN_RUNS: i64 = 5;
const SLOWER_RATIO: f64 = 1.5;
const SLOWER_BY_MS: f64 = 100.0;

/// Per-plan averages over the last `days`, for queries with more than one
/// plan. Durations in Query Store are in microseconds. Its times carry an
/// offset, always +00:00, which has to go before 23 characters are cut off.
pub fn plans_sql(days: u32, with_text: bool) -> String {
    let days = days.clamp(1, 90);
    let text = if with_text {
        format!("LEFT(qt.query_sql_text, {EXAMPLE_LIMIT})")
    } else {
        "CAST(NULL AS nvarchar(1))".to_string()
    };
    format!(
        "WITH plans AS (
    SELECT p.query_id, p.plan_id, MAX(CAST(p.is_forced_plan AS int)) AS is_forced_plan,
        SUM(rs.count_executions) AS runs,
        SUM(rs.avg_duration * rs.count_executions) / SUM(rs.count_executions) / 1000.0 AS avg_ms,
        SUM(rs.avg_cpu_time * rs.count_executions) / SUM(rs.count_executions) / 1000.0 AS avg_cpu_ms,
        MIN(rs.first_execution_time) AS first_run,
        MAX(rs.last_execution_time) AS last_run
    FROM sys.query_store_plan AS p
    JOIN sys.query_store_runtime_stats AS rs ON rs.plan_id = p.plan_id
    WHERE rs.execution_type = 0
      AND rs.count_executions > 0
      AND rs.last_execution_time >= DATEADD(DAY, -{days}, SYSUTCDATETIME())
    GROUP BY p.query_id, p.plan_id
), counted AS (
    SELECT query_id, plan_id, is_forced_plan, runs, avg_ms, avg_cpu_ms, first_run, last_run,
        COUNT(*) OVER (PARTITION BY query_id) AS plan_count
    FROM plans
)
SELECT TOP ({ROW_CAP})
    c.query_id,
    c.plan_id,
    c.is_forced_plan,
    c.runs,
    c.avg_ms,
    c.avg_cpu_ms,
    CONVERT(varchar(23), CAST(c.first_run AS datetime2(3)), 126) AS first_run,
    CONVERT(varchar(23), CAST(c.last_run AS datetime2(3)), 126) AS last_run,
    {text} AS command
FROM counted AS c
JOIN sys.query_store_query AS q ON q.query_id = c.query_id
JOIN sys.query_store_query_text AS qt ON qt.query_text_id = q.query_text_id
WHERE c.plan_count > 1
ORDER BY c.query_id, c.first_run;
"
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub plan_id: i64,
    pub runs: i64,
    pub avg_ms: f64,
    pub last_run: DateTime<Utc>,
}

/// A query whose latest plan is slower than another plan it had.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanRegression {
    pub query_id: i64,
    pub current: Plan,
    pub better: Plan,
    pub command: Option<QueryText>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanReport {
    /// Largest slowdown first.
    pub slower: Vec<PlanRegression>,
    pub compared: usize,
    pub too_few_runs: usize,
    /// The read stopped at a row limit, so some queries were not looked at.
    pub cut_off: bool,
}

/// `read_cut` says that whoever ran the read left rows out.
pub fn compare(rows: &Rows, read_cut: bool) -> PlanReport {
    let mut queries: BTreeMap<i64, (Vec<Plan>, Option<QueryText>)> = BTreeMap::new();
    for row in rows.iter() {
        let (Some(query_id), Some(plan_id), Some(runs), Some(avg_ms), Some(last_run)) = (
            row.whole("query_id"),
            row.whole("plan_id"),
            row.whole("runs"),
            row.number("avg_ms"),
            row.time("last_run"),
        ) else {
            continue;
        };
        let entry = queries.entry(query_id).or_default();
        entry.0.push(Plan {
            plan_id,
            runs,
            avg_ms,
            last_run,
        });
        if entry.1.is_none() {
            entry.1 = QueryText::read(&row, "command", EXAMPLE_LIMIT);
        }
    }
    let mut out = PlanReport {
        cut_off: read_cut || rows.rows.len() >= ROW_CAP,
        ..PlanReport::default()
    };
    if out.cut_off {
        // Rows come by query, oldest plan first: the last query may lack
        // its newest plans, and an older one would be called the current.
        queries.pop_last();
    }
    for (query_id, (mut plans, command)) in queries {
        plans.sort_by_key(|p| p.last_run);
        let Some(current) = plans.pop() else {
            continue;
        };
        let better = plans
            .into_iter()
            .filter(|p| p.runs >= MIN_RUNS)
            .min_by(|a, b| a.avg_ms.total_cmp(&b.avg_ms));
        let Some(better) = better.filter(|_| current.runs >= MIN_RUNS) else {
            out.too_few_runs += 1;
            continue;
        };
        out.compared += 1;
        if current.avg_ms >= better.avg_ms * SLOWER_RATIO
            && current.avg_ms - better.avg_ms >= SLOWER_BY_MS
        {
            out.slower.push(PlanRegression {
                query_id,
                current,
                better,
                command,
            });
        }
    }
    out.slower.sort_by(|a, b| {
        let gain = |r: &PlanRegression| r.current.avg_ms - r.better.avg_ms;
        gain(b).total_cmp(&gain(a))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(plans: &[(i64, i64, i64, f64, &str)]) -> Rows {
        Rows::new(
            &["query_id", "plan_id", "runs", "avg_ms", "last_run"],
            plans
                .iter()
                .map(|(q, p, runs, ms, last)| {
                    vec![
                        Some(q.to_string()),
                        Some(p.to_string()),
                        Some(runs.to_string()),
                        Some(ms.to_string()),
                        Some(format!("2026-12-{last}T10:00:00.000")),
                    ]
                })
                .collect(),
        )
    }

    #[test]
    fn the_latest_plan_is_compared_with_the_best_earlier_one() {
        let r = compare(
            &rows(&[
                (1, 10, 50, 200.0, "01"),
                (1, 11, 50, 300.0, "05"),
                (1, 12, 9, 900.0, "10"),
            ]),
            false,
        );
        assert_eq!(r.slower.len(), 1);
        assert_eq!(
            (r.slower[0].current.plan_id, r.slower[0].better.plan_id),
            (12, 10)
        );
    }

    #[test]
    fn a_full_read_is_marked_and_its_last_query_dropped() {
        let mut full: Vec<(i64, i64, i64, f64, &str)> = (0..ROW_CAP as i64 - 2)
            .map(|p| (1, p, 1, 1.0, "01"))
            .collect();
        full.extend([(2, 1, 50, 100.0, "01"), (2, 2, 50, 900.0, "02")]);
        let r = compare(&rows(&full), false);
        assert!(r.cut_off && r.slower.is_empty());
        assert!(!compare(&rows(&full[1..]), false).cut_off);
    }

    #[test]
    fn a_read_cut_by_its_runner_does_not_call_an_older_plan_current() {
        // Query 2 has a fast third plan, which the cut left out.
        let read = rows(&[
            (1, 10, 50, 100.0, "01"),
            (1, 11, 50, 900.0, "02"),
            (2, 20, 50, 100.0, "01"),
            (2, 21, 50, 900.0, "02"),
        ]);
        let r = compare(&read, true);
        assert!(r.cut_off);
        assert_eq!((r.compared, r.slower[0].query_id), (1, 1));
    }

    #[test]
    fn times_lose_their_offset_before_they_are_cut() {
        let sql = plans_sql(7, false);
        assert!(sql.contains("CAST(c.last_run AS datetime2(3))"));
        assert!(sql.contains("TOP (5000)"));
    }

    #[test]
    fn a_faster_new_plan_is_fine_and_a_rare_plan_is_no_evidence() {
        let r = compare(
            &rows(&[
                (1, 10, 50, 900.0, "01"),
                (1, 11, 50, 200.0, "05"),
                (2, 20, 2, 10.0, "01"),
                (2, 21, 50, 900.0, "05"),
                (3, 30, 50, 10.0, "01"),
                (3, 31, 1, 900.0, "05"),
            ]),
            false,
        );
        assert_eq!((r.slower.len(), r.compared, r.too_few_runs), (0, 1, 2));
    }
}
