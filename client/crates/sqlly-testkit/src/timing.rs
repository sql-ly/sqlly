//! Speed limits that hold on a busy machine.
//!
//! A single timed attempt measures the machine as much as the code: on a
//! shared build machine another process can take the processor for longer than
//! the whole limit. The fastest of several attempts is what the code costs, so
//! the limit itself can stay tight and still catch code that became slow.

use std::time::Duration;

const ATTEMPTS: usize = 20;

/// Panics unless one of a few attempts takes less than `limit`. `attempt`
/// returns the time it measured, so its setup and checks are not counted.
///
/// Every attempt runs on a new thread. Per-thread caches start empty each
/// time, so a fast second attempt cannot hide a slow first one.
pub fn assert_fastest_within(limit: Duration, attempt: impl Fn() -> Duration + Sync) {
    let mut fastest = Duration::MAX;
    for _ in 0..ATTEMPTS {
        let took = std::thread::scope(|scope| scope.spawn(&attempt).join())
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        if took < limit {
            return;
        }
        fastest = fastest.min(took);
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the fastest of {ATTEMPTS} attempts took {fastest:?}, over the {limit:?} limit");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn one_slow_attempt_is_forgiven() {
        let calls = AtomicUsize::new(0);
        assert_fastest_within(Duration::from_millis(50), || {
            match calls.fetch_add(1, Ordering::Relaxed) {
                0 => Duration::from_millis(400),
                _ => Duration::from_millis(5),
            }
        });
        assert_eq!(calls.into_inner(), 2);
    }

    #[test]
    #[should_panic(expected = "over the 50ms limit")]
    fn code_that_is_always_slow_fails() {
        assert_fastest_within(Duration::from_millis(50), || Duration::from_millis(51));
    }

    #[test]
    fn every_attempt_starts_with_empty_thread_caches() {
        thread_local! {
            static CACHE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        let calls = AtomicUsize::new(0);
        assert_fastest_within(Duration::from_millis(50), || {
            assert!(!CACHE.replace(true), "a cache survived");
            Duration::from_millis(if calls.fetch_add(1, Ordering::Relaxed) < 3 {
                90
            } else {
                1
            })
        });
    }
}
