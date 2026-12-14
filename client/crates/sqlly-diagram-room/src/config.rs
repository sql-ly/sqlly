//! Room tuning knobs (Spec §5.3: bounded queues, TTLs, bounded replay).
//!
//! Every default tracks a Spec §6.3 timing: heartbeats every 15 s, presence
//! expiry ~45 s, commands bounded at 1 MiB. Durations are in **simulated
//! milliseconds** — the room never reads a clock, its host passes `now_ms`
//! on every call.

use sqlly_diagram_protocol::limits;

/// Runtime configuration for one [`crate::Room`].
#[derive(Clone, Debug)]
pub struct RoomConfig {
    /// Committed events kept for replay. A client that falls more than this
    /// many events behind is told to resync from a snapshot.
    pub replay_log_capacity: usize,
    /// Bounded `(actor, command_id)` → result cache backing idempotent
    /// retries of submitted batches.
    pub dedupe_capacity: usize,
    /// Per-session outbound queue bound. Overflowing it disconnects the slow
    /// subscriber with a resync demand instead of blocking other users.
    pub max_outbox_per_session: usize,
    /// Presence entries older than this are dropped and their cursors
    /// broadcast as departed (Spec §7).
    pub presence_ttl_ms: u64,
    /// A session silent (no envelope of any kind) for this long is
    /// disconnected: three missed 15 s heartbeats.
    pub heartbeat_timeout_ms: u64,
    /// Presence colors assigned round-robin per session, packed `0xRRGGBBAA`.
    pub palette: Vec<u32>,
}

impl Default for RoomConfig {
    fn default() -> Self {
        Self {
            replay_log_capacity: 1024,
            dedupe_capacity: 4096,
            max_outbox_per_session: 256,
            presence_ttl_ms: limits::PRESENCE_TTL_SECS * 1000,
            heartbeat_timeout_ms: limits::PRESENCE_TTL_SECS * 1000,
            palette: DEFAULT_PALETTE.to_vec(),
        }
    }
}

impl RoomConfig {
    /// True when the room's own timing never accepts a negative or zero TTL.
    #[must_use]
    pub fn is_sane(&self) -> bool {
        self.replay_log_capacity > 0
            && self.dedupe_capacity > 0
            && self.max_outbox_per_session > 0
            && self.presence_ttl_ms > 0
            && self.heartbeat_timeout_ms > 0
            && !self.palette.is_empty()
    }
}

/// Server-side presence palette (Spec §7: colors are assigned server-side).
/// Packed `0xRRGGBBAA`, distinct hues readable against both light and dark
/// canvases.
pub const DEFAULT_PALETTE: [u32; 8] = [
    0xE548_4DFF, // red
    0x46A7_58FF, // green
    0x0090_FFFF, // blue
    0xFFB2_24FF, // amber
    0x8E4E_C6FF, // purple
    0x12A5_94FF, // teal
    0xE93D_82FF, // pink
    0x6E56_CFFF, // violet
];
