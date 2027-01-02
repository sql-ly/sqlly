//! When a job runs next, how a failed run is tried again, and when a job
//! that keeps failing is paused. Shared by scheduled notebooks and jobs.

use std::time::Duration;

use chrono::{DateTime, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use super::cron::Cron;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Extra attempts after a failed run.
    pub attempts: u32,
    /// Seconds before the first retry; doubles each time, capped at an hour.
    pub backoff_seconds: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 2,
            backoff_seconds: 60,
        }
    }
}

/// The waits before each retry.
pub fn retry_delays(policy: RetryPolicy) -> Vec<Duration> {
    (0..policy.attempts)
        .map(|i| {
            let secs = policy
                .backoff_seconds
                .saturating_mul(1u64 << i.min(20))
                .min(3600);
            Duration::from_secs(secs)
        })
        .collect()
}

/// Consecutive failures, and whether they paused the job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Breaker {
    pub consecutive_failures: u32,
    pub open: bool,
}

impl Breaker {
    /// Whether a run may start: a scheduled run waits while the breaker is
    /// open; a run asked for by hand always goes (and closes it on success).
    pub fn allows(self, manual: bool) -> bool {
        manual || !self.open
    }

    /// The breaker after a run; `true` when this run opened it. `limit` 0
    /// never opens.
    pub fn after(self, ok: bool, limit: u32) -> (Breaker, bool) {
        if ok {
            return (Breaker::default(), false);
        }
        let consecutive_failures = self.consecutive_failures.saturating_add(1);
        let trip = limit > 0 && consecutive_failures >= limit && !self.open;
        (
            Breaker {
                consecutive_failures,
                open: self.open || trip,
            },
            trip,
        )
    }
}

/// The next `n` times of `cron` after `after`, in `tz` or the machine's own
/// zone. Empty when the zone is unknown.
pub fn upcoming(
    cron: &Cron,
    tz: Option<&str>,
    after: DateTime<Utc>,
    n: usize,
) -> Vec<DateTime<Utc>> {
    match tz.map(str::parse::<chrono_tz::Tz>) {
        Some(Ok(tz)) => cron.upcoming(&tz, after, n),
        Some(Err(_)) => Vec::new(),
        None => cron.upcoming(&chrono::Local, after, n),
    }
}

/// The next time of `cron` after `after`, in `tz` or the machine's own zone.
pub fn next_after(cron: &Cron, tz: Option<&str>, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match tz {
        Some(tz) => cron.next_after(&tz.parse::<chrono_tz::Tz>().ok()?, after),
        None => cron.next_after(&chrono::Local, after),
    }
}

/// `now` on the clock of `tz`, or of this machine when there is none.
pub fn local_time(tz: Option<&str>, now: DateTime<Utc>) -> NaiveTime {
    match tz.and_then(|tz| tz.parse::<chrono_tz::Tz>().ok()) {
        Some(tz) => now.with_timezone(&tz).time(),
        None => now.with_timezone(&chrono::Local).time(),
    }
}

/// Which due times fell in `(since, now]`: the latest one, and how many. The
/// count stops at 1,000, so a minutely job after a long sleep stays cheap.
pub fn due_between(
    cron: &Cron,
    tz: Option<&str>,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, u32)> {
    let mut latest = next_after(cron, tz, since).filter(|at| *at <= now)?;
    let mut count = 1;
    while count < 1_000
        && let Some(next) = next_after(cron, tz, latest).filter(|at| *at <= now)
    {
        latest = next;
        count += 1;
    }
    Some((latest, count))
}

/// Whether one of the job's times in the coming year falls into an hour the
/// clocks skip. OS schedulers treat such a time differently (some skip the
/// day), so the job then looks at the clock itself.
pub fn meets_clock_change(cron: &Cron, tz: Option<&str>, now: DateTime<Utc>) -> bool {
    fn meets<Z: chrono::TimeZone>(cron: &Cron, zone: &Z, now: DateTime<Utc>) -> bool {
        let start = now.with_timezone(zone).date_naive();
        (0..366).any(|day| {
            let Some(date) = start.checked_add_days(chrono::Days::new(day)) else {
                return false;
            };
            if !cron.day_matches(date) {
                return false;
            }
            cron.hours.iter().any(|hour| {
                cron.minutes.iter().any(|minute| {
                    date.and_hms_opt(*hour, *minute, 0).is_some_and(|at| {
                        matches!(zone.from_local_datetime(&at), chrono::LocalResult::None)
                    })
                })
            })
        })
    }
    match tz.map(str::parse::<chrono_tz::Tz>) {
        Some(Ok(tz)) => meets(cron, &tz, now),
        Some(Err(_)) => false,
        None => meets(cron, &chrono::Local, now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn a_sleeping_computer_owes_one_run_and_knows_how_many_it_missed() {
        let cron = Cron::parse("0 7 * * *").unwrap();
        let found = due_between(
            &cron,
            Some("Europe/London"),
            at("2026-11-18T07:00:00Z"),
            at("2026-11-21T09:00:00Z"),
        );
        assert_eq!(found, Some((at("2026-11-21T07:00:00Z"), 3)));
        assert_eq!(
            due_between(
                &cron,
                Some("Europe/London"),
                at("2026-11-21T07:00:00Z"),
                at("2026-11-21T09:00:00Z")
            ),
            None,
            "a time already handled is not due again"
        );
        let minutely = Cron::parse("* * * * *").unwrap();
        let (_, count) = due_between(
            &minutely,
            Some("UTC"),
            at("2026-01-01T00:00:00Z"),
            at("2026-12-01T00:00:00Z"),
        )
        .unwrap();
        assert_eq!(count, 1_000);
    }

    #[test]
    fn the_repeated_hour_is_due_once() {
        // Clocks go back in London on 25 October 2026: 01:30 happens twice.
        let cron = Cron::parse("30 1 * * *").unwrap();
        let (_, count) = due_between(
            &cron,
            Some("Europe/London"),
            at("2026-10-24T12:00:00Z"),
            at("2026-10-25T12:00:00Z"),
        )
        .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn times_inside_a_skipped_hour_are_found() {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let skipped = Cron::parse("30 1 * * *").unwrap();
        assert!(meets_clock_change(&skipped, Some("Europe/London"), now));
        assert!(!meets_clock_change(&skipped, Some("UTC"), now));
        let morning = Cron::parse("0 7 * * *").unwrap();
        assert!(!meets_clock_change(&morning, Some("Europe/London"), now));
    }
}
