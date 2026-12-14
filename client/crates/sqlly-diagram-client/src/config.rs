//! Client tuning knobs. Durations are simulated milliseconds — the session
//! never reads a clock; its host passes `now_ms` on every call.

/// Default minimum spacing between outbound presence samples: 20 Hz max
/// (Spec §7).
pub const PRESENCE_INTERVAL_MS: u64 = 50;

/// Default cursor movement threshold: 1 logical px in 1/16-px units (Spec
/// §7: publish only when moved beyond a small threshold).
pub const CURSOR_THRESHOLD_UNITS: i64 = 16;

/// Default application heartbeat spacing (Spec §6.3: ping every 15 s).
pub const HEARTBEAT_INTERVAL_MS: u64 = 15_000;

/// Default remote presence TTL (Spec §7: cursor disappears on expiry).
pub const REMOTE_PRESENCE_TTL_MS: u64 = 45_000;

/// Default capacity of the bounded gap buffer (committed events held while
/// a revision hole is being repaired).
pub const GAP_BUFFER_CAPACITY: usize = 64;

/// Runtime configuration for one [`crate::DiagramSession`].
#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// Minimum spacing between outbound presence samples (20 Hz max, Spec §7).
    pub presence_interval_ms: u64,
    /// Cursor movement below this many fixed-point units is not published
    /// (Spec §7: "only when moved beyond a small threshold").
    pub cursor_threshold_units: i64,
    /// Application heartbeat spacing (Spec §6.3: ping every 15 s).
    pub heartbeat_interval_ms: u64,
    /// Remote presence entries older than this are dropped from the local
    /// table (Spec §7: cursor disappears on TTL expiry).
    pub remote_presence_ttl_ms: u64,
    /// Committed events buffered while a revision gap is being repaired.
    pub gap_buffer_capacity: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            presence_interval_ms: PRESENCE_INTERVAL_MS,
            cursor_threshold_units: CURSOR_THRESHOLD_UNITS,
            heartbeat_interval_ms: HEARTBEAT_INTERVAL_MS,
            remote_presence_ttl_ms: REMOTE_PRESENCE_TTL_MS,
            gap_buffer_capacity: GAP_BUFFER_CAPACITY,
        }
    }
}
