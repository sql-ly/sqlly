//! UUID and fixed-length byte-field helpers for the `sqlly.diagram.v1` wire
//! contract.
//!
//! Wire UUIDs are 16-byte `bytes` fields. Proto3 cannot length-restrict them,
//! so every conversion and every transport-side check funnels through the
//! validators here: wrong lengths are `ProtocolError`, never truncation.

use crate::error::{ProtocolError, Result};

/// Encode a UUID into its 16-byte wire representation.
#[must_use]
pub fn uuid_to_bytes(id: uuid::Uuid) -> Vec<u8> {
    id.as_bytes().as_slice().to_vec()
}

/// Decode a 16-byte UUID field. Rejects anything that is not exactly 16 bytes.
pub fn uuid_from_bytes(bytes: &[u8], field: &'static str) -> Result<uuid::Uuid> {
    let uuid_bytes: [u8; 16] = bytes.try_into().map_err(|_| ProtocolError::InvalidUuid {
        field,
        len: bytes.len(),
    })?;
    Ok(uuid::Uuid::from_bytes(uuid_bytes))
}

/// Encode a 32-byte SHA-256 digest (state hash, snapshot fingerprint) into its
/// wire representation.
#[must_use]
pub fn hash_to_bytes(hash: &[u8; 32]) -> Vec<u8> {
    hash.to_vec()
}

/// Decode a 32-byte SHA-256 digest field. Rejects any other length.
pub fn hash_from_bytes(bytes: &[u8], field: &'static str) -> Result<[u8; 32]> {
    bytes.try_into().map_err(|_| ProtocolError::InvalidLength {
        field,
        expected: 32,
        actual: bytes.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::{hash_from_bytes, hash_to_bytes, uuid_from_bytes, uuid_to_bytes};
    use crate::error::ProtocolError;
    use uuid::Uuid;

    #[test]
    fn uuid_round_trips_through_sixteen_bytes() {
        let id = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        let bytes = uuid_to_bytes(id);
        assert_eq!(bytes.len(), 16);
        assert_eq!(uuid_from_bytes(&bytes, "id").unwrap(), id);
    }

    #[test]
    fn uuid_rejects_wrong_lengths_by_name() {
        for len in [0usize, 1, 15, 17, 32] {
            let err = uuid_from_bytes(&vec![0u8; len], "diagram_id").unwrap_err();
            assert_eq!(
                err,
                ProtocolError::InvalidUuid {
                    field: "diagram_id",
                    len
                }
            );
        }
    }

    #[test]
    fn hash_round_trips_and_rejects_other_lengths() {
        let hash = [7u8; 32];
        let bytes = hash_to_bytes(&hash);
        assert_eq!(bytes.len(), 32);
        assert_eq!(hash_from_bytes(&bytes, "state_hash").unwrap(), hash);
        assert_eq!(
            hash_from_bytes(&[], "state_hash").unwrap_err().to_string(),
            "`state_hash` must be exactly 32 bytes, got 0"
        );
        assert_eq!(
            hash_from_bytes(&[0u8; 31], "state_hash")
                .unwrap_err()
                .to_string(),
            "`state_hash` must be exactly 32 bytes, got 31"
        );
    }
}
