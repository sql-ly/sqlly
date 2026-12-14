//! In-process channels implementing the room's envelope contract.
//!
//! A [`local_channel`] is a pair of bounded queues with the *same* message
//! discipline as the future WebSocket path: one [`wire::ClientEnvelope`] /
//! [`wire::ServerEnvelope`] per message. In [`WireMode::RoundTrip`] every
//! message is protobuf-serialized and decoded before delivery — the same
//! validation the network path applies — so a wire mismatch surfaces in
//! tests, not in production (Spec §6: "serialize/decode in test mode to
//! catch wire mismatches").
//!
//! The queues are the room side's per-session outboxes made concrete: the
//! host drains [`Room::take_outbox`] and feeds [`LocalRoomEnd::deliver`];
//! the client side drains [`LocalClientEnd::take`] and feeds the session.

use prost::Message as _;
use sqlly_diagram_protocol::validate::{validate_client_envelope, validate_server_envelope};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::RoomOutput;
use std::collections::VecDeque;

/// How messages cross the in-process boundary.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum WireMode {
    /// Typed values pass through directly (fast path).
    #[default]
    Direct,
    /// Every message is protobuf-encoded and decoded before delivery —
    /// catches wire mismatches in tests.
    RoundTrip,
}

impl WireMode {
    /// Apply the mode's transformation to a client envelope.
    pub fn apply_client(
        &self,
        envelope: &wire::ClientEnvelope,
    ) -> Result<wire::ClientEnvelope, WireError> {
        match self {
            Self::Direct => {
                validate_client_envelope(envelope)?;
                Ok(envelope.clone())
            }
            Self::RoundTrip => {
                let bytes = envelope.encode_to_vec();
                let decoded = wire::ClientEnvelope::decode(bytes.as_slice())
                    .map_err(|error| WireError::Decode(error.to_string()))?;
                validate_client_envelope(&decoded)?;
                Ok(decoded)
            }
        }
    }

    /// Apply the mode's transformation to a server envelope.
    pub fn apply_server(
        &self,
        envelope: &wire::ServerEnvelope,
    ) -> Result<wire::ServerEnvelope, WireError> {
        match self {
            Self::Direct => {
                validate_server_envelope(envelope)?;
                Ok(envelope.clone())
            }
            Self::RoundTrip => {
                let bytes = envelope.encode_to_vec();
                let decoded = wire::ServerEnvelope::decode(bytes.as_slice())
                    .map_err(|error| WireError::Decode(error.to_string()))?;
                validate_server_envelope(&decoded)?;
                Ok(decoded)
            }
        }
    }
}

/// Wire-mode failures: the message did not survive its own serialization.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// The envelope failed post-decode validation.
    #[error("envelope failed validation: {0}")]
    Validate(#[source] sqlly_diagram_protocol::error::ProtocolError),
    /// The protobuf payload did not decode.
    #[error("envelope did not decode: {0}")]
    Decode(String),
}

impl From<sqlly_diagram_protocol::error::ProtocolError> for WireError {
    fn from(value: sqlly_diagram_protocol::error::ProtocolError) -> Self {
        Self::Validate(value)
    }
}

/// The client end of an in-process channel: what the host feeds and what
/// the session consumes.
#[derive(Debug, Default)]
pub struct LocalClientEnd {
    inbox: VecDeque<wire::ServerEnvelope>,
    bound: usize,
}

/// The room end of an in-process channel.
#[derive(Debug, Default)]
pub struct LocalRoomEnd {
    inbox: VecDeque<wire::ClientEnvelope>,
    bound: usize,
}

/// Queue bound violation: the channel is full — a local stand-in for
/// backpressure.
#[derive(Debug, thiserror::Error)]
#[error("local channel overflow (bound {bound})")]
pub struct ChannelOverflow {
    /// The bound that was hit.
    pub bound: usize,
}

/// Create a matched channel pair with the given queue bound.
#[must_use]
pub fn local_channel(bound: usize) -> (LocalClientEnd, LocalRoomEnd) {
    (
        LocalClientEnd {
            inbox: VecDeque::new(),
            bound,
        },
        LocalRoomEnd {
            inbox: VecDeque::new(),
            bound,
        },
    )
}

impl LocalClientEnd {
    /// Queue a server envelope for the client to consume.
    ///
    /// # Errors
    ///
    /// [`ChannelOverflow`] when the queue is at its bound.
    pub fn deliver(&mut self, envelope: wire::ServerEnvelope) -> Result<(), ChannelOverflow> {
        if self.inbox.len() >= self.bound {
            return Err(ChannelOverflow { bound: self.bound });
        }
        self.inbox.push_back(envelope);
        Ok(())
    }

    /// Drain everything queued for the client.
    pub fn take(&mut self) -> Vec<wire::ServerEnvelope> {
        self.inbox.drain(..).collect()
    }

    /// Queued message count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inbox.len()
    }

    /// True when nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inbox.is_empty()
    }
}

impl LocalRoomEnd {
    /// Queue a client envelope for the room to consume.
    ///
    /// # Errors
    ///
    /// [`ChannelOverflow`] when the queue is at its bound.
    pub fn deliver(&mut self, envelope: wire::ClientEnvelope) -> Result<(), ChannelOverflow> {
        if self.inbox.len() >= self.bound {
            return Err(ChannelOverflow { bound: self.bound });
        }
        self.inbox.push_back(envelope);
        Ok(())
    }

    /// Drain everything queued for the room.
    pub fn take(&mut self) -> Vec<wire::ClientEnvelope> {
        self.inbox.drain(..).collect()
    }

    /// Queued message count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inbox.len()
    }

    /// True when nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inbox.is_empty()
    }
}

/// Convert room outputs into the envelopes the channel carries. Unary
/// outputs (handshake, snapshot) are NOT stream envelopes — the harness
/// feeds those to the session directly; this helper extracts the stream
/// messages.
pub fn outputs_to_envelopes(
    outputs: Vec<RoomOutput>,
) -> (Vec<wire::ServerEnvelope>, Vec<RoomOutput>) {
    let mut envelopes = Vec::new();
    let mut unary = Vec::new();
    for output in outputs {
        match output {
            RoomOutput::Envelope(envelope) => envelopes.push(envelope),
            unary_output @ (RoomOutput::OpenRoom(_) | RoomOutput::Snapshot(_)) => {
                unary.push(unary_output)
            }
        }
    }
    (envelopes, unary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_mode_catches_wire_mismatches() {
        let mode = WireMode::RoundTrip;
        let envelope = wire::ClientEnvelope::heartbeat(7);
        let applied = mode
            .apply_client(&envelope)
            .expect("valid envelope survives");
        match applied.body {
            Some(wire::client_envelope::Body::Ping(beat)) => assert_eq!(beat.nonce, 7),
            other => panic!("expected ping, got {other:?}"),
        }

        // An envelope whose oneof was dropped (unknown variant) must fail
        // validation in BOTH modes.
        let broken = wire::ClientEnvelope { body: None };
        assert!(mode.apply_client(&broken).is_err());
        assert!(WireMode::Direct.apply_client(&broken).is_err());
    }

    #[test]
    fn channels_are_bounded() {
        let (mut client_end, _) = local_channel(2);
        client_end
            .deliver(wire::ServerEnvelope::heartbeat_pong(1))
            .unwrap();
        client_end
            .deliver(wire::ServerEnvelope::heartbeat_pong(2))
            .unwrap();
        assert!(
            client_end
                .deliver(wire::ServerEnvelope::heartbeat_pong(3))
                .is_err()
        );
        assert_eq!(client_end.take().len(), 2);
        assert!(client_end.is_empty());
    }

    #[test]
    fn output_split_separates_stream_from_unary() {
        let outputs = vec![
            RoomOutput::OpenRoom(sqlly_diagram_protocol::wire::OpenRoomResponse::default()),
            RoomOutput::Envelope(wire::ServerEnvelope::heartbeat_pong(1)),
            RoomOutput::Snapshot(sqlly_diagram_protocol::wire::SnapshotResponse::default()),
        ];
        let (stream, unary) = outputs_to_envelopes(outputs);
        assert_eq!(stream.len(), 1);
        assert_eq!(unary.len(), 2);
    }
}
