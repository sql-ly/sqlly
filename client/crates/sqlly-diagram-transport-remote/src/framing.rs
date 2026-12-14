//! Binary frame mapping: one protobuf envelope per WebSocket message, with
//! Spec §6.3 size bounds enforced explicitly (16 KiB presence, 1 MiB commands)
//! and explicit rejection of text frames.

use crate::TransportError;
use prost::Message as _;
use sqlly_diagram_protocol::limits;
use sqlly_diagram_protocol::validate::{validate_client_envelope, validate_server_envelope};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;

/// Maximum wire size for commands and non-presence stream envelopes (1 MiB,
/// Spec §6.3).
pub const MAX_COMMAND_BYTES: usize = limits::MAX_COMMAND_BYTES;

/// Maximum wire size for `Presence` / `PresenceEvent` envelopes (16 KiB,
/// Spec §6.3).
pub const MAX_PRESENCE_BYTES: usize = limits::MAX_PRESENCE_BYTES;

/// Alias for [`MAX_COMMAND_BYTES`]: the absolute ceiling of any realtime
/// stream frame (snapshots above it are chunked via the RPC channel).
pub const MAX_FRAME_BYTES: usize = MAX_COMMAND_BYTES;

/// A raw WebSocket frame as observed by a transport adapter (native or WASM).
/// Text frames are rejected explicitly per Spec §6.3.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WsFrame<'a> {
    /// A binary WebSocket message payload.
    Binary(&'a [u8]),
    /// A UTF-8 text WebSocket message payload (always rejected).
    Text(&'a str),
}

/// Encode a client envelope into one binary frame, enforcing the 16 KiB
/// presence bound and 1 MiB command bound before hitting the wire.
///
/// # Errors
///
/// [`TransportError::Oversize`] when the envelope exceeds its category limit,
/// [`TransportError::Protocol`] for envelope validation failures (bodyless /
/// unknown variants).
pub fn encode_client_frame(envelope: &wire::ClientEnvelope) -> Result<Vec<u8>, TransportError> {
    let encoded_len = envelope.encoded_len();
    let is_presence = matches!(envelope.body, Some(ClientBody::Presence(_)));
    let limit = if is_presence {
        MAX_PRESENCE_BYTES
    } else {
        MAX_COMMAND_BYTES
    };
    if encoded_len > limit {
        return Err(TransportError::Oversize {
            limit,
            actual: encoded_len,
        });
    }
    validate_client_envelope(envelope)?;
    Ok(envelope.encode_to_vec())
}

/// Encode a server envelope into one binary frame, enforcing the 16 KiB
/// presence bound on `PresenceEvent` and 1 MiB bound on all other envelopes.
///
/// # Errors
///
/// [`TransportError::Oversize`] when the envelope exceeds its category limit,
/// [`TransportError::Protocol`] for validation failures.
pub fn encode_server_frame(envelope: &wire::ServerEnvelope) -> Result<Vec<u8>, TransportError> {
    let encoded_len = envelope.encoded_len();
    let is_presence = matches!(envelope.body, Some(ServerBody::Presence(_)));
    let limit = if is_presence {
        MAX_PRESENCE_BYTES
    } else {
        MAX_COMMAND_BYTES
    };
    if encoded_len > limit {
        return Err(TransportError::Oversize {
            limit,
            actual: encoded_len,
        });
    }
    validate_server_envelope(envelope)?;
    Ok(envelope.encode_to_vec())
}

/// Decode one binary frame into a client envelope, enforcing the 1 MiB hard
/// ceiling BEFORE decode and the 16 KiB presence bound on `Presence` payloads
/// (Spec §6.3).
///
/// # Errors
///
/// [`TransportError::Oversize`], [`TransportError::Decode`],
/// [`TransportError::Protocol`].
pub fn decode_client_frame(bytes: &[u8]) -> Result<wire::ClientEnvelope, TransportError> {
    if bytes.len() > MAX_COMMAND_BYTES {
        return Err(TransportError::Oversize {
            limit: MAX_COMMAND_BYTES,
            actual: bytes.len(),
        });
    }
    let envelope = wire::ClientEnvelope::decode(bytes)
        .map_err(|error| TransportError::Decode(error.to_string()))?;
    if matches!(envelope.body, Some(ClientBody::Presence(_))) && bytes.len() > MAX_PRESENCE_BYTES {
        return Err(TransportError::Oversize {
            limit: MAX_PRESENCE_BYTES,
            actual: bytes.len(),
        });
    }
    validate_client_envelope(&envelope)?;
    Ok(envelope)
}

/// Decode one binary frame into a server envelope, enforcing the 1 MiB hard
/// ceiling BEFORE decode and the 16 KiB presence bound on `PresenceEvent`
/// payloads (Spec §6.3).
///
/// # Errors
///
/// [`TransportError::Oversize`], [`TransportError::Decode`],
/// [`TransportError::Protocol`].
pub fn decode_server_frame(bytes: &[u8]) -> Result<wire::ServerEnvelope, TransportError> {
    if bytes.len() > MAX_COMMAND_BYTES {
        return Err(TransportError::Oversize {
            limit: MAX_COMMAND_BYTES,
            actual: bytes.len(),
        });
    }
    let envelope = wire::ServerEnvelope::decode(bytes)
        .map_err(|error| TransportError::Decode(error.to_string()))?;
    if matches!(envelope.body, Some(ServerBody::Presence(_))) && bytes.len() > MAX_PRESENCE_BYTES {
        return Err(TransportError::Oversize {
            limit: MAX_PRESENCE_BYTES,
            actual: bytes.len(),
        });
    }
    validate_server_envelope(&envelope)?;
    Ok(envelope)
}

/// Decode a raw WebSocket frame from a client, explicitly rejecting text
/// frames with [`TransportError::TextFrame`] (Spec §6.3).
pub fn decode_ws_client_frame(frame: WsFrame<'_>) -> Result<wire::ClientEnvelope, TransportError> {
    match frame {
        WsFrame::Binary(bytes) => decode_client_frame(bytes),
        WsFrame::Text(_) => Err(TransportError::TextFrame),
    }
}

/// Decode a raw WebSocket frame from the server, explicitly rejecting text
/// frames with [`TransportError::TextFrame`] (Spec §6.3).
pub fn decode_ws_server_frame(frame: WsFrame<'_>) -> Result<wire::ServerEnvelope, TransportError> {
    match frame {
        WsFrame::Binary(bytes) => decode_server_frame(bytes),
        WsFrame::Text(_) => Err(TransportError::TextFrame),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_protocol::envelope::ServerEnvelopeKind;
    use sqlly_diagram_protocol::wire::{
        CommandBatch, Heartbeat, Operation, Presence, PresenceEvent, RenameEntity, ServerEnvelope,
    };

    #[test]
    fn envelopes_round_trip_as_single_binary_frames() {
        let ping = wire::ClientEnvelope::heartbeat(9);
        let frame = encode_client_frame(&ping).unwrap();
        let decoded = decode_client_frame(&frame).unwrap();
        match decoded.body {
            Some(ClientBody::Ping(Heartbeat { nonce })) => assert_eq!(nonce, 9),
            other => panic!("expected ping, got {other:?}"),
        }

        let pong = ServerEnvelope::heartbeat_pong(9);
        let frame = encode_server_frame(&pong).unwrap();
        let decoded = decode_server_frame(&frame).unwrap();
        assert_eq!(decoded.kind(), Some(ServerEnvelopeKind::Heartbeat));
    }

    #[test]
    fn oversize_frames_are_rejected_before_decode() {
        let huge = vec![0u8; MAX_COMMAND_BYTES + 1];
        assert!(matches!(
            decode_client_frame(&huge),
            Err(TransportError::Oversize {
                limit: MAX_COMMAND_BYTES,
                ..
            })
        ));
        assert!(matches!(
            decode_server_frame(&huge),
            Err(TransportError::Oversize {
                limit: MAX_COMMAND_BYTES,
                ..
            })
        ));
    }

    #[test]
    fn presence_envelopes_enforce_16kib_limit_while_commands_allow_up_to_1mib() {
        // 20 KiB presence payload: rejected on BOTH encode and decode at 16 KiB.
        let big_client_presence = wire::ClientEnvelope {
            body: Some(ClientBody::Presence(Presence {
                sequence: 1,
                selection: vec![vec![0u8; 20 * 1024]],
                ..Default::default()
            })),
        };
        assert!(matches!(
            encode_client_frame(&big_client_presence),
            Err(TransportError::Oversize {
                limit: MAX_PRESENCE_BYTES,
                ..
            })
        ));
        let raw_presence = big_client_presence.encode_to_vec();
        assert!(raw_presence.len() > MAX_PRESENCE_BYTES);
        assert!(raw_presence.len() < MAX_COMMAND_BYTES);
        assert!(matches!(
            decode_client_frame(&raw_presence),
            Err(TransportError::Oversize {
                limit: MAX_PRESENCE_BYTES,
                ..
            })
        ));

        let big_server_presence = wire::ServerEnvelope {
            body: Some(ServerBody::Presence(PresenceEvent {
                session_id: vec![1u8; 16],
                display_name: "alice".into(),
                presence: Some(Presence {
                    sequence: 1,
                    selection: vec![vec![0u8; 20 * 1024]],
                    ..Default::default()
                }),
                departed: false,
            })),
        };
        assert!(matches!(
            encode_server_frame(&big_server_presence),
            Err(TransportError::Oversize {
                limit: MAX_PRESENCE_BYTES,
                ..
            })
        ));
        let raw_server_presence = big_server_presence.encode_to_vec();
        assert!(matches!(
            decode_server_frame(&raw_server_presence),
            Err(TransportError::Oversize {
                limit: MAX_PRESENCE_BYTES,
                ..
            })
        ));

        // 20 KiB command payload: allowed (under 1 MiB command limit).
        let medium_command = wire::ClientEnvelope {
            body: Some(ClientBody::Command(CommandBatch {
                diagram_id: vec![1u8; 16],
                command_id: vec![2u8; 16],
                base_revision: 0,
                operations: vec![Operation {
                    kind: Some(wire::operation::Kind::RenameEntity(RenameEntity {
                        entity_id: vec![3u8; 16],
                        name: "a".repeat(20 * 1024),
                    })),
                }],
                preconditions: vec![],
            })),
        };
        let encoded = encode_client_frame(&medium_command).expect("20 KiB command fits 1 MiB");
        assert!(encoded.len() > MAX_PRESENCE_BYTES);
        decode_client_frame(&encoded).expect("20 KiB command decodes");
    }

    #[test]
    fn text_frames_are_rejected_explicitly() {
        assert!(matches!(
            decode_ws_client_frame(WsFrame::Text("{\"hello\":1}")),
            Err(TransportError::TextFrame)
        ));
        assert!(matches!(
            decode_ws_server_frame(WsFrame::Text("ping")),
            Err(TransportError::TextFrame)
        ));
    }

    #[test]
    fn bodyless_envelopes_fail_validation_never_decode_as_noops() {
        let frame = wire::ClientEnvelope { body: None }.encode_to_vec();
        let err = decode_client_frame(&frame).unwrap_err();
        assert!(matches!(err, TransportError::Protocol(_)));

        // Random garbage is a decode error, not a silent drop.
        assert!(matches!(
            decode_server_frame(&[0xFF, 0xFF, 0xFF, 0x7F]),
            Err(TransportError::Decode(_))
        ));
    }
}
