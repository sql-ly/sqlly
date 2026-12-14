//! Session capability bits exchanged during the room handshake (Spec §6.2/§6.3).
//!
//! Capabilities ride on `OpenRoomRequest.capability_mask` (what the client
//! supports) and `OpenRoomResponse.capability_mask` (what the room grants,
//! i.e. the intersection with the room's own set). The mask is a `u64` bit
//! set; new bits append with the next free bit and `KNOWN_MASK` grows with
//! them, so an older peer can mask off everything it does not know.

/// Client can consume chunked/paginated snapshots ([`crate::wire::SnapshotPage`]).
pub const CHUNKED_SNAPSHOT: u64 = 1 << 0;

/// Client sends and accepts presence traffic ([`crate::wire::Presence`]).
pub const PRESENCE: u64 = 1 << 1;

/// Client publishes and renders transient drag previews.
pub const DRAG_PREVIEWS: u64 = 1 << 2;

/// Client supports resume-after-reconnect ([`crate::wire::Resume`]) instead of
/// always starting from a fresh snapshot.
pub const RESUME: u64 = 1 << 3;

/// Union of every capability bit this build defines.
pub const KNOWN_MASK: u64 = CHUNKED_SNAPSHOT | PRESENCE | DRAG_PREVIEWS | RESUME;

/// True when `mask` contains `bit`.
#[must_use]
pub const fn has(mask: u64, bit: u64) -> bool {
    mask & bit == bit && bit != 0
}

/// True when `mask` contains only bits this build knows. A peer that sets an
/// unknown bit negotiated a minor version this build does not speak; treat it
/// as a protocol mismatch rather than silently ignoring the bit.
#[must_use]
#[allow(dead_code)] // used by transport crates; kept total for tests
pub const fn all_known(mask: u64) -> bool {
    mask & !KNOWN_MASK == 0
}

#[cfg(test)]
mod tests {
    use super::{CHUNKED_SNAPSHOT, DRAG_PREVIEWS, KNOWN_MASK, PRESENCE, RESUME, all_known, has};

    #[test]
    fn known_mask_covers_every_bit() {
        for bit in [CHUNKED_SNAPSHOT, PRESENCE, DRAG_PREVIEWS, RESUME] {
            assert!(has(KNOWN_MASK, bit));
        }
        assert!(!has(KNOWN_MASK, 1 << 63));
        assert!(!has(0, CHUNKED_SNAPSHOT));
        assert!(has(CHUNKED_SNAPSHOT, CHUNKED_SNAPSHOT));
    }

    #[test]
    fn unknown_bits_are_flagged() {
        assert!(all_known(KNOWN_MASK));
        assert!(all_known(0));
        assert!(!all_known(KNOWN_MASK | (1 << 40)));
    }
}
