//! Injected clock. Storage stamps `updated_at` and receipt timestamps from
//! it, never from the system clock directly — tests stay deterministic and
//! the reducer-adjacent layers keep Spec §3's "no hidden wall clock" rule.

use std::sync::Mutex;

/// Milliseconds-since-epoch source used to stamp storage rows.
///
/// Implemented by [`FixedClock`] (deterministic, tests and WASM hosts) and
/// [`SystemClock`] (native only). Hosts hand a clock to the repository
/// constructors; nothing in this crate reads the system time on its own.
pub trait Clock: Send + Sync {
    /// Milliseconds since the Unix epoch for `updated_at` / receipt stamps.
    fn now_millis(&self) -> u64;
}

/// Deterministic clock for tests and scripted hosts: time only moves when
/// `advance` (or `set`) is called.
#[derive(Default)]
pub struct FixedClock {
    now: Mutex<u64>,
}

impl FixedClock {
    /// A clock pinned to the epoch.
    #[must_use]
    pub fn new(now_millis: u64) -> Self {
        Self {
            now: Mutex::new(now_millis),
        }
    }

    /// Move the clock forward; returns the new reading.
    pub fn advance(&self, millis: u64) -> u64 {
        let mut now = self.now.lock().expect("FixedClock mutex poisoned");
        *now = now.saturating_add(millis);
        *now
    }

    /// Jump the clock to an absolute reading (may move it backwards).
    pub fn set(&self, now_millis: u64) {
        *self.now.lock().expect("FixedClock mutex poisoned") = now_millis;
    }
}

impl Clock for FixedClock {
    fn now_millis(&self) -> u64 {
        *self.now.lock().expect("FixedClock mutex poisoned")
    }
}

/// Wall-clock source for native hosts.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub struct SystemClock;

#[cfg(not(target_arch = "wasm32"))]
impl Clock for SystemClock {
    fn now_millis(&self) -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::{Clock, FixedClock};

    #[test]
    fn fixed_clock_moves_only_when_told() {
        let clock = FixedClock::new(1_000);
        assert_eq!(clock.now_millis(), 1_000);
        assert_eq!(clock.now_millis(), 1_000);
        assert_eq!(clock.advance(250), 1_250);
        clock.set(10);
        assert_eq!(clock.now_millis(), 10);
    }
}
