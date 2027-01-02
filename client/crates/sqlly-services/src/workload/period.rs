//! A ranking for a period the user picks, and the period before it.

use chrono::{DateTime, Duration, Utc};
use tokio_util::sync::CancellationToken;

use super::Target;
use super::regression::{Slower, slower};
use super::snapshot::{Ranking, Snapshot, Window, rank};
use super::stats::{Hours, Reading, StatsError, read_statements};
use super::store::Store;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Span {
    Hour,
    #[default]
    Day,
    Week,
    /// Everything the server still counts; 30 days where it keeps periods.
    All,
}

impl Span {
    pub const ALL: [Self; 4] = [Self::Hour, Self::Day, Self::Week, Self::All];

    pub fn hours(self) -> u32 {
        match self {
            Self::Hour => 1,
            Self::Day => 24,
            Self::Week => 24 * 7,
            Self::All => 24 * 30,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Top {
    pub ranking: Ranking,
    /// No snapshot is old enough for the period asked for, so the window
    /// differs from it.
    pub short_history: bool,
    /// The snapshot could not be saved, so the next reading has less to
    /// compare with.
    pub save_error: Option<String>,
}

/// Rank what ran in `span`, and save the reading for later comparisons.
pub async fn top(
    target: &Target,
    store: Option<&Store>,
    span: Span,
    cancel: &CancellationToken,
) -> Result<Top, StatsError> {
    let hours = Hours {
        from: span.hours(),
        to: 0,
    };
    let reading = read_statements(target, hours, cancel).await?;
    if reading.period.is_some() {
        return Ok(Top {
            ranking: rank(&reading, None),
            short_history: false,
            save_error: None,
        });
    }
    let (baseline, short_history) = match (span, store) {
        (Span::All, _) => (None, false),
        (_, None) => (None, true),
        (_, Some(store)) => {
            let mut times = store.snapshot_times();
            match baseline(store, &mut times, &reading, span.hours()) {
                Some((snapshot, exact)) => (Some(snapshot), !exact),
                None => (None, true),
            }
        }
    };
    let ranking = rank(&reading, baseline.as_ref());
    Ok(Top {
        ranking,
        short_history,
        save_error: save(store, &reading),
    })
}

fn save(store: Option<&Store>, reading: &Reading) -> Option<String> {
    store?
        .save_snapshot(&Snapshot::of(reading))
        .err()
        .map(|error| error.to_string())
}

/// The snapshot that [`pick`] would choose among those `reading` counts on
/// from. The others are removed from `times`.
fn baseline(
    store: &Store,
    times: &mut Vec<DateTime<Utc>>,
    reading: &Reading,
    hours: u32,
) -> Option<(Snapshot, bool)> {
    while let Some((time, exact)) = pick(times, reading.taken_at, hours) {
        match store.snapshot(time) {
            Some(snapshot) if snapshot.precedes(reading) => return Some((snapshot, exact)),
            _ => times.retain(|other| *other != time),
        }
    }
    None
}

/// The snapshot to measure `hours` from: the newest that is old enough, else
/// the oldest there is. The flag says whether it is old enough and not so
/// old that the period would be a different one.
fn pick(times: &[DateTime<Utc>], now: DateTime<Utc>, hours: u32) -> Option<(DateTime<Utc>, bool)> {
    let wanted = Duration::hours(i64::from(hours));
    // A minute of slack: a job that runs every hour is never exactly one.
    let old_enough = times
        .iter()
        .rev()
        .find(|time| now - **time >= wanted - Duration::minutes(1));
    match old_enough {
        Some(time) => Some((*time, now - *time <= wanted * 3 / 2)),
        None => times.first().map(|time| (*time, false)),
    }
}

/// Two periods side by side.
#[derive(Clone, Debug)]
pub enum Comparison {
    /// Too few snapshots so far. The number of snapshots there are.
    NeedsHistory(usize),
    Ready {
        before: Window,
        after: Window,
        slower: Vec<Slower>,
        /// The counters were reset in one of the periods.
        reset: bool,
    },
}

/// Which statements got slower in `span` than in the same time before it.
pub async fn compare(
    target: &Target,
    store: Option<&Store>,
    span: Span,
    cancel: &CancellationToken,
) -> Result<Comparison, StatsError> {
    let hours = span.hours();
    let now = read_statements(target, Hours { from: hours, to: 0 }, cancel).await?;
    let (before, after) = if now.period.is_some() {
        let earlier = Hours {
            from: hours * 2,
            to: hours,
        };
        let then = read_statements(target, earlier, cancel).await?;
        // Query Store may have been turned off in between.
        if then.source != now.source {
            return Ok(Comparison::NeedsHistory(0));
        }
        (rank(&then, None), rank(&now, None))
    } else {
        let mut times = store.map(Store::snapshot_times).unwrap_or_default();
        save(store, &now);
        match store.and_then(|store| two_periods(store, &mut times, &now, hours)) {
            Some(pair) => pair,
            None => return Ok(Comparison::NeedsHistory(times.len())),
        }
    };
    let mut slower = slower(&before, &after);
    if let (Some(store), Window::Between(start, _)) = (store, &after.window) {
        for statement in &mut slower {
            statement.note_plans(&store.plans(&statement.now.id), *start);
        }
    }
    Ok(Comparison::Ready {
        reset: before.reset || after.reset,
        before: before.window,
        after: after.window,
        slower,
    })
}

/// The ranking before and the one now, from snapshots `now` counts on from.
/// The others are removed from `times`.
fn two_periods(
    store: &Store,
    times: &mut Vec<DateTime<Utc>>,
    now: &Reading,
    hours: u32,
) -> Option<(Ranking, Ranking)> {
    while let Some((middle, start)) = middle_and_start(times, now.taken_at, hours) {
        let known = |time| store.snapshot(time).filter(|s| s.precedes(now));
        let Some(middle_snapshot) = known(middle) else {
            times.retain(|time| *time != middle);
            continue;
        };
        let Some(start_snapshot) = known(start) else {
            times.retain(|time| *time != start);
            continue;
        };
        let then = rank(&middle_snapshot.reading(now.source)?, Some(&start_snapshot));
        return Some((then, rank(now, Some(&middle_snapshot))));
    }
    None
}

/// Where the recent period starts and where the one before it does.
fn middle_and_start(
    times: &[DateTime<Utc>],
    now: DateTime<Utc>,
    hours: u32,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    // The oldest snapshot can only start a period, so it is never the
    // middle.
    let (first, later) = times.split_first()?;
    let (middle, _) = pick(later, now, hours)?;
    let older: Vec<DateTime<Utc>> = times.iter().copied().filter(|t| *t < middle).collect();
    let start = pick(&older, now, hours * 2).map_or(*first, |(time, _)| time);
    Some((middle, start))
}

#[cfg(test)]
mod tests {
    use super::super::snapshot::tests::{at, reading, statement};
    use super::super::testing::profile;
    use super::*;

    #[test]
    fn the_newest_snapshot_that_is_old_enough_is_the_baseline() {
        let times = [at(0), at(60), at(100)];
        assert_eq!(pick(&times, at(120), 1), Some((at(60), true)));
        // Nothing is a day old: the oldest one, and it says so.
        assert_eq!(pick(&times, at(120), 24), Some((at(0), false)));
        // A week-old snapshot is no measure of the last hour.
        assert_eq!(pick(&[at(0)], at(60 * 24 * 7), 1), Some((at(0), false)));
        assert_eq!(pick(&[], at(0), 1), None);
    }

    #[test]
    fn two_periods_need_two_snapshots() {
        assert_eq!(middle_and_start(&[at(0)], at(60), 1), None);
        assert_eq!(
            middle_and_start(&[at(0), at(60)], at(120), 1),
            Some((at(60), at(0)))
        );
        assert_eq!(
            middle_and_start(&[at(0), at(30), at(60), at(120)], at(180), 1),
            Some((at(120), at(60)))
        );
    }

    #[test]
    fn snapshots_of_another_replica_are_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_dir(dir.path(), &profile(sqlly_core::DatabaseType::Postgres));
        let on = |server: &str, minute, calls| {
            let mut reading = reading(minute, vec![statement("1", calls, calls)]);
            reading.server = Some(server.into());
            reading
        };
        for (server, minute, calls) in [
            ("a", 0, 10.0),
            ("a", 60, 20.0),
            ("b", 61, 900.0),
            ("b", 119, 950.0),
        ] {
            let snapshot = Snapshot::of(&on(server, minute, calls));
            store.save_snapshot(&snapshot).unwrap();
        }
        let now = on("a", 122, 50.0);
        let mut times = store.snapshot_times();
        let (snapshot, exact) = baseline(&store, &mut times, &now, 1).unwrap();
        assert_eq!((snapshot.taken_at, exact), (at(60), true));
        let mut times = store.snapshot_times();
        let (before, after) = two_periods(&store, &mut times, &now, 1).unwrap();
        assert_eq!(before.statements[0].counters.calls, 10.0);
        assert_eq!(after.statements[0].counters.calls, 30.0);
    }
}
