//! Client-layer failures.

use sqlly_diagram_model::{CommandId, DiagramId, SessionId};
use sqlly_diagram_protocol::error::ProtocolError;

use crate::engine_api::DiagramError;

/// Errors a [`crate::DiagramSession`] surfaces to its host.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ClientError {
    /// The session is not open; commands need an open room.
    #[error("session is not open (state: {0:?})")]
    NotOpen(crate::session::SessionState),
    /// The session is resyncing from a snapshot; new batches are blocked
    /// until the snapshot lands (Spec §5.1: block dependent batches).
    #[error("session is resyncing; the batch was not queued")]
    ResyncInProgress,
    /// The local pre-check rejected the batch (lightweight feedback before
    /// the optimistic apply, Spec §6). Nothing was queued or sent.
    #[error("local pre-check rejected the batch: {0}")]
    RejectedLocally(#[source] DiagramError),
    /// The snapshot could not be applied (hash mismatch, undecodable
    /// payload, chunked page without a reassembly path).
    #[error("snapshot rejected: {0}")]
    InvalidSnapshot(String),
    /// No pending command with this ID to retry.
    #[error("no pending command {0}")]
    UnknownCommand(CommandId),
    /// A wire-level failure while encoding an outgoing batch.
    #[error("protocol failure: {0}")]
    Protocol(#[source] ProtocolError),
}

/// Which session/diagram context a failure refers to, when the caller needs
/// the display strings.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SessionContext {
    /// The bound session, when the handshake completed.
    pub session: Option<SessionId>,
    /// The diagram this session edits.
    pub diagram: Option<DiagramId>,
}
