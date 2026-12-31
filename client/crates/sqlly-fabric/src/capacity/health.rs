//! How close a capacity is to throttling, from its 30-second Summary events
//! and its State events.
//! <https://learn.microsoft.com/en-us/fabric/real-time-hub/explore-fabric-capacity-overview-events>

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use super::facts;
use super::table::{Table, cell, number_in, time};

/// Events normally arrive within a minute or two. Past this age the
/// capacity may be paused, idle, or no longer sending.
pub const STALE_AFTER_MINUTES: i64 = 5;

/// To be said wherever an average of these events is shown. Microsoft
/// documents that a window in which every value is zero sends no event.
pub const AVERAGE_NOTE: &str = "Averages cover only the half minutes in which Fabric reported use. It reports none while the capacity is idle or paused, so the average over the whole time can be much lower.";

/// One Summary event: 30 seconds of a capacity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Window {
    pub capacity_id: String,
    pub capacity_name: String,
    pub sku: String,
    pub start: DateTime<Utc>,
    /// Capacity units per second the SKU has.
    pub units: f64,
    /// CU milliseconds used after smoothing.
    pub used_ms: f64,
    pub interactive_ms: f64,
    pub background_ms: f64,
    /// Share of the next 10 minutes already committed, in percent.
    pub delay_pct: f64,
    /// Share of the next 60 minutes already committed, in percent.
    pub interactive_rejection_pct: f64,
    /// Share of the next 24 hours already committed, in percent.
    pub background_rejection_pct: f64,
    /// CU milliseconds carried forward into this window.
    pub carried_ms: f64,
}

impl Window {
    /// Smoothed use as a percentage of what the SKU provides.
    pub fn utilization_pct(&self) -> f64 {
        if self.units <= 0.0 {
            return 0.0;
        }
        self.used_ms / (self.units * 1000.0 * facts::WINDOW_SECS.value) * 100.0
    }

    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        now - self.start > Duration::minutes(STALE_AFTER_MINUTES)
    }

    pub fn stage(&self) -> Stage {
        let limit = facts::THROTTLE_AT_PCT.value;
        if self.background_rejection_pct > limit {
            Stage::BackgroundRejection
        } else if self.interactive_rejection_pct > limit {
            Stage::InteractiveRejection
        } else if self.delay_pct > limit {
            Stage::InteractiveDelay
        } else {
            Stage::Normal
        }
    }
}

/// The throttling ladder, mildest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Stage {
    Normal,
    /// New interactive work waits 20 seconds.
    InteractiveDelay,
    /// New interactive work is refused.
    InteractiveRejection,
    /// All new work is refused.
    BackgroundRejection,
}

/// The newest State event of a capacity.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StateChange {
    pub capacity_id: String,
    pub at: DateTime<Utc>,
    pub state: String,
    pub reason: String,
}

impl StateChange {
    pub fn is_paused(&self) -> bool {
        self.state.eq_ignore_ascii_case("Suspended")
    }

    /// The admin's surge protection is refusing background work.
    pub fn surge_protection_active(&self) -> bool {
        self.reason.contains("SurgeProtectionActive")
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedWindows {
    /// One per capacity and window, oldest first.
    pub windows: Vec<Window>,
    /// Rows without a usable capacity, time, size or usage.
    pub skipped: usize,
}

/// Reads Summary events. Duplicate deliveries of a window count once.
/// Fails when a needed column is missing, naming it.
pub fn parse_windows(table: &Table) -> Result<ParsedWindows, String> {
    let need = |name: &str| table.column(&[name]).ok_or_else(|| name.to_string());
    let id = need("capacityId")?;
    let start = need("windowStartTime")?;
    let units = need("baseCapacityUnits")?;
    let used = need("capacityUnitMs")?;
    let delay = need("interactiveDelayThresholdPercentage")?;
    let interactive = need("interactiveRejectionThresholdPercentage")?;
    let background = need("backgroundRejectionThresholdPercentage")?;
    let name = table.column(&["capacityName"]);
    let sku = table.column(&["capacitySku"]);
    let carried = table.column(&["overageTotalCapacityUnitMs"]);
    let interactive_ms = table.column(&["utilizationInteractive"]);
    let background_ms = table.column(&["utilizationBackground"]);
    let decimals: Vec<_> = (0..table.columns.len())
        .map(|c| table.decimals(Some(c)))
        .collect();
    let mut seen: BTreeMap<(DateTime<Utc>, String), Window> = BTreeMap::new();
    let mut skipped = 0;
    for row in &table.rows {
        let num = |c: usize| number_in(cell(row, Some(c))?, *decimals.get(c)?);
        let optional = |c: Option<usize>| c.and_then(num).unwrap_or_default();
        let window = (|| {
            Some(Window {
                capacity_id: cell(row, Some(id))?.to_string(),
                capacity_name: cell(row, name).unwrap_or_default().to_string(),
                sku: cell(row, sku).unwrap_or_default().to_string(),
                start: time(cell(row, Some(start))?)?,
                units: num(units).filter(|u| *u > 0.0)?,
                used_ms: num(used)?,
                interactive_ms: optional(interactive_ms),
                background_ms: optional(background_ms),
                delay_pct: num(delay)?,
                interactive_rejection_pct: num(interactive)?,
                background_rejection_pct: num(background)?,
                carried_ms: optional(carried),
            })
        })();
        match window {
            Some(w) => {
                seen.entry((w.start, w.capacity_id.clone())).or_insert(w);
            }
            None => skipped += 1,
        }
    }
    Ok(ParsedWindows {
        windows: seen.into_values().collect(),
        skipped,
    })
}

/// The newest State event of each capacity, by capacity id.
pub fn parse_states(table: &Table) -> Result<BTreeMap<String, StateChange>, String> {
    let need = |name: &str| table.column(&[name]).ok_or_else(|| name.to_string());
    let id = need("capacityId")?;
    let at = need("transitionTime")?;
    let state = need("capacityState")?;
    let reason = need("stateChangeReason")?;
    let mut out: BTreeMap<String, StateChange> = BTreeMap::new();
    for row in &table.rows {
        let (Some(id), Some(at)) = (cell(row, Some(id)), cell(row, Some(at)).and_then(time)) else {
            continue;
        };
        if out.get(id).is_some_and(|old| old.at >= at) {
            continue;
        }
        out.insert(
            id.to_string(),
            StateChange {
                capacity_id: id.to_string(),
                at,
                state: cell(row, Some(state)).unwrap_or_default().to_string(),
                reason: cell(row, Some(reason)).unwrap_or_default().to_string(),
            },
        );
    }
    Ok(out)
}

/// What one capacity is doing.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Health {
    pub latest: Window,
    pub stage: Stage,
    pub state: Option<StateChange>,
    /// Mean of the windows Fabric reported. See [`AVERAGE_NOTE`].
    pub average_pct: f64,
    pub peak_pct: f64,
    /// Windows that are the bill of a pause, left out of average and peak.
    pub pause_spikes: usize,
    /// Windows in which some throttling stage was active.
    pub throttled_windows: usize,
    pub windows: usize,
    pub first: DateTime<Utc>,
}

impl Health {
    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        self.latest.is_stale(now)
    }

    /// Paused after the last window: the ladder no longer applies.
    pub fn is_paused(&self) -> bool {
        self.state
            .as_ref()
            .is_some_and(|s| s.is_paused() && s.at >= self.latest.start - Duration::minutes(1))
    }
}

/// Summarizes each capacity in `windows`, worst stage first.
pub fn summarize(windows: &[Window], states: &BTreeMap<String, StateChange>) -> Vec<Health> {
    let mut by_capacity: BTreeMap<&str, Vec<&Window>> = BTreeMap::new();
    for w in windows {
        by_capacity.entry(&w.capacity_id).or_default().push(w);
    }
    let mut out: Vec<Health> = by_capacity
        .into_values()
        .filter_map(|list| {
            let latest = (*list.iter().max_by_key(|w| w.start)?).clone();
            let first = list.iter().map(|w| w.start).min()?;
            let load: Vec<f64> = list
                .iter()
                .map(|w| w.utilization_pct())
                .filter(|p| *p < facts::PAUSE_SPIKE_PCT.value)
                .collect();
            let average_pct = if load.is_empty() {
                0.0
            } else {
                load.iter().sum::<f64>() / load.len() as f64
            };
            Some(Health {
                stage: latest.stage(),
                state: states.get(&latest.capacity_id).cloned(),
                average_pct,
                peak_pct: load.iter().copied().fold(0.0, f64::max),
                pause_spikes: list.len() - load.len(),
                throttled_windows: list.iter().filter(|w| w.stage() > Stage::Normal).count(),
                windows: list.len(),
                first,
                latest,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.stage
            .cmp(&a.stage)
            .then(b.latest.delay_pct.total_cmp(&a.latest.delay_pct))
    });
    out
}

/// Utilization of one capacity over time in at most `points` steps, each the
/// highest value in its step so a short overload stays visible. Pause
/// spikes are left out.
pub fn trend(windows: &[Window], capacity_id: &str, points: usize) -> Vec<(DateTime<Utc>, f64)> {
    let mine: Vec<(DateTime<Utc>, f64)> = windows
        .iter()
        .filter(|w| w.capacity_id == capacity_id)
        .map(|w| (w.start, w.utilization_pct()))
        .filter(|(_, p)| *p < facts::PAUSE_SPIKE_PCT.value)
        .collect();
    if points == 0 || mine.is_empty() {
        return Vec::new();
    }
    mine.chunks(mine.len().div_ceil(points))
        .filter_map(|c| {
            let peak = c.iter().map(|(_, p)| *p).fold(0.0, f64::max);
            c.first().map(|(t, _)| (*t, peak))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "capacityId,windowStartTime,baseCapacityUnits,capacityUnitMs,interactiveDelayThresholdPercentage,interactiveRejectionThresholdPercentage,backgroundRejectionThresholdPercentage,overageTotalCapacityUnitMs";

    fn windows(rows: &[&str]) -> ParsedWindows {
        parse_windows(&Table::parse(&format!("{HEADER}\n{}", rows.join("\n")))).unwrap()
    }

    #[test]
    fn utilization_compares_the_window_with_its_budget() {
        // 64 CU for 30 seconds is 1,920,000 CU ms.
        let p = windows(&["c,2026-12-01T00:00:00Z,64,960000,40,30,20,0"]);
        assert_eq!(p.windows[0].utilization_pct(), 50.0);
    }

    #[test]
    fn each_stage_starts_above_100_not_at_it() {
        let stage = |d, i, b| {
            windows(&[&format!("c,2026-12-01T00:00:00Z,64,1,{d},{i},{b},0")]).windows[0].stage()
        };
        assert_eq!(stage(100, 100, 100), Stage::Normal);
        assert_eq!(stage(101, 60, 20), Stage::InteractiveDelay);
        assert_eq!(stage(300, 101, 20), Stage::InteractiveRejection);
        assert_eq!(stage(300, 200, 101), Stage::BackgroundRejection);
    }

    #[test]
    fn duplicates_count_once_and_bad_rows_are_counted() {
        let p = windows(&[
            "c,2026-12-01T00:00:00Z,64,1,1,1,1,0",
            "c,2026-12-01T00:00:00Z,64,2,1,1,1,0",
            "c,2026-12-01T00:00:30Z,,2,1,1,1,0",
            "d,2026-12-01T00:00:00Z,64,2,1,1,1,0",
        ]);
        assert_eq!((p.windows.len(), p.skipped), (2, 1));
    }

    #[test]
    fn a_decimal_comma_does_not_turn_40_percent_into_throttling() {
        let row = "c;2026-12-01T00:00:00Z;64;960000,5;40,125;30,5;20,25;0";
        let text = format!("{}\n{row}", HEADER.replace(',', ";"));
        let p = parse_windows(&Table::parse(&text)).unwrap();
        // 40,125 alone could be forty thousand, so the row is not guessed.
        assert_eq!((p.windows.len(), p.skipped), (0, 1));
        let text = format!(
            "{text}\n{}",
            row.replace("00:00Z", "00:30Z").replace("40,125", "41,5")
        );
        let p = parse_windows(&Table::parse(&text)).unwrap();
        assert_eq!(p.windows[0].delay_pct, 40.125);
        assert_eq!(p.windows[0].stage(), Stage::Normal);
    }

    #[test]
    fn a_missing_column_is_named() {
        let t = Table::parse("capacityId,windowStartTime\nc,2026-12-01");
        assert_eq!(parse_windows(&t), Err("baseCapacityUnits".into()));
    }

    #[test]
    fn a_pause_spike_does_not_count_as_load() {
        let p = windows(&[
            "c,2026-12-01T00:00:00Z,2,30000,10,10,10,0",
            "c,2026-12-01T00:00:30Z,2,60000000,10,10,10,0",
        ]);
        let h = summarize(&p.windows, &BTreeMap::new());
        assert_eq!((h[0].average_pct, h[0].peak_pct), (50.0, 50.0));
        assert_eq!(h[0].pause_spikes, 1);
        assert_eq!(trend(&p.windows, "c", 10).len(), 1);
    }

    #[test]
    fn the_newest_state_says_paused_and_surge() {
        let t = Table::parse(
            "capacityId,transitionTime,capacityState,stateChangeReason\n\
             c,2026-12-01T00:05:00Z,Suspended,ManuallyPaused\n\
             c,2026-12-01T00:00:00Z,Overloaded,InteractiveDelayAndSurgeProtectionActive\n\
             d,2026-12-01T00:00:00Z,Overloaded,SurgeProtectionActive",
        );
        let states = parse_states(&t).unwrap();
        assert!(states["c"].is_paused());
        assert!(!states["c"].surge_protection_active());
        assert!(states["d"].surge_protection_active());
        let p = windows(&["c,2026-12-01T00:04:30Z,64,1,1,1,1,0"]);
        let h = summarize(&p.windows, &states);
        assert!(h[0].is_paused());
        let after = windows(&["c,2026-12-01T09:00:00Z,64,1,1,1,1,0"]);
        assert!(!summarize(&after.windows, &states)[0].is_paused());
    }

    #[test]
    fn a_trend_keeps_the_peak_of_each_step() {
        let rows: Vec<String> = (0..10)
            .map(|i| {
                let ms = if i == 3 { 1_920_000 } else { 192_000 };
                format!("c,2026-12-01T00:00:{:02}Z,64,{ms},1,1,1,0", i * 5)
            })
            .collect();
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        let t = trend(&windows(&refs).windows, "c", 2);
        assert_eq!(t.iter().map(|p| p.1).collect::<Vec<_>>(), [100.0, 10.0]);
    }
}
