//! UUID length validation across the wire contract.
//!
//! Proto3 `bytes` fields carry no length constraint, so 16-byte UUID fields
//! are validated in conversion. These tests pin the contract: valid 16-byte
//! payloads decode; empty, short, long and overlapping-length payloads are
//! rejected by name (`ProtocolError::InvalidUuid`), never truncated or
//! zero-padded.

use sqlly_diagram_protocol::error::ProtocolError;
use sqlly_diagram_protocol::uuid::{
    hash_from_bytes, hash_to_bytes, uuid_from_bytes, uuid_to_bytes,
};

#[test]
fn uuid_bytes_are_exactly_sixteen() {
    let id = uuid::Uuid::from_u128(0x0123_4567_89ab_cdef_feed_face_0123_4567);
    let encoded = uuid_to_bytes(id);
    assert_eq!(encoded.len(), 16);
    assert_eq!(uuid_from_bytes(&encoded, "diagram_id").unwrap(), id);
}

#[test]
fn uuid_rejects_empty_short_and_long_payloads_by_name() {
    for (len, field) in [
        (0usize, "diagram_id"),
        (1, "session_id"),
        (15, "entity_id"),
        (17, "command_id"),
        (32, "actor_id"),
    ] {
        let payload = vec![0xa5u8; len];
        let err = uuid_from_bytes(&payload, field).unwrap_err();
        assert_eq!(
            err,
            ProtocolError::InvalidUuid { field, len },
            "{len} bytes must be rejected with the field's name"
        );
        assert!(
            err.to_string().contains(field),
            "the error must name the offending field: {err}"
        );
    }
}

#[test]
fn hash_fields_are_exactly_thirty_two_bytes() {
    let digest = [0x42u8; 32];
    assert_eq!(
        hash_from_bytes(&hash_to_bytes(&digest), "state_hash").unwrap(),
        digest
    );
    for len in [0usize, 1, 31, 33, 64] {
        let err = hash_from_bytes(&vec![0u8; len], "state_hash").unwrap_err();
        assert_eq!(
            err,
            ProtocolError::InvalidLength {
                field: "state_hash",
                expected: 32,
                actual: len
            }
        );
    }
}

#[test]
fn envelope_validation_is_structure_only() {
    // Presence selection IDs are 16-byte UUIDs, but the wire envelope
    // validator deliberately checks structure (known body variant, size
    // limits), not payload content: transports validate shape before
    // conversion, conversions validate content. A bad selection ID passes
    // envelope validation and must fail in conversion.
    let envelope = sqlly_diagram_protocol::wire::ClientEnvelope {
        body: Some(
            sqlly_diagram_protocol::wire::client_envelope::Body::Presence(
                sqlly_diagram_protocol::wire::Presence {
                    selection: vec![vec![7u8; 4]],
                    ..Default::default()
                },
            ),
        ),
    };
    assert!(envelope.validate().is_ok());
}
