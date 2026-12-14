//! Envelope helpers: construction, body-kind accessors and encoded-size checks
//! for the realtime stream (Spec §6.2/§6.3).

use crate::error::{ProtocolError, Result};
use crate::limits;
use crate::wire::client_envelope::Body as ClientEnvelopeBody;
use crate::wire::server_envelope::Body as ServerEnvelopeBody;
use crate::wire::{ClientEnvelope, ServerEnvelope};
use prost::Message as _;

/// Which body a [`ClientEnvelope`] carries. `None` (an envelope whose unknown
/// variant prost dropped) never routes anywhere; see [`ClientEnvelope::validate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientEnvelopeKind {
    /// A `CommandBatch`.
    Command,
    /// Presence traffic.
    Presence,
    /// Resume after reconnect.
    Resume,
    /// Heartbeat ping.
    Heartbeat,
}

/// Which body a [`ServerEnvelope`] carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerEnvelopeKind {
    /// A committed batch.
    Commit,
    /// A command result (ACK or rejection).
    Result,
    /// A presence event.
    Presence,
    /// A resync demand.
    Resync,
    /// A heartbeat pong.
    Heartbeat,
}

impl ClientEnvelope {
    /// A heartbeat ping with the given nonce.
    #[must_use]
    pub fn heartbeat(nonce: u64) -> Self {
        Self {
            body: Some(ClientEnvelopeBody::Ping(crate::wire::Heartbeat { nonce })),
        }
    }

    /// The body variant this envelope carries, or `None` when the body did not
    /// survive decoding (unknown variant dropped by prost).
    #[must_use]
    pub fn kind(&self) -> Option<ClientEnvelopeKind> {
        match self.body {
            Some(ClientEnvelopeBody::Command(_)) => Some(ClientEnvelopeKind::Command),
            Some(ClientEnvelopeBody::Presence(_)) => Some(ClientEnvelopeKind::Presence),
            Some(ClientEnvelopeBody::Resume(_)) => Some(ClientEnvelopeKind::Resume),
            Some(ClientEnvelopeBody::Ping(_)) => Some(ClientEnvelopeKind::Heartbeat),
            None => None,
        }
    }

    /// Reject envelopes whose body did not survive decoding (unknown variant),
    /// without computing the encoded byte length.
    pub fn validate_oneofs(&self) -> Result<()> {
        if self.body.is_none() {
            return Err(ProtocolError::UnknownVariant {
                message: "ClientEnvelope",
            });
        }
        Ok(())
    }

    /// Reject envelopes this build cannot represent: an unknown body variant
    /// or an over-limit encoded size (Spec §6.3: 1 MiB commands, 16 KiB
    /// presence). Callers that already know the encoded byte length pass
    /// `Some(len)` to avoid a redundant `encoded_len()` tree walk.
    pub fn validate_with_len(&self, known_len: Option<usize>) -> Result<()> {
        self.validate_oneofs()?;
        let len = known_len.unwrap_or_else(|| self.encoded_len());
        if matches!(self.body, Some(ClientEnvelopeBody::Presence(_)))
            && len > limits::MAX_PRESENCE_BYTES
        {
            return Err(ProtocolError::TooLarge {
                message: "ClientEnvelope.presence",
                limit: limits::MAX_PRESENCE_BYTES,
                actual: len,
            });
        }
        if len > limits::MAX_COMMAND_BYTES {
            return Err(ProtocolError::TooLarge {
                message: "ClientEnvelope",
                limit: limits::MAX_COMMAND_BYTES,
                actual: len,
            });
        }
        Ok(())
    }

    /// Reject envelopes this build cannot represent: an unknown body variant
    /// (prost dropped it, leaving no body) or an over-limit encoded size
    /// (Spec §6.3: 1 MiB commands, 16 KiB presence).
    pub fn validate(&self) -> Result<()> {
        self.validate_with_len(None)
    }
}

impl ServerEnvelope {
    /// A heartbeat pong echoing the client's nonce.
    #[must_use]
    pub fn heartbeat_pong(nonce: u64) -> Self {
        Self {
            body: Some(ServerEnvelopeBody::Pong(crate::wire::Heartbeat { nonce })),
        }
    }

    /// A resync demand: the client's confirmed state cannot be repaired from
    /// the replay log and it must fetch a fresh snapshot.
    #[must_use]
    pub fn resync(revision: u64, reason: impl Into<String>) -> Self {
        Self {
            body: Some(ServerEnvelopeBody::Resync(crate::wire::ResyncRequired {
                revision,
                reason: reason.into(),
            })),
        }
    }

    /// The body variant this envelope carries, or `None` when the body did not
    /// survive decoding.
    #[must_use]
    pub fn kind(&self) -> Option<ServerEnvelopeKind> {
        match self.body {
            Some(ServerEnvelopeBody::Commit(_)) => Some(ServerEnvelopeKind::Commit),
            Some(ServerEnvelopeBody::Result(_)) => Some(ServerEnvelopeKind::Result),
            Some(ServerEnvelopeBody::Presence(_)) => Some(ServerEnvelopeKind::Presence),
            Some(ServerEnvelopeBody::Resync(_)) => Some(ServerEnvelopeKind::Resync),
            Some(ServerEnvelopeBody::Pong(_)) => Some(ServerEnvelopeKind::Heartbeat),
            None => None,
        }
    }

    /// Reject envelopes whose body did not survive decoding (unknown variant),
    /// without computing the encoded byte length.
    pub fn validate_oneofs(&self) -> Result<()> {
        if self.body.is_none() {
            return Err(ProtocolError::UnknownVariant {
                message: "ServerEnvelope",
            });
        }
        Ok(())
    }

    /// Reject envelopes this build cannot represent: an unknown body variant
    /// or an over-limit encoded size (Spec §6.3: 1 MiB commands, 16 KiB
    /// presence). Callers that already know the encoded byte length pass
    /// `Some(len)` to avoid a redundant `encoded_len()` tree walk.
    pub fn validate_with_len(&self, known_len: Option<usize>) -> Result<()> {
        self.validate_oneofs()?;
        let len = known_len.unwrap_or_else(|| self.encoded_len());
        if matches!(self.body, Some(ServerEnvelopeBody::Presence(_)))
            && len > limits::MAX_PRESENCE_BYTES
        {
            return Err(ProtocolError::TooLarge {
                message: "ServerEnvelope.presence",
                limit: limits::MAX_PRESENCE_BYTES,
                actual: len,
            });
        }
        if len > limits::MAX_COMMAND_BYTES {
            return Err(ProtocolError::TooLarge {
                message: "ServerEnvelope",
                limit: limits::MAX_COMMAND_BYTES,
                actual: len,
            });
        }
        Ok(())
    }

    /// Reject envelopes this build cannot represent: an unknown body variant
    /// (prost dropped it, leaving no body) or an over-limit encoded size
    /// (Spec §6.3: 1 MiB commands, 16 KiB presence).
    pub fn validate(&self) -> Result<()> {
        self.validate_with_len(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits;
    use crate::wire::{Heartbeat, Presence, ResyncRequired};

    #[test]
    fn heartbeat_round_trip_and_kinds() {
        let ping = ClientEnvelope::heartbeat(42);
        assert_eq!(ping.kind(), Some(ClientEnvelopeKind::Heartbeat));
        let pong = ServerEnvelope::heartbeat_pong(42);
        assert_eq!(pong.kind(), Some(ServerEnvelopeKind::Heartbeat));

        // The pong echoes the ping nonce: decode both from their wire forms.
        let pong_decoded = ServerEnvelope::decode(pong.encode_to_vec().as_slice()).unwrap();
        match pong_decoded.body {
            Some(ServerEnvelopeBody::Pong(Heartbeat { nonce })) => assert_eq!(nonce, 42),
            other => panic!("expected pong, got {other:?}"),
        }
        ping.validate().unwrap();
        pong.validate().unwrap();
    }

    #[test]
    fn resync_carries_revision_and_reason() {
        let env = ServerEnvelope::resync(7, "replay log compacted");
        assert_eq!(env.kind(), Some(ServerEnvelopeKind::Resync));
        match env.body {
            Some(ServerEnvelopeBody::Resync(ResyncRequired { revision, reason })) => {
                assert_eq!(revision, 7);
                assert_eq!(reason, "replay log compacted");
            }
            other => panic!("expected resync, got {other:?}"),
        }
    }

    #[test]
    fn oversize_presence_is_rejected_by_name() {
        // 16 KiB + one byte of selection payload must trip the presence bound.
        let presence = Presence {
            sequence: 1,
            selection: vec![vec![0u8; limits::MAX_PRESENCE_BYTES]],
            ..Presence::default()
        };
        let envelope = ClientEnvelope {
            body: Some(ClientEnvelopeBody::Presence(presence)),
        };
        assert!(matches!(
            envelope.validate(),
            Err(ProtocolError::TooLarge {
                message: "ClientEnvelope.presence",
                ..
            })
        ));

        let server_presence = ServerEnvelope {
            body: Some(ServerEnvelopeBody::Presence(crate::wire::PresenceEvent {
                session_id: vec![1u8; 16],
                display_name: "alice".into(),
                presence: Some(Presence {
                    sequence: 1,
                    selection: vec![vec![0u8; limits::MAX_PRESENCE_BYTES]],
                    ..Presence::default()
                }),
                departed: false,
            })),
        };
        assert!(matches!(
            server_presence.validate(),
            Err(ProtocolError::TooLarge {
                message: "ServerEnvelope.presence",
                ..
            })
        ));
    }

    #[test]
    fn empty_bodies_are_unknown_variants() {
        let empty = ClientEnvelope { body: None };
        assert_eq!(empty.kind(), None);
        assert_eq!(
            empty.validate().unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "ClientEnvelope"
            }
        );
        assert_eq!(
            ServerEnvelope { body: None }.validate().unwrap_err(),
            ProtocolError::UnknownVariant {
                message: "ServerEnvelope"
            }
        );
    }
}
