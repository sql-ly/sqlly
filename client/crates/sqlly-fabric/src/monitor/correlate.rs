//! Which queries ran while the capacity was busy. Matching is by time:
//! Microsoft documents that the Capacity Metrics app's Operation Id no
//! longer maps to a warehouse query's statement ID.
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/how-to-observe-utilization>

use chrono::{DateTime, Duration, Timelike, Utc};

use super::capacity_history::CapacityHour;
use super::history::HistoryRow;
use super::pools::PressureSpan;

#[derive(Clone, Debug, PartialEq)]
pub struct Hour {
    pub start: DateTime<Utc>,
    /// Estimated CU seconds of the queries that ran in this hour, each
    /// spread evenly over its own run time.
    pub cu_seconds: f64,
    pub queries: usize,
    /// Of those, the ones without an estimate.
    pub no_estimate: usize,
    pub pressure: bool,
    /// Average use of the capacity by everything on it, where known.
    pub capacity_pct: Option<f64>,
}

pub fn hour_of(at: DateTime<Utc>) -> DateTime<Utc> {
    at - Duration::seconds(i64::from(at.minute() * 60 + at.second()))
        - Duration::nanoseconds(i64::from(at.nanosecond() % 1_000_000_000))
}

/// The part of `row`'s run inside `from..to`, from 0 to 1. A run with no
/// length counts whole in the hour it started.
fn share(row: &HistoryRow, from: DateTime<Utc>, to: DateTime<Utc>) -> Option<f64> {
    let (start, end) = (row.start?, row.end?);
    if end <= start {
        return (start >= from && start < to).then_some(1.0);
    }
    let inside = end.min(to) - start.max(from);
    let whole = (end - start).num_milliseconds().max(1) as f64;
    (inside > Duration::zero()).then(|| (inside.num_milliseconds() as f64 / whole).min(1.0))
}

/// From when on `rows` hold every query, if the read stopped at its `limit`.
/// Rows are read newest first, so earlier hours of a [`timeline`] are not
/// known, however quiet they look.
pub fn complete_from(rows: &[HistoryRow], limit: usize) -> Option<DateTime<Utc>> {
    (limit > 0 && rows.len() >= limit)
        .then(|| rows.iter().filter_map(|r| r.start).min())
        .flatten()
}

/// The last `hours` full or running hours up to `now`, oldest first.
pub fn timeline(
    rows: &[HistoryRow],
    pressure: &[PressureSpan],
    capacity: &[CapacityHour],
    hours: u32,
    now: DateTime<Utc>,
) -> Vec<Hour> {
    let last = hour_of(now);
    (0..i64::from(hours.clamp(1, 720)))
        .rev()
        .map(|back| {
            let start = last - Duration::hours(back);
            let end = start + Duration::hours(1);
            let mut hour = Hour {
                start,
                cu_seconds: 0.0,
                queries: 0,
                no_estimate: 0,
                pressure: pressure.iter().any(|p| p.overlaps(start, end)),
                capacity_pct: capacity
                    .iter()
                    .find(|c| c.hour == start)
                    .map(|c| c.average_pct),
            };
            for row in rows {
                let Some(part) = share(row, start, end) else {
                    continue;
                };
                hour.queries += 1;
                match row.cu_seconds() {
                    Ok(cu) => hour.cu_seconds += cu * part,
                    Err(_) => hour.no_estimate += 1,
                }
            }
            hour
        })
        .collect()
}

/// Indexes of the rows that overlap `from..to`, largest estimated use in
/// that interval first; rows without an estimate come last.
pub fn overlapping(rows: &[HistoryRow], from: DateTime<Utc>, to: DateTime<Utc>) -> Vec<usize> {
    let mut out: Vec<(usize, f64)> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let part = share(row, from, to)?;
            Some((i, row.cu_seconds().map_or(-1.0, |cu| cu * part)))
        })
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out.into_iter().map(|(i, _)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, h, m, 0).unwrap()
    }

    fn row(from: DateTime<Utc>, to: DateTime<Utc>, cpu: Option<i64>) -> HistoryRow {
        HistoryRow {
            start: Some(from),
            end: Some(to),
            cpu_ms: cpu,
            accelerated: Some(false),
            ..HistoryRow::default()
        }
    }

    #[test]
    fn a_run_across_two_hours_is_split_and_adds_up() {
        let rows = [row(t(9, 45), t(10, 45), Some(100_000))];
        let line = timeline(&rows, &[], &[], 3, t(10, 50));
        let cu: Vec<f64> = line.iter().map(|h| h.cu_seconds).collect();
        assert_eq!(line[0].start, t(8, 0));
        assert_eq!(cu[0], 0.0);
        assert!((cu[1] - 13.45).abs() < 1e-6 && (cu[2] - 40.35).abs() < 1e-6);
        assert_eq!(line.iter().map(|h| h.queries).sum::<usize>(), 2);
    }

    #[test]
    fn a_full_read_tells_from_when_on_it_is_complete() {
        let rows = [row(t(10, 0), t(10, 5), None), row(t(9, 30), t(9, 40), None)];
        assert_eq!(complete_from(&rows, 2), Some(t(9, 30)));
        assert_eq!(complete_from(&rows, 3), None);
        assert_eq!(complete_from(&[], 0), None);
    }

    #[test]
    fn an_instant_run_counts_once() {
        let rows = [row(t(10, 0), t(10, 0), Some(1000))];
        let line = timeline(&rows, &[], &[], 2, t(10, 30));
        assert_eq!((line[0].queries, line[1].queries), (0, 1));
        assert!((line[1].cu_seconds - 0.538).abs() < 1e-9);
    }

    #[test]
    fn overlap_ranks_by_use_and_keeps_unknowns() {
        let rows = [
            row(t(10, 0), t(10, 5), None),
            row(t(10, 0), t(10, 5), Some(10)),
            row(t(10, 0), t(10, 5), Some(1000)),
            row(t(8, 0), t(9, 0), Some(9000)),
        ];
        assert_eq!(overlapping(&rows, t(10, 0), t(11, 0)), [2, 1, 0]);
    }

    #[test]
    fn pressure_and_capacity_land_on_their_hour() {
        let span = PressureSpan {
            pool: "SELECT".into(),
            from: t(9, 10),
            to: Some(t(9, 20)),
        };
        let hour = CapacityHour {
            hour: t(10, 0),
            average_pct: 80.0,
            ..CapacityHour::default()
        };
        let line = timeline(&[], &[span], &[hour], 2, t(10, 30));
        assert_eq!((line[0].pressure, line[0].capacity_pct), (true, None));
        assert_eq!(
            (line[1].pressure, line[1].capacity_pct),
            (false, Some(80.0))
        );
    }
}
