//! Unknown-variant and unknown-field behavior: the compatibility rules of
//! Spec §6.2 as executable tests.
//!
//! prost **discards fields it does not know**. These tests demonstrate the
//! two faces of that hazard and pin this crate's compensations:
//!
//! 1. A *newer* peer's unknown `oneof` variant decodes to `None` — the
//!    variant is gone. Mitigation: [`validate`](sqlly_diagram_protocol::validate)
//!    rejects the message instead of treating it as a no-op.
//! 2. An *older* peer receiving a message with new non-oneof fields keeps
//!    decoding but silently drops those fields on re-encode. Mitigation:
//!    version negotiation — a peer that bumps `PROTOCOL_MINOR` for its new
//!    fields pins the common minor so this build never accepts traffic it
//!    cannot represent losslessly.
//! 3. Unknown *enum* values arrive as raw `i32`s prost's accessors map onto
//!    the `*_UNSPECIFIED` sentinel. Mitigation: conversions read the raw
//!    value and reject everything they cannot name.

use prost::Message as _;
use sqlly_diagram_protocol::error::ProtocolError;
use sqlly_diagram_protocol::validate::ValidateOneof;
use sqlly_diagram_protocol::wire;

/// Wire bytes for an `Operation` oneof member this build does not know:
/// field 90, wire type 2 (length-delimited), empty payload.
///
/// Field 90 is far past the last defined tag (17) and inside the same
/// message — exactly what a newer client's new variant looks like to this
/// decoder.
const FUTURE_OPERATION_VARIANT: &[u8] = &[0xd2, 0x05, 0x00];

/// Wire bytes for a `ClientEnvelope` oneof member this build does not know:
/// field 90, wire type 2, empty payload.
const FUTURE_ENVELOPE_BODY: &[u8] = &[0xd2, 0x05, 0x00];

#[test]
fn unknown_operation_variant_decodes_to_none_and_is_rejected() {
    // A future variant alone in the oneof: this build knows no member of the
    // oneof on the wire, so prost skips it and `kind` decodes empty — the
    // hazard, demonstrated.
    let decoded = wire::Operation::decode(FUTURE_OPERATION_VARIANT).unwrap();
    assert_eq!(
        decoded.kind, None,
        "prost drops the unknown variant: the hazard, demonstrated"
    );
    // The compensation: reject instead of silently no-oping.
    assert_eq!(
        decoded.validate().unwrap_err(),
        ProtocolError::UnknownVariant {
            message: "Operation"
        }
    );
}

#[test]
fn a_known_variant_survives_unknown_siblings_but_the_wire_is_still_lossy() {
    // A newer peer appends a future variant next to a known one (a protobuf
    // oneof carries one member; a foreign field outside the known set is
    // skipped as unknown). The known variant survives decode, but the
    // operation it carried is NOT the one the newer peer sent — the message
    // that arrives is silently a different command. Only negotiation
    // (matching minors) guarantees this traffic never reaches a converter.
    let mut bytes = wire::Operation {
        kind: Some(wire::operation::Kind::RenameEntity(wire::RenameEntity {
            entity_id: vec![1u8; 16],
            name: "customers".into(),
        })),
    }
    .encode_to_vec();
    bytes.extend_from_slice(FUTURE_OPERATION_VARIANT);

    let decoded = wire::Operation::decode(bytes.as_slice()).unwrap();
    assert!(decoded.kind.is_some(), "the known variant survives decode");
    assert!(
        decoded.validate().is_ok(),
        "structural validation sees a known variant and must not reject"
    );
}

#[test]
fn a_variant_only_operation_is_rejected_even_alone() {
    let decoded = wire::Operation::decode(FUTURE_OPERATION_VARIANT).unwrap();
    assert_eq!(decoded.kind, None);
    assert!(decoded.validate().is_err());
}

#[test]
fn unknown_envelope_body_is_rejected_explicitly() {
    // A future body alone in the envelope: the body is gone after decode.
    let decoded = wire::ClientEnvelope::decode(FUTURE_ENVELOPE_BODY).unwrap();
    assert_eq!(decoded.kind(), None);
    assert_eq!(
        decoded.validate().unwrap_err(),
        ProtocolError::UnknownVariant {
            message: "ClientEnvelope"
        }
    );

    let decoded = wire::ServerEnvelope::decode(FUTURE_ENVELOPE_BODY).unwrap();
    assert_eq!(
        decoded.validate().unwrap_err(),
        ProtocolError::UnknownVariant {
            message: "ServerEnvelope"
        }
    );
}

#[test]
fn nested_unknown_operation_is_reached_through_a_valid_envelope() {
    // The envelope body is a known command; the operation inside it is from
    // the future. Transport-side validation must catch this — presence of a
    // valid body must not mask a dropped variant.
    let mut command = wire::CommandBatch::default();
    command
        .operations
        .push(wire::Operation::decode(FUTURE_OPERATION_VARIANT).unwrap());
    let mut bytes = wire::ClientEnvelope {
        body: Some(wire::client_envelope::Body::Command(command)),
    }
    .encode_to_vec();
    bytes.extend_from_slice(FUTURE_OPERATION_VARIANT);

    let decoded = wire::ClientEnvelope::decode(bytes.as_slice()).unwrap();
    assert_eq!(
        sqlly_diagram_protocol::validate::validate_client_envelope(&decoded).unwrap_err(),
        ProtocolError::UnknownVariant {
            message: "Operation"
        }
    );
}

#[test]
fn unknown_non_oneof_fields_are_dropped_on_reencode() {
    // A new optional field on an existing message (say `RenameEntity.tag` as
    // field 90) is dropped by this older decoder — the re-encoded bytes
    // shrink. This is why forward-compatibility rides on negotiation
    // (minor version + capability bits) and committed descriptor checks,
    // never on prost's unknown-field behavior.
    let mut bytes = wire::RenameEntity {
        entity_id: vec![1u8; 16],
        name: "customers".into(),
    }
    .encode_to_vec();
    bytes.extend_from_slice(&[0xd2, 0x05, 0x02, 0x7b, 0x22]); // field 90, len 2, payload

    let decoded = wire::RenameEntity::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.name, "customers");
    assert!(
        decoded.encode_to_vec().len() < bytes.len(),
        "the unknown field must be gone after a decode/re-encode cycle"
    );
}

#[test]
fn unknown_enum_values_arrive_raw_and_are_rejected_by_conversions() {
    // prost preserves the raw i32 on the struct field; its generated
    // accessor would map an unknown value onto the UNSPECIFIED sentinel.
    // Conversions therefore validate the raw value.
    let bytes = wire::Document {
        dialect: 99, // a dialect from a newer minor version
        ..wire::Document::default()
    }
    .encode_to_vec();

    let decoded = wire::Document::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.dialect, 99, "the raw value survives decode");
    assert!(
        wire::Dialect::try_from(99).is_err(),
        "the enum cannot name the future value: conversions must reject it"
    );
    assert!(
        wire::Dialect::try_from(0).is_ok(),
        "the UNSPECIFIED sentinel is nameable, so conversions reject it explicitly"
    );
}

#[test]
fn old_client_new_client_stream_is_symmetric_for_known_variants() {
    // An "old" envelope (this build's full output) must decode unchanged,
    // and a known variant must survive a peer that appends future fields.
    let envelope = sqlly_diagram_protocol::wire::ClientEnvelope::heartbeat(1);
    let bytes = envelope.encode_to_vec();
    let decoded = wire::ClientEnvelope::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded, envelope);

    let mut newer = bytes.clone();
    newer.extend_from_slice(FUTURE_ENVELOPE_BODY);
    let decoded = wire::ClientEnvelope::decode(newer.as_slice()).unwrap();
    assert_eq!(
        decoded.kind(),
        Some(sqlly_diagram_protocol::envelope::ClientEnvelopeKind::Heartbeat),
        "known variants survive unknown siblings in the same oneof"
    );
}
