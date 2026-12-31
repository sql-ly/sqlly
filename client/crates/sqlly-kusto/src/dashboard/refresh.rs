//! When a tile runs again, and what its shown result is worth.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// No dashboard refreshes itself more often than this, whatever its file
/// asks for: every refresh is one query per tile on a billed cluster.
pub const REFRESH_FLOOR_SECS: u64 = 30;

/// The intervals offered, in seconds.
pub const REFRESH_CHOICES: [u64; 8] = [30, 60, 300, 900, 1_800, 3_600, 7_200, 86_400];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRefresh {
    pub enabled: bool,
    pub every_secs: u64,
    /// The shortest interval a viewer may choose.
    #[serde(default)]
    pub min_secs: u64,
}

impl Default for AutoRefresh {
    fn default() -> Self {
        Self {
            enabled: false,
            every_secs: 300,
            min_secs: REFRESH_FLOOR_SECS,
        }
    }
}

impl AutoRefresh {
    /// The interval in use, `None` when automatic refresh is off.
    pub fn interval(&self) -> Option<u64> {
        self.enabled
            .then(|| self.every_secs.max(self.min_secs).max(REFRESH_FLOOR_SECS))
    }

    /// The intervals a viewer may choose.
    pub fn choices(&self) -> impl Iterator<Item = u64> + use<> {
        let least = self.min_secs.max(REFRESH_FLOOR_SECS);
        REFRESH_CHOICES.into_iter().filter(move |s| *s >= least)
    }
}

/// What decides whether a tile runs again now.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    pub interval: Option<u64>,
    /// The dashboard was drawn since the last tick.
    pub visible: bool,
    /// The tile's last request has not come back.
    pub running: bool,
    /// Since the last request came back, failed or not. `None` before the
    /// first one.
    pub since_last: Option<u64>,
}

impl Clock {
    /// Counting from the end of the last run, a query slower than the
    /// interval never overlaps itself.
    pub fn due(&self) -> bool {
        self.visible
            && !self.running
            && match (self.interval, self.since_last) {
                (Some(interval), Some(since)) => since >= interval,
                _ => false,
            }
    }
}

/// What the figures on a tile are worth right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    NotRun,
    /// The last run failed. Its earlier result is not shown.
    Failed,
    /// The result answers earlier filter values or an earlier query.
    OtherFilters {
        at: DateTime<Utc>,
    },
    /// The result is older than the refresh interval allows.
    Late {
        at: DateTime<Utc>,
    },
    Current {
        at: DateTime<Utc>,
    },
}

impl Standing {
    pub fn is_current(self) -> bool {
        matches!(self, Self::Current { .. })
    }
}

/// `shown` is the query text and time of the result on the tile; `wanted`
/// the query text the filters ask for now. `wanted` leaves the clock out, so
/// a moving time range does not make every result out of date at once.
pub fn standing(
    failed: bool,
    shown: Option<(&str, DateTime<Utc>)>,
    wanted: &str,
    interval: Option<u64>,
    now: DateTime<Utc>,
) -> Standing {
    if failed {
        return Standing::Failed;
    }
    let Some((text, at)) = shown else {
        return Standing::NotRun;
    };
    if text != wanted {
        return Standing::OtherFilters { at };
    }
    let age = u64::try_from((now - at).num_seconds()).unwrap_or(0);
    // Two intervals: one is the normal wait, and a run in progress may take
    // some of the next.
    if interval.is_some_and(|i| age > i.saturating_mul(2)) {
        return Standing::Late { at };
    }
    Standing::Current { at }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_cannot_ask_for_more_than_the_floor() {
        let fast = AutoRefresh {
            enabled: true,
            every_secs: 1,
            min_secs: 1,
        };
        assert_eq!(fast.interval(), Some(REFRESH_FLOOR_SECS));
        assert!(fast.choices().all(|s| s >= REFRESH_FLOOR_SECS));
        let slow = AutoRefresh {
            min_secs: 900,
            ..fast
        };
        assert_eq!(slow.interval(), Some(900));
        assert_eq!(slow.choices().next(), Some(900));
    }

    #[test]
    fn a_hidden_or_running_tile_never_starts() {
        let due = Clock {
            interval: Some(30),
            visible: true,
            running: false,
            since_last: Some(30),
        };
        assert!(due.due());
        assert!(
            !Clock {
                visible: false,
                ..due
            }
            .due()
        );
        assert!(
            !Clock {
                running: true,
                since_last: Some(9_999),
                ..due
            }
            .due()
        );
        assert!(
            !Clock {
                interval: None,
                ..due
            }
            .due()
        );
    }

    #[test]
    fn an_old_figure_is_never_current() {
        let at = DateTime::from_timestamp(1_000_000, 0).unwrap();
        let later = |s| at + chrono::Duration::seconds(s);
        assert!(standing(false, Some(("q", at)), "q", Some(60), later(100)).is_current());
        assert_eq!(
            standing(false, Some(("q", at)), "q", Some(60), later(121)),
            Standing::Late { at }
        );
        assert_eq!(
            standing(false, Some(("q", at)), "r", None, at),
            Standing::OtherFilters { at }
        );
        assert_eq!(
            standing(true, Some(("q", at)), "q", None, at),
            Standing::Failed
        );
    }
}
