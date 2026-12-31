//! SQL pool pressure from `queryinsights.sql_pool_insights`.
//! <https://learn.microsoft.com/en-us/sql/relational-databases/system-views/queryinsights-sql-pool-insights-transact-sql?view=fabric>

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};

use super::rows::Rows;

/// Rows the read returns at most.
pub const ROW_CAP: usize = 5_000;

/// Pool events, newest first. `DISTINCT` because warehouse snapshots make
/// the view repeat rows (a documented known issue).
pub fn pools_sql(hours: u32) -> String {
    format!(
        "SELECT DISTINCT TOP ({ROW_CAP})
    CONVERT(varchar(23), timestamp, 126) AS event_time,
    sql_pool_name,
    is_pool_under_pressure,
    max_resource_percentage,
    is_optimized_for_reads,
    current_workspace_capacity,
    vnodes_used,
    max_vnodes_available
FROM queryinsights.sql_pool_insights
WHERE timestamp >= DATEADD(HOUR, -{}, GETUTCDATE())
ORDER BY event_time DESC;
",
        hours.clamp(1, 720)
    )
}

/// A stretch from the event that reported pressure to the next event that
/// did not.
#[derive(Clone, Debug, PartialEq)]
pub struct PressureSpan {
    pub pool: String,
    pub from: DateTime<Utc>,
    /// `None` when no later event ended it.
    pub to: Option<DateTime<Utc>>,
}

impl PressureSpan {
    pub fn overlaps(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
        self.from < to && self.to.is_none_or(|end| end > from)
    }

    pub fn length(&self) -> Option<Duration> {
        self.to.map(|to| to - self.from)
    }
}

/// Pressure per pool, newest first. The view writes a row when something
/// changes, not at a steady pace, so pressure that began before the first
/// row read is not seen, a quiet stretch is not proof of calm,
/// and no "share of time" is worked out.
pub fn pressure(rows: &Rows) -> Vec<PressureSpan> {
    let mut pools: BTreeMap<String, Vec<(DateTime<Utc>, bool)>> = BTreeMap::new();
    for row in rows.iter() {
        if let (Some(pool), Some(at), Some(pressed)) = (
            row.string("sql_pool_name"),
            row.time("event_time"),
            row.flag("is_pool_under_pressure"),
        ) {
            pools.entry(pool).or_default().push((at, pressed));
        }
    }
    let mut out = Vec::new();
    for (pool, mut events) in pools {
        events.sort();
        let mut since = None;
        for (at, pressed) in events {
            match (pressed, since) {
                (true, None) => since = Some(at),
                (false, Some(from)) => {
                    out.push(PressureSpan {
                        pool: pool.clone(),
                        from,
                        to: Some(at),
                    });
                    since = None;
                }
                _ => {}
            }
        }
        if let Some(from) = since {
            out.push(PressureSpan {
                pool,
                from,
                to: None,
            });
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.from));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::rows::parse_time;

    fn rows(events: &[(&str, &str, &str)]) -> Rows {
        Rows::new(
            &["event_time", "sql_pool_name", "is_pool_under_pressure"],
            events
                .iter()
                .map(|(at, pool, on)| {
                    vec![
                        Some(format!("2026-12-20T{at}:00.000")),
                        Some(pool.to_string()),
                        Some(on.to_string()),
                    ]
                })
                .collect(),
        )
    }

    #[test]
    fn repeated_events_make_one_span_per_pool() {
        let spans = pressure(&rows(&[
            ("10:20", "SELECT", "false"),
            ("10:05", "SELECT", "1"),
            ("10:00", "SELECT", "true"),
            ("10:10", "NON SELECT", "0"),
        ]));
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].length(), Some(Duration::minutes(20)));
    }

    #[test]
    fn pressure_nothing_ended_stays_open() {
        let spans = pressure(&rows(&[("10:00", "SELECT", "1")]));
        assert_eq!((spans[0].to, spans[0].length()), (None, None));
        let t = |s| parse_time(s).unwrap();
        assert!(spans[0].overlaps(t("2026-12-20T11:00:00"), t("2026-12-20T12:00:00")));
        assert!(!spans[0].overlaps(t("2026-12-20T08:00:00"), t("2026-12-20T10:00:00")));
    }

    #[test]
    fn the_read_drops_repeated_rows() {
        assert!(pools_sql(24).starts_with("SELECT DISTINCT"));
    }
}
