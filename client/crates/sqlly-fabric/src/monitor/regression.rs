//! Query shapes that became slower. Query Insights has no plan identity, so
//! this compares run times of the same query shape (`query_hash`), not
//! plans; [`super::plan_store`] compares plans where they are kept.

use std::collections::BTreeMap;

use super::query_text::{EXAMPLE_LIMIT, QueryText};
use super::rows::{Rows, median};

/// Runs each side needs before the two are compared.
pub const MIN_RUNS: usize = 5;
/// Newest runs per shape and side that are read.
pub const RUNS_PER_SIDE: usize = 40;
/// Rows one read may return; a full read may have cut shapes off.
pub const ROW_CAP: usize = 20_000;

/// Slower means at least this many times the earlier median...
const SLOWER_RATIO: f64 = 1.5;
/// ...and at least this much in time, so a jump from 5 to 10 ms is no news.
const SLOWER_BY_MS: f64 = 500.0;
/// CPU growth that counts as the query doing more work.
const MORE_CPU_RATIO: f64 = 1.3;

/// Successful runs of the last `recent_days` and the `baseline_days` before
/// them. Runs answered from the result cache are left out: they would make
/// either side look fast.
pub fn runs_sql(recent_days: u32, baseline_days: u32, with_text: bool) -> String {
    let recent = recent_days.clamp(1, 15);
    let whole = recent + baseline_days.clamp(1, 30 - recent);
    let text = if with_text {
        format!("CASE WHEN run_number = 1 THEN LEFT(command, {EXAMPLE_LIMIT}) END")
    } else {
        "CAST(NULL AS varchar(1))".to_string()
    };
    let command = if with_text { ", command" } else { "" };
    format!(
        "WITH runs AS (
    SELECT query_hash, start_time, total_elapsed_time_ms, allocated_cpu_time_ms{command},
        CASE WHEN start_time >= DATEADD(DAY, -{recent}, GETUTCDATE()) THEN 1 ELSE 0 END AS is_recent
    FROM queryinsights.exec_requests_history
    WHERE start_time >= DATEADD(DAY, -{whole}, GETUTCDATE())
      AND status = 'Succeeded'
      AND COALESCE(result_cache_hit, 0) <> 2
      AND query_hash IS NOT NULL
), numbered AS (
    SELECT query_hash, total_elapsed_time_ms, allocated_cpu_time_ms{command}, is_recent,
        ROW_NUMBER() OVER (PARTITION BY query_hash, is_recent ORDER BY start_time DESC) AS run_number
    FROM runs
)
SELECT TOP ({ROW_CAP})
    query_hash,
    is_recent,
    total_elapsed_time_ms,
    allocated_cpu_time_ms,
    {text} AS command
FROM numbered
WHERE run_number <= {RUNS_PER_SIDE}
ORDER BY query_hash, is_recent, run_number;
"
    )
}

/// What the extra time went to, as far as CPU shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// CPU grew too: more data, or a different plan.
    MoreWork,
    /// CPU did not grow: waiting, such as on a busy pool or a lock.
    Waiting,
    /// No CPU figures to tell.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Slower {
    pub query_hash: String,
    pub baseline_ms: f64,
    pub recent_ms: f64,
    pub baseline_runs: usize,
    pub recent_runs: usize,
    pub cause: Cause,
    pub command: Option<QueryText>,
}

impl Slower {
    pub fn ratio(&self) -> f64 {
        self.recent_ms / self.baseline_ms.max(1.0)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Worst first.
    pub slower: Vec<Slower>,
    pub compared: usize,
    /// Shapes with fewer than [`MIN_RUNS`] runs on either side.
    pub too_few_runs: usize,
    /// The read stopped at a row limit, so some shapes were not looked at.
    pub cut_off: bool,
}

#[derive(Default)]
struct Side {
    elapsed: Vec<f64>,
    cpu: Vec<f64>,
}

/// `read_cut` says that whoever ran the read left rows out.
pub fn compare(rows: &Rows, read_cut: bool) -> Report {
    let mut shapes: BTreeMap<String, ([Side; 2], Option<QueryText>)> = BTreeMap::new();
    for row in rows.iter() {
        let (Some(hash), Some(recent)) = (row.string("query_hash"), row.flag("is_recent")) else {
            continue;
        };
        let (sides, command) = shapes.entry(hash).or_default();
        let side = &mut sides[usize::from(recent)];
        side.elapsed.extend(row.number("total_elapsed_time_ms"));
        side.cpu.extend(row.number("allocated_cpu_time_ms"));
        if command.is_none() {
            *command = QueryText::read(&row, "command", EXAMPLE_LIMIT);
        }
    }
    let cut_off = read_cut || rows.rows.len() >= ROW_CAP;
    if cut_off {
        // Rows are ordered by shape, so the last one may be incomplete.
        shapes.pop_last();
    }
    let mut out = Report {
        cut_off,
        ..Report::default()
    };
    for (query_hash, ([mut before, mut after], command)) in shapes {
        let (baseline_runs, recent_runs) = (before.elapsed.len(), after.elapsed.len());
        if baseline_runs < MIN_RUNS || recent_runs < MIN_RUNS {
            out.too_few_runs += 1;
            continue;
        }
        let (Some(baseline_ms), Some(recent_ms)) =
            (median(&mut before.elapsed), median(&mut after.elapsed))
        else {
            continue;
        };
        out.compared += 1;
        // `before.elapsed` is sorted by `median`: a usual slow run of the
        // earlier period is not a regression.
        let usual_slow = before.elapsed[(baseline_runs - 1) * 3 / 4];
        if recent_ms < baseline_ms * SLOWER_RATIO
            || recent_ms - baseline_ms < SLOWER_BY_MS
            || recent_ms <= usual_slow
        {
            continue;
        }
        let cause = match (median(&mut before.cpu), median(&mut after.cpu)) {
            (Some(b), Some(a)) if a > b * MORE_CPU_RATIO => Cause::MoreWork,
            (Some(_), Some(_)) => Cause::Waiting,
            _ => Cause::Unknown,
        };
        out.slower.push(Slower {
            query_hash,
            baseline_ms,
            recent_ms,
            baseline_runs,
            recent_runs,
            cause,
            command,
        });
    }
    out.slower.sort_by(|a, b| b.ratio().total_cmp(&a.ratio()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(sides: &[(&str, bool, &[i64], i64)]) -> Rows {
        let mut out = Vec::new();
        for (hash, recent, times, cpu) in sides {
            for ms in *times {
                out.push(vec![
                    Some(hash.to_string()),
                    Some(i32::from(*recent).to_string()),
                    Some(ms.to_string()),
                    Some(cpu.to_string()),
                ]);
            }
        }
        Rows::new(
            &[
                "query_hash",
                "is_recent",
                "total_elapsed_time_ms",
                "allocated_cpu_time_ms",
            ],
            out,
        )
    }

    fn compare_all(rows: &Rows) -> Report {
        compare(rows, false)
    }

    #[test]
    fn a_read_cut_by_its_runner_loses_its_last_shape() {
        let read = rows(&[
            ("a", false, &[1000; 6], 1),
            ("a", true, &[4000; 6], 1),
            ("b", false, &[1000; 6], 1),
            ("b", true, &[4000; 6], 1),
        ]);
        assert_eq!(compare(&read, false).slower.len(), 2);
        let r = compare(&read, true);
        assert!(r.cut_off);
        assert_eq!((r.compared, r.slower[0].query_hash.as_str()), (1, "a"));
    }

    #[test]
    fn the_first_text_of_a_shape_stays() {
        let mut read = rows(&[("a", false, &[1000; 5], 1), ("a", true, &[4000; 5], 1)]);
        read.columns.push("command".into());
        for (n, row) in read.rows.iter_mut().enumerate() {
            row.push(Some(if n == 0 { "SELECT 1" } else { "later" }.into()));
        }
        let command = compare(&read, false).slower.remove(0).command.unwrap();
        assert_eq!((command.text.as_str(), command.cut), ("SELECT 1", false));
    }

    #[test]
    fn a_slower_shape_is_reported_with_its_cause() {
        let r = compare_all(&rows(&[
            ("work", false, &[1000; 6], 1000),
            ("work", true, &[4000; 6], 4000),
            ("wait", false, &[1000; 6], 1000),
            ("wait", true, &[2000; 6], 1000),
        ]));
        let got: Vec<_> = r
            .slower
            .iter()
            .map(|s| (s.query_hash.as_str(), s.cause))
            .collect();
        assert_eq!(got, [("work", Cause::MoreWork), ("wait", Cause::Waiting)]);
        assert_eq!(r.compared, 2);
    }

    #[test]
    fn too_few_runs_on_either_side_is_not_a_verdict() {
        let r = compare_all(&rows(&[
            ("a", false, &[1000; 4], 1),
            ("a", true, &[9000; 9], 1),
            ("b", false, &[1000; 9], 1),
            ("b", true, &[9000; 1], 1),
            ("new", true, &[9000; 9], 1),
        ]));
        assert_eq!((r.slower.len(), r.compared, r.too_few_runs), (0, 0, 3));
    }

    #[test]
    fn one_outlier_a_small_change_and_usual_noise_are_not_regressions() {
        let r = compare_all(&rows(&[
            ("outlier", false, &[1000; 5], 1),
            ("outlier", true, &[1000, 1000, 1000, 1000, 90_000], 1),
            ("tiny", false, &[5; 5], 1),
            ("tiny", true, &[50; 5], 1),
            ("noisy", false, &[1000, 1000, 1000, 9000, 9000], 1),
            ("noisy", true, &[2000; 5], 1),
        ]));
        assert_eq!((r.slower.len(), r.compared), (0, 3));
    }

    #[test]
    fn a_full_read_is_marked_and_its_last_shape_dropped() {
        let full = vec![100_i64; ROW_CAP];
        let r = compare_all(&rows(&[("a", true, &full, 1)]));
        assert!(r.cut_off);
        assert_eq!((r.compared, r.too_few_runs), (0, 0));
    }

    #[test]
    fn the_read_leaves_cached_runs_out_and_stays_inside_retention() {
        let sql = runs_sql(7, 90, false);
        assert!(sql.contains("COALESCE(result_cache_hit, 0) <> 2"));
        assert!(sql.contains("DAY, -30") && !sql.contains("command,"));
        assert!(runs_sql(7, 21, true).contains("LEFT(command, 1000)"));
    }
}
