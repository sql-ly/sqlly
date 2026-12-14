//! Metadata-only audit logging with redaction guarantees (Spec §13).
//!
//! Per Spec §13: "Log metadata for audit (actor, command ID, object IDs,
//! result) without schema text, cursor data or secrets unless explicitly
//! approved."
//!
//! [`AuditEvent`] enforces this **structurally at compile time**: every
//! dynamic field is a typed UUID or timestamp, and outcome/reason strings are
//! `&'static str` closed constants. There are NO free-form `String` payload
//! fields that could accidentally capture schema names, table/column names,
//! SQL expressions, display names, cursor coordinates, or bearer/invite
//! tokens.

use serde::Serialize;
use sqlly_diagram_model::{ActorId, CommandId, SessionId};
use uuid::Uuid;

use crate::auth::{RoomId, TenantId};

/// Audited lifecycle or security action.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditAction {
    /// A session opened (or was denied opening) a room.
    RoomOpened,
    /// A session submitted (or was denied submitting) a command batch.
    CommandSubmitted,
    /// A session was disconnected (e.g., on revocation).
    SessionDisconnected,
    /// Access was denied (auth, tenant/room isolation, membership, role).
    AccessDenied,
    /// An invitation was created.
    InviteCreated,
    /// An invitation was redeemed.
    InviteRedeemed,
    /// An invitation was revoked.
    InviteRevoked,
}

/// Closed-vocabulary outcome of an audited action.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AuditOutcome {
    /// Action permitted and forwarded.
    Allowed,
    /// Command rejected by the room/engine with a static code.
    Rejected {
        /// Machine-readable static rejection code.
        code: &'static str,
    },
    /// Access denied by the cloud guard with a static reason tag.
    Denied {
        /// Machine-readable static denial reason.
        reason: &'static str,
    },
}

/// One metadata-only audit log entry (Spec §13).
///
/// By construction, contains zero schema names, SQL text, cursor coordinates,
/// display names, or secrets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuditEvent {
    /// Event timestamp in epoch milliseconds.
    pub timestamp_ms: u64,
    /// Tenant owning the room.
    pub tenant_id: TenantId,
    /// Target room identifier.
    pub room_id: RoomId,
    /// Verified actor ID (or nil UUID if authentication failed before
    /// establishing a principal).
    pub actor_id: ActorId,
    /// Session ID involved, when applicable.
    pub session_id: Option<SessionId>,
    /// Command idempotency key, when the action is a command submission.
    pub command_id: Option<CommandId>,
    /// Affected object UUIDs ONLY (never object names or definitions).
    pub object_ids: Vec<Uuid>,
    /// Audited action kind.
    pub action: AuditAction,
    /// Static outcome classification.
    pub outcome: AuditOutcome,
}

/// Destination for audit records.
pub trait AuditSink {
    /// Append one metadata-only audit event.
    fn record(&mut self, event: AuditEvent);
}

/// In-memory reference [`AuditSink`] for contract tests.
#[derive(Clone, Debug, Default)]
pub struct InMemoryAuditSink {
    events: Vec<AuditEvent>,
}

impl InMemoryAuditSink {
    /// Empty sink.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Recorded events in insertion order.
    #[must_use]
    pub fn events(&self) -> &[AuditEvent] {
        &self.events
    }

    /// Clear recorded events.
    pub fn clear(&mut self) {
        self.events.clear();
    }
}

impl AuditSink for InMemoryAuditSink {
    fn record(&mut self, event: AuditEvent) {
        self.events.push(event);
    }
}
