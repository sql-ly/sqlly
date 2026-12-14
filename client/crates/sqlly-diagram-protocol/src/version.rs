//! Protocol version negotiation (Spec §6.2).
//!
//! The wire contract is `major.minor`. Major versions are incompatible by
//! definition and must be rejected outright; minor versions are additive, so
//! two peers always speak at the *lower* of their two minor versions and the
//! receiver must reject anything it cannot represent (see the crate docs on
//! the prost unknown-field hazard).

use crate::error::{ProtocolError, Result};

/// Current wire protocol major version. Bump only for a breaking wire change.
pub const PROTOCOL_MAJOR: u32 = 1;

/// Current wire protocol minor version. Bump for every additive change
/// (new operation variant, new envelope body, new capability bit) so peers can
/// detect what the other side understands.
pub const PROTOCOL_MINOR: u32 = 0;

/// WebSocket subprotocol for the realtime stream (Spec §6.3).
pub const SUBPROTOCOL: &str = "sqlly.diagram.v1";

/// A peer's declared protocol version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProtocolVersion {
    /// Major version; peers with a different major are incompatible.
    pub major: u32,
    /// Minor version; additive capabilities live below this mark.
    pub minor: u32,
}

impl ProtocolVersion {
    /// The version this crate implements.
    pub const CURRENT: Self = Self {
        major: PROTOCOL_MAJOR,
        minor: PROTOCOL_MINOR,
    };

    /// Build a version from peer-declared fields.
    #[must_use]
    pub const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    /// True when the peer's major version is one this build can talk to.
    #[must_use]
    pub const fn major_supported(&self) -> bool {
        self.major == PROTOCOL_MAJOR
    }

    /// The minor version both peers can speak: the lower of the two, or `None`
    /// when the majors differ.
    #[must_use]
    pub const fn negotiated_minor(&self, peer: &Self) -> Option<u32> {
        if self.major == peer.major {
            Some(if self.minor < peer.minor {
                self.minor
            } else {
                peer.minor
            })
        } else {
            None
        }
    }

    /// True when both peers can talk at a common minor version.
    #[must_use]
    pub const fn is_compatible_with(&self, peer: &Self) -> bool {
        self.negotiated_minor(peer).is_some()
    }
}

/// Validate a peer-declared major version (e.g. `OpenRoomRequest.protocol_major`).
/// Majors other than the current one are rejected outright per Spec §6.2.
pub fn check_peer_major(major: u32) -> Result<()> {
    if major == PROTOCOL_MAJOR {
        Ok(())
    } else {
        Err(ProtocolError::MajorVersionMismatch {
            expected: PROTOCOL_MAJOR,
            actual: major,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{PROTOCOL_MAJOR, PROTOCOL_MINOR, ProtocolVersion, check_peer_major};
    use crate::error::ProtocolError;

    #[test]
    fn current_version_is_v1() {
        assert_eq!(PROTOCOL_MAJOR, 1);
        assert_eq!(
            ProtocolVersion::CURRENT,
            ProtocolVersion::new(1, PROTOCOL_MINOR)
        );
        assert!(ProtocolVersion::CURRENT.major_supported());
    }

    #[test]
    fn negotiation_takes_the_lower_minor_and_demands_equal_majors() {
        let ours = ProtocolVersion::new(1, 4);
        let older = ProtocolVersion::new(1, 2);
        let newer = ProtocolVersion::new(1, 7);
        let other_major = ProtocolVersion::new(2, 0);
        assert_eq!(ours.negotiated_minor(&older), Some(2));
        assert_eq!(ours.negotiated_minor(&newer), Some(4));
        assert_eq!(ours.negotiated_minor(&other_major), None);
        assert!(ours.is_compatible_with(&older));
        assert!(!ours.is_compatible_with(&other_major));
    }

    #[test]
    fn peer_major_must_match_exactly() {
        assert!(check_peer_major(PROTOCOL_MAJOR).is_ok());
        assert_eq!(
            check_peer_major(PROTOCOL_MAJOR + 1).unwrap_err(),
            ProtocolError::MajorVersionMismatch {
                expected: PROTOCOL_MAJOR,
                actual: PROTOCOL_MAJOR + 1,
            }
        );
        assert_eq!(
            check_peer_major(0).unwrap_err(),
            ProtocolError::MajorVersionMismatch {
                expected: PROTOCOL_MAJOR,
                actual: 0,
            }
        );
    }
}
