//! Errors the room surfaces to its host.

use sqlly_diagram_model::{DiagramId, SessionId};
use sqlly_diagram_protocol::error::ProtocolError;

/// Why a session was disconnected.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum CloseReason {
    /// No envelope (not even a heartbeat) for `heartbeat_timeout_ms`.
    HeartbeatTimeout,
    /// The session's outbound queue overflowed; it was told to resync.
    SlowSubscriber,
    /// The host dropped the connection.
    HostDisconnect,
    /// The session's credentials, invite, or room membership were revoked.
    Revoked,
}

impl CloseReason {
    /// Stable machine-readable name, for logs and tests.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HeartbeatTimeout => "heartbeat_timeout",
            Self::SlowSubscriber => "slow_subscriber",
            Self::HostDisconnect => "host_disconnect",
            Self::Revoked => "revoked",
        }
    }
}

/// Room-layer failures. Envelope-content failures surface as rejections
/// through the wire `CommandResult`; these are the failures a host must
/// handle at the session/room level.
#[derive(Debug, thiserror::Error)]
pub enum RoomError {
    /// The session ID is unknown (never opened, already closed, or TTL'd).
    #[error("session {0} is not open")]
    UnknownSession(SessionId),
    /// The session was closed earlier (timeout, slow subscriber, host, revoked).
    #[error("session {session} is closed ({reason})")]
    SessionClosed {
        /// The closed session.
        session: SessionId,
        /// Why it closed.
        reason: &'static str,
    },
    /// The session ID is already taken.
    #[error("session {0} already exists")]
    SessionExists(SessionId),
    /// The handshake asked for a different diagram than this room serves.
    #[error("handshake targets diagram {requested} but this room serves {actual}")]
    DiagramMismatch {
        /// Diagram ID requested by the client.
        requested: DiagramId,
        /// Diagram ID owned by this room.
        actual: DiagramId,
    },
    /// The host's durable commit hook failed before state was installed
    /// (Spec §5.3: neither publish nor report an accepted revision).
    #[error("durable commit failed: {0}")]
    CommitFailed(String),
    /// The envelope failed post-decode validation or carried an unsupported
    /// protocol version / unknown capability bit. The host should drop the
    /// connection.
    #[error("protocol violation: {0}")]
    Protocol(#[source] ProtocolError),
    /// A peer declared a capability bit this build does not know: it speaks a
    /// newer minor version; treat as a protocol mismatch (Spec §6.2).
    #[error("peer declared unknown capability bits (protocol mismatch)")]
    ProtocolMismatch,
}
