//! What is kept on this computer beyond the time Fabric keeps it: daily
//! figures per query shape and hourly capacity use. No user names, and no
//! query text unless the user turned that on.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::capacity_history::CapacityHour;
use super::query_text::{EXAMPLE_LIMIT, QueryText};
use super::rows::Rows;
use crate::model::ResourceKey;

pub const KEEP_DAYS: i64 = 400;
/// Upper bounds, so the file stays readable in one go.
pub const KEEP_QUERY_DAYS: usize = 100_000;
pub const KEEP_HOURS: usize = 50_000;

/// Successful runs of one query shape on one UTC day, without the runs
/// answered from the result cache.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryDay {
    pub item: ResourceKey,
    pub day: NaiveDate,
    pub query_hash: String,
    pub runs: i64,
    pub average_ms: f64,
    pub average_cpu_ms: Option<f64>,
    /// Only with [`Archive::keep_text`]; marked when it was cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Archive {
    /// The user's choice to keep query text. Off unless turned on.
    #[serde(default)]
    pub keep_text: bool,
    #[serde(default)]
    pub queries: Vec<QueryDay>,
    #[serde(default)]
    pub capacity: Vec<CapacityHour>,
}

/// Daily figures of the 29 whole days Query Insights still holds. Today is
/// left out, because its figure would be incomplete.
pub fn daily_sql(with_text: bool) -> String {
    let text = if with_text {
        format!("MAX(LEFT(command, {EXAMPLE_LIMIT}))")
    } else {
        "CAST(NULL AS varchar(1))".to_string()
    };
    format!(
        "SELECT TOP (20000)
    CONVERT(varchar(10), CAST(start_time AS date), 126) AS run_day,
    query_hash,
    COUNT(*) AS runs,
    AVG(CAST(total_elapsed_time_ms AS float)) AS average_ms,
    AVG(CAST(allocated_cpu_time_ms AS float)) AS average_cpu_ms,
    {text} AS command
FROM queryinsights.exec_requests_history
WHERE start_time >= DATEADD(DAY, -29, CAST(GETUTCDATE() AS date))
  AND start_time < CAST(GETUTCDATE() AS date)
  AND status = 'Succeeded'
  AND COALESCE(result_cache_hit, 0) <> 2
  AND query_hash IS NOT NULL
GROUP BY CAST(start_time AS date), query_hash
ORDER BY SUM(CAST(total_elapsed_time_ms AS float)) DESC;
"
    )
}

pub fn read_days(rows: &Rows, item: &ResourceKey) -> Vec<QueryDay> {
    rows.iter()
        .filter_map(|r| {
            Some(QueryDay {
                item: item.clone(),
                day: r.text("run_day")?.trim().parse().ok()?,
                query_hash: r.string("query_hash")?,
                runs: r.whole("runs").filter(|n| *n > 0)?,
                average_ms: r.number("average_ms")?,
                average_cpu_ms: r.number("average_cpu_ms"),
                text: QueryText::read(&r, "command", EXAMPLE_LIMIT).map(|t| t.shown()),
            })
        })
        .collect()
}

impl Archive {
    /// Turning text off also removes the text already kept.
    pub fn set_keep_text(&mut self, keep: bool) {
        self.keep_text = keep;
        if !keep {
            for q in &mut self.queries {
                q.text = None;
            }
        }
    }

    /// Adds days, replacing a day already kept unless that one saw more
    /// runs: late arrivals complete a day, retention empties it.
    pub fn merge_queries(&mut self, days: Vec<QueryDay>) {
        let key = |q: &QueryDay| (q.item.clone(), q.day, q.query_hash.clone());
        let mut all: BTreeMap<_, QueryDay> = std::mem::take(&mut self.queries)
            .into_iter()
            .map(|q| (key(&q), q))
            .collect();
        for mut day in days {
            if !self.keep_text {
                day.text = None;
            }
            let k = key(&day);
            if all.get(&k).is_none_or(|kept| kept.runs <= day.runs) {
                all.insert(k, day);
            }
        }
        self.queries = all.into_values().collect();
    }

    /// Adds hours, replacing one already kept unless it covers more windows.
    pub fn merge_capacity(&mut self, hours: Vec<CapacityHour>) {
        let key = |h: &CapacityHour| (h.capacity_id.clone(), h.hour);
        let mut all: BTreeMap<_, CapacityHour> = std::mem::take(&mut self.capacity)
            .into_iter()
            .map(|h| (key(&h), h))
            .collect();
        for hour in hours {
            let k = key(&hour);
            if all.get(&k).is_none_or(|kept| kept.windows <= hour.windows) {
                all.insert(k, hour);
            }
        }
        self.capacity = all.into_values().collect();
    }

    /// Drops entries past [`KEEP_DAYS`], then the oldest above the caps.
    pub fn prune(&mut self, now: DateTime<Utc>) {
        let oldest = now - Duration::days(KEEP_DAYS);
        self.queries.retain(|q| q.day >= oldest.date_naive());
        self.capacity.retain(|h| h.hour >= oldest);
        if self.queries.len() > KEEP_QUERY_DAYS {
            self.queries.sort_by_key(|q| std::cmp::Reverse(q.day));
            self.queries.truncate(KEEP_QUERY_DAYS);
        }
        if self.capacity.len() > KEEP_HOURS {
            self.capacity.sort_by_key(|h| std::cmp::Reverse(h.hour));
            self.capacity.truncate(KEEP_HOURS);
        }
    }

    /// How many days of `item` are kept, with the first and last.
    pub fn kept_days(&self, item: &ResourceKey) -> Option<(usize, NaiveDate, NaiveDate)> {
        let days: std::collections::BTreeSet<NaiveDate> = self
            .queries
            .iter()
            .filter(|q| &q.item == item)
            .map(|q| q.day)
            .collect();
        Some((days.len(), *days.first()?, *days.last()?))
    }

    /// Shapes of `item` whose last seven kept days are slower than all kept
    /// days before them, worst first. Averages weigh each day by its runs.
    pub fn long_term_slower(&self, item: &ResourceKey) -> Vec<LongTerm> {
        let Some((_, _, last)) = self.kept_days(item) else {
            return Vec::new();
        };
        let recent_from = last - Duration::days(6);
        let mut shapes: BTreeMap<&str, [(i64, f64); 2]> = BTreeMap::new();
        let mut texts: BTreeMap<&str, &str> = BTreeMap::new();
        for q in self.queries.iter().filter(|q| &q.item == item) {
            let side =
                &mut shapes.entry(&q.query_hash).or_default()[usize::from(q.day >= recent_from)];
            side.0 += q.runs;
            side.1 += q.average_ms * q.runs as f64;
            if let Some(text) = &q.text {
                texts.insert(&q.query_hash, text);
            }
        }
        let mut out: Vec<LongTerm> = shapes
            .into_iter()
            .filter(|(_, [before, after])| before.0 >= MIN_RUNS && after.0 >= MIN_RUNS)
            .map(|(hash, [before, after])| LongTerm {
                query_hash: hash.to_string(),
                before_ms: before.1 / before.0 as f64,
                recent_ms: after.1 / after.0 as f64,
                before_runs: before.0,
                recent_runs: after.0,
                text: texts.get(hash).map(|t| t.to_string()),
            })
            .filter(|l| l.recent_ms >= l.before_ms * 1.5 && l.recent_ms - l.before_ms >= 500.0)
            .collect();
        out.sort_by(|a, b| {
            (b.recent_ms / b.before_ms.max(1.0)).total_cmp(&(a.recent_ms / a.before_ms.max(1.0)))
        });
        out
    }
}

/// Averages move with single slow runs, so more are needed than for the
/// medians in [`super::regression`].
const MIN_RUNS: i64 = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct LongTerm {
    pub query_hash: String,
    pub before_ms: f64,
    pub recent_ms: f64,
    pub before_runs: i64,
    pub recent_runs: i64,
    pub text: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn item(id: &str) -> ResourceKey {
        ResourceKey {
            workspace_id: "ws".into(),
            item_id: id.into(),
        }
    }

    fn day(offset: u64, hash: &str, runs: i64, ms: f64) -> QueryDay {
        QueryDay {
            item: item("wh"),
            day: NaiveDate::from_ymd_opt(2026, 11, 1).unwrap() + chrono::Days::new(offset),
            query_hash: hash.into(),
            runs,
            average_ms: ms,
            average_cpu_ms: None,
            text: Some("SELECT 'secret'".into()),
        }
    }

    #[test]
    fn text_is_kept_only_when_turned_on_and_goes_when_turned_off() {
        let mut a = Archive::default();
        a.merge_queries(vec![day(0, "h", 1, 1.0)]);
        assert!(!serde_json::to_string(&a).unwrap().contains("secret"));
        a.set_keep_text(true);
        a.merge_queries(vec![day(0, "h", 1, 1.0)]);
        assert!(a.queries[0].text.is_some());
        a.set_keep_text(false);
        assert_eq!(a.queries[0].text, None);
        assert!(!daily_sql(false).contains("command,"));
    }

    #[test]
    fn kept_text_that_was_cut_is_marked() {
        let row = |text: String| {
            vec![
                Some("2026-11-01".to_string()),
                Some("h".into()),
                Some("1".into()),
                Some("1".into()),
                Some(text),
            ]
        };
        let rows = Rows::new(
            &["run_day", "query_hash", "runs", "average_ms", "command"],
            vec![row("SELECT 1".into()), row("x".repeat(EXAMPLE_LIMIT))],
        );
        let days = read_days(&rows, &item("wh"));
        assert_eq!(days[0].text.as_deref(), Some("SELECT 1"));
        assert!(days[1].text.as_deref().unwrap().ends_with('…'));
    }

    #[test]
    fn a_later_read_completes_a_day_but_never_empties_it() {
        let mut a = Archive::default();
        a.merge_queries(vec![day(0, "h", 5, 10.0)]);
        a.merge_queries(vec![day(0, "h", 7, 12.0)]);
        a.merge_queries(vec![day(0, "h", 2, 99.0)]);
        assert_eq!((a.queries.len(), a.queries[0].runs), (1, 7));
    }

    #[test]
    fn old_entries_are_dropped() {
        let now = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let mut a = Archive {
            queries: vec![day(0, "h", 1, 1.0)],
            ..Archive::default()
        };
        a.prune(now + Duration::days(KEEP_DAYS));
        assert_eq!(a.queries.len(), 1);
        a.prune(now + Duration::days(KEEP_DAYS + 1));
        assert!(a.queries.is_empty());
    }

    #[test]
    fn long_term_needs_runs_on_both_sides_of_the_same_item() {
        let mut a = Archive::default();
        let mut days = Vec::new();
        for d in 0..60 {
            let late = d >= 53;
            days.push(day(d, "slow", 10, if late { 4000.0 } else { 1000.0 }));
            days.push(day(d, "same", 10, 1000.0));
            if late {
                days.push(day(d, "new", 10, 9000.0));
            }
        }
        a.merge_queries(days);
        let slow = a.long_term_slower(&item("wh"));
        assert_eq!(slow.len(), 1);
        assert_eq!(
            (slow[0].query_hash.as_str(), slow[0].recent_runs),
            ("slow", 70)
        );
        assert!(a.long_term_slower(&item("other")).is_empty());
        assert_eq!(a.kept_days(&item("wh")).unwrap().0, 60);
    }

    #[test]
    fn capacity_keeps_the_fuller_hour() {
        let hour = |windows, pct| CapacityHour {
            capacity_id: "c".into(),
            windows,
            average_pct: pct,
            ..CapacityHour::default()
        };
        let mut a = Archive::default();
        a.merge_capacity(vec![hour(60, 10.0)]);
        a.merge_capacity(vec![hour(120, 20.0)]);
        a.merge_capacity(vec![hour(3, 90.0)]);
        assert_eq!(a.capacity, [hour(120, 20.0)]);
    }
}
