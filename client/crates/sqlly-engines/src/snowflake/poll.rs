//! How long to wait between requests. Pure.

use std::time::Duration;

/// How often a submit is sent before giving up. Every copy carries the same
/// request id, so the statement still runs at most once.
pub const SUBMIT_ATTEMPTS: u32 = 4;

/// How many status or partition requests may fail in a row.
pub const FETCH_ATTEMPTS: u32 = 6;

/// The wait before status request `attempt` (from 0): quick at first so a
/// short statement feels immediate, then every two seconds, then every five
/// once the statement has run for a minute.
pub fn status_delay(attempt: u32, running_for: Duration) -> Duration {
    if running_for >= Duration::from_secs(60) {
        return Duration::from_secs(5);
    }
    match attempt {
        0..=3 => Duration::from_millis(100 << attempt),
        _ => Duration::from_secs(2),
    }
}

/// The wait before resending after failure `failures` (from 1), doubling up
/// to ten seconds. `jitter` (any byte) spreads clients that failed together.
pub fn retry_delay(failures: u32, jitter: u8) -> Duration {
    let base = 200u64 << failures.saturating_sub(1).min(6);
    let base = base.min(10_000);
    Duration::from_millis(base + base * u64::from(jitter) / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_requests_slow_down() {
        let at = |attempt| status_delay(attempt, Duration::from_secs(1)).as_millis();
        assert_eq!(
            [at(0), at(1), at(2), at(3), at(4)],
            [100, 200, 400, 800, 2000]
        );
        assert_eq!(
            status_delay(9, Duration::from_secs(61)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn retries_back_off_and_stay_bounded() {
        assert_eq!(retry_delay(1, 0).as_millis(), 200);
        assert_eq!(retry_delay(3, 0).as_millis(), 800);
        assert!(retry_delay(40, 255) <= Duration::from_millis(12_500));
    }
}
