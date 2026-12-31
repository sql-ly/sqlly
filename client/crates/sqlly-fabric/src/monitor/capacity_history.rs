//! Hourly capacity use from the capacity overview events a user stores in
//! an eventhouse. These events are Microsoft's supported source; the
//! Capacity Metrics app's own model may not be queried by other tools.
//! <https://learn.microsoft.com/en-us/fabric/real-time-hub/explore-fabric-capacity-overview-events>

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::rows::Rows;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CapacityHour {
    pub hour: DateTime<Utc>,
    pub capacity_id: String,
    pub capacity_name: Option<String>,
    pub sku: Option<String>,
    /// Use as a share of the capacity's base units, in percent, over the
    /// windows Fabric reported. See `capacity::health::AVERAGE_NOTE`.
    pub average_pct: f64,
    pub peak_pct: f64,
    /// 30-second windows behind the figures: 120 in a full hour.
    pub windows: i64,
}

/// `name` as a KQL table reference. Refuses line breaks and names that
/// cannot be a table.
pub fn table_reference(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 1024 || name.chars().any(char::is_control) {
        return None;
    }
    Some(format!(
        "['{}']",
        name.replace('\\', "\\\\").replace('\'', "\\'")
    ))
}

/// Hourly use from the table that receives `Microsoft.Fabric.Capacity.Summary`
/// events. Each event covers 30 seconds and may arrive twice. Windows above
/// 500 % are left out: resuming a paused capacity reports such spikes.
pub fn hourly_kql(table: &str, days: u32) -> Option<String> {
    let table = table_reference(table)?;
    let days = days.clamp(1, 366);
    Some(format!(
        "{table}
| where todatetime(windowStartTime) > ago({days}d)
| summarize take_any(capacityName, capacitySku, baseCapacityUnits, capacityUnitMs)
    by windowStart = todatetime(windowStartTime), capacityId = tostring(capacityId)
| extend pct = 100.0 * todouble(capacityUnitMs) / (todouble(baseCapacityUnits) * 1000.0 * 30.0)
| where isfinite(pct) and pct <= 500.0
| summarize average_pct = avg(pct), peak_pct = max(pct), windows = count(),
    capacity_name = take_any(tostring(capacityName)), sku = take_any(tostring(capacitySku))
    by capacity_id = capacityId, hour = bin(windowStart, 1h)
| order by hour asc
"
    ))
}

pub fn read(rows: &Rows) -> Vec<CapacityHour> {
    rows.iter()
        .filter_map(|r| {
            Some(CapacityHour {
                hour: super::correlate::hour_of(r.time("hour")?),
                capacity_id: r.string("capacity_id")?,
                capacity_name: r.string("capacity_name"),
                sku: r.string("sku"),
                average_pct: r.number("average_pct").filter(|p| *p >= 0.0)?,
                peak_pct: r.number("peak_pct").filter(|p| *p >= 0.0)?,
                windows: r.whole("windows").filter(|n| *n > 0)?,
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct CapacityDay {
    pub day: NaiveDate,
    pub average_pct: f64,
    pub peak_pct: f64,
    /// Hours with data, of 24.
    pub hours: usize,
}

/// One capacity by UTC day, oldest first. Days without data are absent.
pub fn by_day(hours: &[CapacityHour], capacity_id: &str) -> Vec<CapacityDay> {
    let mut days: BTreeMap<NaiveDate, Vec<&CapacityHour>> = BTreeMap::new();
    for hour in hours.iter().filter(|h| h.capacity_id == capacity_id) {
        days.entry(hour.hour.date_naive()).or_default().push(hour);
    }
    days.into_iter()
        .map(|(day, hours)| {
            let windows: i64 = hours.iter().map(|h| h.windows).sum();
            let weighted: f64 = hours.iter().map(|h| h.average_pct * h.windows as f64).sum();
            CapacityDay {
                day,
                average_pct: weighted / windows.max(1) as f64,
                peak_pct: hours.iter().map(|h| h.peak_pct).fold(0.0, f64::max),
                hours: hours.len(),
            }
        })
        .collect()
}

/// `(id, name)` of every capacity in `hours`, by name.
pub fn capacities(hours: &[CapacityHour]) -> Vec<(String, String)> {
    let mut names: BTreeMap<&str, &str> = BTreeMap::new();
    for h in hours {
        names.insert(
            &h.capacity_id,
            h.capacity_name.as_deref().unwrap_or(&h.capacity_id),
        );
    }
    let mut out: Vec<(String, String)> = names
        .into_iter()
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::sample;
    use chrono::TimeZone;

    fn hour(h: u32, avg: f64, peak: f64, windows: i64) -> CapacityHour {
        CapacityHour {
            hour: Utc.with_ymd_and_hms(2026, 12, 20, h, 0, 0).unwrap(),
            capacity_id: "c".into(),
            average_pct: avg,
            peak_pct: peak,
            windows,
            ..CapacityHour::default()
        }
    }

    #[test]
    fn a_table_name_cannot_leave_its_quotes() {
        assert_eq!(table_reference(" Events ").unwrap(), "['Events']");
        assert_eq!(table_reference(r"a'] | b\").unwrap(), r"['a\'] | b\\']");
        assert_eq!(table_reference("a\nb"), None);
        assert_eq!(table_reference("  "), None);
        assert!(hourly_kql("", 3).is_none());
    }

    #[test]
    fn a_day_weighs_hours_by_their_windows() {
        let days = by_day(&[hour(1, 100.0, 120.0, 30), hour(2, 20.0, 40.0, 90)], "c");
        assert_eq!(days.len(), 1);
        assert!((days[0].average_pct - 40.0).abs() < 1e-9);
        assert_eq!((days[0].peak_pct, days[0].hours), (120.0, 2));
        assert!(by_day(&[hour(1, 1.0, 1.0, 1)], "other").is_empty());
    }

    #[test]
    fn rows_without_figures_are_dropped() {
        let rows = Rows::from_json(
            r#"[{"hour":"2026-12-20T10:00:00Z","capacity_id":"c","average_pct":10,"peak_pct":20,"windows":120},
                {"hour":"2026-12-20T11:00:00Z","capacity_id":"c","average_pct":"NaN","peak_pct":20,"windows":120}]"#,
        )
        .unwrap();
        assert_eq!(read(&rows).len(), 1);
    }

    #[test]
    fn the_sample_covers_more_than_the_metrics_app_does() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();
        let hours = read(&sample::capacity(now));
        let (id, _) = capacities(&hours).remove(0);
        assert!(by_day(&hours, &id).len() > 14);
    }
}
