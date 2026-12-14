//! Room access guard enforcing tenant/room isolation, default-private rooms,
//! per-command role gates, subscription checks, active-session disconnect on
//! revocation, and metadata-only auditing (Spec §13).

use std::collections::BTreeMap;

use sqlly_diagram_model::{ActorId, CommandId, DiagramId, SessionId};
use sqlly_diagram_protocol::uuid as wire_uuid;
use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_room::{CloseReason, Role, Room, RoomError, SessionJoin, engine_api};
use uuid::Uuid;

use crate::audit::{AuditAction, AuditEvent, AuditOutcome, AuditSink};
use crate::auth::{AuthError, Principal, RoomId, TenantId, TokenValidator};
use crate::invite::{InviteError, InviteStore};

/// Untrusted client-supplied identity/role hints that [`RoomAccessGuard`]
/// MUST ignore in favor of the verified [`Principal`] (Spec §13: "Avoid
/// trusting client actor IDs, names, permissions or tenant IDs").
#[derive(Clone, Debug, Default)]
pub struct ClientHints {
    /// Client-claimed actor ID (ignored).
    pub claimed_actor: Option<ActorId>,
    /// Client-claimed tenant ID (ignored).
    pub claimed_tenant: Option<TenantId>,
    /// Client-claimed role (ignored).
    pub claimed_role: Option<wire::SessionRole>,
    /// Client-claimed display name (ignored).
    pub claimed_display_name: Option<String>,
}

/// Access-control failure returned by [`RoomAccessGuard`].
#[derive(Debug, thiserror::Error)]
pub enum GuardError {
    /// Bearer token failed authentication.
    #[error("authentication failed: {0}")]
    Auth(#[from] AuthError),
    /// Caller's verified tenant does not match the room's tenant.
    #[error(
        "tenant isolation violation: principal tenant {principal_tenant} != room tenant {room_tenant}"
    )]
    TenantIsolationViolation {
        /// Tenant carried by verified token.
        principal_tenant: TenantId,
        /// Tenant owning the target room.
        room_tenant: TenantId,
    },
    /// Caller's verified room scope or request targets a different room.
    #[error("room isolation violation: principal/request room {requested} != target room {target}")]
    RoomScopeViolation {
        /// Room requested or scoped in token.
        requested: RoomId,
        /// Target room guarded by this instance.
        target: RoomId,
    },
    /// Account principal is not a member of this private room (Spec §13:
    /// default private room, no implicit public access).
    #[error("actor {actor_id} is not a member of room {room_id}")]
    NotAMember {
        /// Account actor ID.
        actor_id: ActorId,
        /// Private room ID.
        room_id: RoomId,
    },
    /// Session role is not permitted to mutate the diagram (`Viewer`).
    #[error("role {role:?} is not authorized to submit commands")]
    UnauthorizedWrite {
        /// Effective session role.
        role: Role,
    },
    /// Session is not registered with this guard.
    #[error("session {0} is not authorized for this room")]
    SessionNotAuthorized(SessionId),
    /// Session's backing token, invite, or membership was revoked.
    #[error("session {0} was disconnected due to revocation")]
    SessionRevoked(SessionId),
    /// Underlying room-layer failure.
    #[error("room error: {0}")]
    Room(#[from] RoomError),
}

#[derive(Clone, Debug)]
struct AuthorizedSession {
    principal: Principal,
}

/// Per-room authorization boundary sitting in front of a [`Room`] (Spec §13).
#[derive(Clone, Debug)]
pub struct RoomAccessGuard {
    tenant_id: TenantId,
    room_id: RoomId,
    members: BTreeMap<ActorId, Role>,
    active_sessions: BTreeMap<SessionId, AuthorizedSession>,
}

impl RoomAccessGuard {
    /// Create a default-private room guard (no implicit public access) with
    /// one initial owner.
    #[must_use]
    pub fn new_private(tenant_id: TenantId, room_id: RoomId, owner: ActorId) -> Self {
        let mut members = BTreeMap::new();
        members.insert(owner, Role::Owner);
        Self {
            tenant_id,
            room_id,
            members,
            active_sessions: BTreeMap::new(),
        }
    }

    /// Owning tenant ID.
    #[must_use]
    pub const fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    /// Guarded room ID.
    #[must_use]
    pub const fn room_id(&self) -> RoomId {
        self.room_id
    }

    /// Grant or update an account member's role in this room.
    pub fn grant_member(&mut self, actor: ActorId, role: Role) {
        self.members.insert(actor, role);
    }

    /// Number of currently authorized active sessions.
    #[must_use]
    pub fn active_session_count(&self) -> usize {
        self.active_sessions.len()
    }

    /// Authenticate, authorize, and open a session in `room`.
    ///
    /// Ignores `client_hints` completely — identity, tenant, room scope,
    /// display name, and role come exclusively from `validator`, `invites`,
    /// and this guard's membership table (Spec §13).
    #[allow(clippy::too_many_arguments)]
    pub fn open_session(
        &mut self,
        room: &mut Room,
        session_id: SessionId,
        token: &str,
        request: wire::OpenRoomRequest,
        client_hints: Option<&ClientHints>,
        validator: &dyn TokenValidator,
        invites: Option<&dyn InviteStore>,
        audit: &mut dyn AuditSink,
        now_ms: u64,
    ) -> Result<Principal, GuardError> {
        // Explicitly never trust client-supplied identity/role/tenant/name.
        let _ = client_hints;

        let principal = match validator.validate(token, now_ms) {
            Ok(p) => p,
            Err(err) => {
                self.audit_denied(
                    audit,
                    now_ms,
                    ActorId::NIL,
                    Some(session_id),
                    None,
                    Vec::new(),
                    "auth_failed",
                );
                return Err(GuardError::Auth(err));
            }
        };

        // 1. Strict tenant isolation.
        if principal.tenant_id() != self.tenant_id {
            self.audit_denied(
                audit,
                now_ms,
                principal.actor_id(),
                Some(session_id),
                None,
                Vec::new(),
                "tenant_mismatch",
            );
            return Err(GuardError::TenantIsolationViolation {
                principal_tenant: principal.tenant_id(),
                room_tenant: self.tenant_id,
            });
        }

        // 2. Request diagram_id must match the guarded room.
        if let Ok(req_uuid) = wire_uuid::uuid_from_bytes(&request.diagram_id, "diagram_id") {
            let req_room = RoomId::from(DiagramId::new(req_uuid));
            if req_room != self.room_id {
                self.audit_denied(
                    audit,
                    now_ms,
                    principal.actor_id(),
                    Some(session_id),
                    None,
                    Vec::new(),
                    "room_mismatch",
                );
                return Err(GuardError::RoomScopeViolation {
                    requested: req_room,
                    target: self.room_id,
                });
            }
        }

        // 3. Resolve effective role from verified principal + room ACL / invite.
        let role = match &principal {
            Principal::Guest(guest) => {
                if guest.room_id != self.room_id {
                    self.audit_denied(
                        audit,
                        now_ms,
                        principal.actor_id(),
                        Some(session_id),
                        None,
                        Vec::new(),
                        "guest_room_scope_violation",
                    );
                    return Err(GuardError::RoomScopeViolation {
                        requested: guest.room_id,
                        target: self.room_id,
                    });
                }
                if let Some(store) = invites
                    && !store.is_active(guest.invite_id, now_ms)
                {
                    self.audit_denied(
                        audit,
                        now_ms,
                        principal.actor_id(),
                        Some(session_id),
                        None,
                        Vec::new(),
                        "invite_inactive",
                    );
                    return Err(GuardError::Auth(AuthError::Revoked {
                        token_id: guest.token_id.clone(),
                    }));
                }
                guest.role
            }
            Principal::Account(account) => match self.members.get(&account.actor_id).copied() {
                Some(member_role) => member_role,
                None => {
                    self.audit_denied(
                        audit,
                        now_ms,
                        principal.actor_id(),
                        Some(session_id),
                        None,
                        Vec::new(),
                        "not_a_member",
                    );
                    return Err(GuardError::NotAMember {
                        actor_id: account.actor_id,
                        room_id: self.room_id,
                    });
                }
            },
        };

        let join = SessionJoin {
            session_id,
            actor: principal.actor_id(),
            display_name: principal.display_name().to_owned(),
            role: role.to_wire(),
            request,
        };
        room.open_session(join, now_ms)?;
        self.active_sessions.insert(
            session_id,
            AuthorizedSession {
                principal: principal.clone(),
            },
        );
        audit.record(AuditEvent {
            timestamp_ms: now_ms,
            tenant_id: self.tenant_id,
            room_id: self.room_id,
            actor_id: principal.actor_id(),
            session_id: Some(session_id),
            command_id: None,
            object_ids: Vec::new(),
            action: AuditAction::RoomOpened,
            outcome: AuditOutcome::Allowed,
        });
        Ok(principal)
    }

    /// Authorize and forward one realtime client envelope to `room`.
    ///
    /// Checks subscription membership, live token/invite/member revocation
    /// (disconnecting active sessions immediately on revocation), and
    /// per-command role enforcement (`Viewer` denied writes; `Editor`/`Admin`/
    /// `Owner` allowed). Logs metadata-only audit events for commands without
    /// ever logging schema text, cursor coordinates, or secrets (Spec §13).
    #[allow(clippy::too_many_arguments)]
    pub fn handle_envelope(
        &mut self,
        room: &mut Room,
        session_id: SessionId,
        envelope: &wire::ClientEnvelope,
        validator: &dyn TokenValidator,
        invites: Option<&dyn InviteStore>,
        audit: &mut dyn AuditSink,
        now_ms: u64,
    ) -> Result<(), GuardError> {
        let Some(auth_session) = self.active_sessions.get(&session_id).cloned() else {
            self.audit_denied(
                audit,
                now_ms,
                ActorId::NIL,
                Some(session_id),
                None,
                Vec::new(),
                "session_not_authorized",
            );
            return Err(GuardError::SessionNotAuthorized(session_id));
        };

        // Re-check live revocation on every inbound envelope (Spec §13:
        // "check each command and subscription; revocation disconnects active sessions").
        let revoked = validator.is_token_revoked(auth_session.principal.token_id())
            || match &auth_session.principal {
                Principal::Guest(g) => {
                    invites.is_some_and(|store| !store.is_active(g.invite_id, now_ms))
                }
                Principal::Account(a) => !self.members.contains_key(&a.actor_id),
            };
        if revoked {
            self.active_sessions.remove(&session_id);
            let _ = room.disconnect_session(session_id, CloseReason::Revoked);
            audit.record(AuditEvent {
                timestamp_ms: now_ms,
                tenant_id: self.tenant_id,
                room_id: self.room_id,
                actor_id: auth_session.principal.actor_id(),
                session_id: Some(session_id),
                command_id: None,
                object_ids: Vec::new(),
                action: AuditAction::SessionDisconnected,
                outcome: AuditOutcome::Denied { reason: "revoked" },
            });
            return Err(GuardError::SessionRevoked(session_id));
        }

        // Refresh account role in case it was downgraded (e.g., Editor -> Viewer).
        let effective_role = match &auth_session.principal {
            Principal::Account(a) => self
                .members
                .get(&a.actor_id)
                .copied()
                .unwrap_or(Role::Viewer),
            Principal::Guest(g) => g.role,
        };

        match &envelope.body {
            Some(ClientBody::Command(batch)) => {
                let command_id = wire_uuid::uuid_from_bytes(&batch.command_id, "command_id")
                    .map(CommandId::new)
                    .ok();
                let object_ids = extract_object_uuids(batch, auth_session.principal.actor_id());

                if !effective_role.can_submit() {
                    self.audit_denied(
                        audit,
                        now_ms,
                        auth_session.principal.actor_id(),
                        Some(session_id),
                        command_id,
                        object_ids,
                        "unauthorized_write",
                    );
                    return Err(GuardError::UnauthorizedWrite {
                        role: effective_role,
                    });
                }

                room.handle_envelope(session_id, envelope, now_ms)?;
                audit.record(AuditEvent {
                    timestamp_ms: now_ms,
                    tenant_id: self.tenant_id,
                    room_id: self.room_id,
                    actor_id: auth_session.principal.actor_id(),
                    session_id: Some(session_id),
                    command_id,
                    object_ids,
                    action: AuditAction::CommandSubmitted,
                    outcome: AuditOutcome::Allowed,
                });
                Ok(())
            }
            // Presence, Resume, Ping: allowed for any authorized subscriber
            // (including Viewers). Presence cursor traffic is NEVER written
            // to the audit log (Spec §7, §13).
            _ => {
                room.handle_envelope(session_id, envelope, now_ms)?;
                Ok(())
            }
        }
    }

    /// Revoke an invitation in `invites` and immediately disconnect every
    /// active guest session bound to it from `room` (Spec §13).
    pub fn revoke_invite_and_disconnect(
        &mut self,
        room: &mut Room,
        invite_id: Uuid,
        invites: &mut dyn InviteStore,
        audit: &mut dyn AuditSink,
        now_ms: u64,
    ) -> Result<Vec<SessionId>, InviteError> {
        invites.revoke(invite_id, now_ms)?;
        let victim_sessions: Vec<(SessionId, ActorId)> = self
            .active_sessions
            .iter()
            .filter_map(|(&sid, session)| match &session.principal {
                Principal::Guest(g) if g.invite_id == invite_id => Some((sid, g.session_actor_id)),
                _ => None,
            })
            .collect();

        let mut disconnected = Vec::with_capacity(victim_sessions.len());
        for (sid, actor_id) in victim_sessions {
            self.active_sessions.remove(&sid);
            let _ = room.disconnect_session(sid, CloseReason::Revoked);
            disconnected.push(sid);
            audit.record(AuditEvent {
                timestamp_ms: now_ms,
                tenant_id: self.tenant_id,
                room_id: self.room_id,
                actor_id,
                session_id: Some(sid),
                command_id: None,
                object_ids: vec![invite_id],
                action: AuditAction::SessionDisconnected,
                outcome: AuditOutcome::Denied {
                    reason: "invite_revoked",
                },
            });
        }
        Ok(disconnected)
    }

    /// Remove an account member from this room and immediately disconnect all
    /// of their active sessions (Spec §13).
    pub fn revoke_member_and_disconnect(
        &mut self,
        room: &mut Room,
        actor_id: ActorId,
        audit: &mut dyn AuditSink,
        now_ms: u64,
    ) -> Vec<SessionId> {
        self.members.remove(&actor_id);
        let victims: Vec<SessionId> = self
            .active_sessions
            .iter()
            .filter_map(|(&sid, session)| match &session.principal {
                Principal::Account(a) if a.actor_id == actor_id => Some(sid),
                _ => None,
            })
            .collect();
        for &sid in &victims {
            self.active_sessions.remove(&sid);
            let _ = room.disconnect_session(sid, CloseReason::Revoked);
            audit.record(AuditEvent {
                timestamp_ms: now_ms,
                tenant_id: self.tenant_id,
                room_id: self.room_id,
                actor_id,
                session_id: Some(sid),
                command_id: None,
                object_ids: Vec::new(),
                action: AuditAction::SessionDisconnected,
                outcome: AuditOutcome::Denied {
                    reason: "member_revoked",
                },
            });
        }
        victims
    }

    /// Immediately disconnect any active session backed by `token_id`.
    pub fn revoke_token_and_disconnect(
        &mut self,
        room: &mut Room,
        token_id: &str,
        audit: &mut dyn AuditSink,
        now_ms: u64,
    ) -> Vec<SessionId> {
        let victims: Vec<(SessionId, ActorId)> = self
            .active_sessions
            .iter()
            .filter_map(|(&sid, session)| {
                (session.principal.token_id() == token_id)
                    .then_some((sid, session.principal.actor_id()))
            })
            .collect();
        let mut disconnected = Vec::with_capacity(victims.len());
        for (sid, actor_id) in victims {
            self.active_sessions.remove(&sid);
            let _ = room.disconnect_session(sid, CloseReason::Revoked);
            disconnected.push(sid);
            audit.record(AuditEvent {
                timestamp_ms: now_ms,
                tenant_id: self.tenant_id,
                room_id: self.room_id,
                actor_id,
                session_id: Some(sid),
                command_id: None,
                object_ids: Vec::new(),
                action: AuditAction::SessionDisconnected,
                outcome: AuditOutcome::Denied {
                    reason: "token_revoked",
                },
            });
        }
        disconnected
    }

    #[allow(clippy::too_many_arguments)]
    fn audit_denied(
        &self,
        audit: &mut dyn AuditSink,
        timestamp_ms: u64,
        actor_id: ActorId,
        session_id: Option<SessionId>,
        command_id: Option<CommandId>,
        object_ids: Vec<Uuid>,
        reason: &'static str,
    ) {
        audit.record(AuditEvent {
            timestamp_ms,
            tenant_id: self.tenant_id,
            room_id: self.room_id,
            actor_id,
            session_id,
            command_id,
            object_ids,
            action: AuditAction::AccessDenied,
            outcome: AuditOutcome::Denied { reason },
        });
    }
}

/// Extract ONLY typed object UUIDs touched by a wire `CommandBatch` — never
/// names, comments, SQL expressions, or definitions (Spec §13).
fn extract_object_uuids(batch: &wire::CommandBatch, actor: ActorId) -> Vec<Uuid> {
    match engine_api::command_batch_from_wire(batch.clone(), actor) {
        Ok(engine_batch) => engine_api::operation_objects(&engine_batch.operations)
            .into_iter()
            .map(Uuid::from)
            .collect(),
        Err(_) => Vec::new(),
    }
}
