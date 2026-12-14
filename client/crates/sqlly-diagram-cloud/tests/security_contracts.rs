//! Spec §14 Security Contract Suite for `sqlly-diagram-cloud`:
//!
//! * Guest spoofing (forged signature, wrong issuer/audience, missing invite or
//!   room scope, untrusted client-supplied actor/role/tenant/name hints);
//! * Viewer write denial vs Owner/Admin/Editor write allowance;
//! * Default private room (non-member account denied);
//! * Cross-room & cross-tenant access denial;
//! * Expired, revoked, and use-limit exhausted invitations;
//! * SHA-256 hashing of invitation tokens at rest;
//! * Immediate active-session disconnect on invite/member/token revocation;
//! * Audit log metadata-only redaction (no schema names, SQL, cursors, or
//!   secrets anywhere in serialized audit records).

use std::collections::BTreeMap;

use sqlly_diagram_cloud::auth::ClaimRole;
use sqlly_diagram_cloud::{
    AuditAction, AuditOutcome, AuthError, ClientHints, DeterministicEntropy, GuardError,
    HmacTokenValidator, InMemoryAuditSink, InMemoryInviteStore, InviteConfig, InviteError,
    InviteStore, Principal, RoomAccessGuard, RoomId, TenantId, TokenClaims,
};
use sqlly_diagram_model::{
    ActorId, Column, ColumnId, CommandId, Diagram, DiagramId, DiagramLayout, Dialect, Entity,
    EntityId, EntityKind, ExtensionBag, NameComparison, Schema, SchemaId, SessionId,
};
use sqlly_diagram_protocol::capability::{CHUNKED_SNAPSHOT, DRAG_PREVIEWS, PRESENCE, RESUME};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_room::{CloseReason, Role, Room, RoomConfig, SessionState, engine_api};
use uuid::Uuid;

const ISSUER: &str = "https://auth.sqlly.app";
const AUDIENCE: &str = "sqlly-diagram-cloud";
const SIGNING_KEY: &[u8] = b"super-secret-cloud-test-hmac-key-2026";
const ALL_CAPS: u64 = CHUNKED_SNAPSHOT | PRESENCE | DRAG_PREVIEWS | RESUME;

fn uid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn tenant(n: u128) -> TenantId {
    TenantId::new(uid(0x1000 + n))
}

fn actor(n: u128) -> ActorId {
    ActorId::new(uid(0x2000 + n))
}

fn session(n: u128) -> SessionId {
    SessionId::new(uid(0x3000 + n))
}

fn fixture_diagram(diagram_n: u128) -> (Diagram, EntityId, ColumnId) {
    let diagram_id = DiagramId::new(uid(diagram_n));
    let schema_id = SchemaId::new(uid(diagram_n * 100 + 1));
    let entity_id = EntityId::new(uid(diagram_n * 100 + 2));
    let col_id = ColumnId::new(uid(diagram_n * 100 + 3));

    let col = Column {
        id: col_id,
        name: "ssn_encrypted".into(),
        ordinal: 0,
        normalized_type: "text".into(),
        raw_type: "text".into(),
        length: None,
        precision: None,
        scale: None,
        nullable: false,
        default: None,
        generation: None,
        collation: None,
        comment: Some("CONFIDENTIAL_SALARY_COLUMN".into()),
    };
    let entity = Entity {
        id: entity_id,
        schema: schema_id,
        kind: EntityKind::Table,
        name: "payroll_salaries".into(),
        columns: vec![col_id],
        column_data: BTreeMap::from([(col_id, col)]),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: Some("CONFIDENTIAL_TABLE_COMMENT".into()),
        definition: None,
        source_identity: None,
    };
    let diagram = Diagram {
        id: diagram_id,
        format_version: sqlly_diagram_model::FORMAT_VERSION,
        name: "hr_confidential_schema".into(),
        dialect: Dialect::Postgres,
        sources: BTreeMap::new(),
        schemas: BTreeMap::from([(
            schema_id,
            Schema {
                id: schema_id,
                source: None,
                name: "hr_private".into(),
                comment: None,
                comparison: NameComparison::CaseInsensitive,
            },
        )]),
        entities: BTreeMap::from([(entity_id, entity)]),
        relationships: BTreeMap::new(),
        custom_types: BTreeMap::new(),
        areas: BTreeMap::new(),
        notes: BTreeMap::new(),
        layout: DiagramLayout {
            positions: BTreeMap::new(),
            sizes: BTreeMap::new(),
            display_modes: BTreeMap::new(),
            entity_colors: BTreeMap::new(),
            edge_waypoints: BTreeMap::new(),
            z_order: vec![entity_id],
        },
        extensions: ExtensionBag::default(),
    };
    (diagram, entity_id, col_id)
}

fn open_request(diagram_id: DiagramId) -> wire::OpenRoomRequest {
    wire::OpenRoomRequest {
        diagram_id: diagram_id.as_uuid().as_bytes().to_vec(),
        protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
        protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
        last_revision: 0,
        capability_mask: ALL_CAPS,
    }
}

fn rename_envelope(
    diagram_id: DiagramId,
    entity_id: EntityId,
    cmd_n: u128,
    new_name: &str,
    base_revision: u64,
) -> wire::ClientEnvelope {
    let batch = engine_api::CommandBatch {
        diagram_id,
        command_id: CommandId::new(uid(0x9000 + cmd_n)),
        actor: ActorId::NIL,
        base_revision,
        operations: vec![engine_api::Operation::RenameEntity {
            id: entity_id,
            name: new_name.to_owned(),
        }],
        preconditions: vec![],
    };
    wire::ClientEnvelope {
        body: Some(ClientBody::Command(
            engine_api::command_batch_to_wire(&batch).unwrap(),
        )),
    }
}

fn account_token(
    validator: &HmacTokenValidator,
    tenant_id: TenantId,
    actor_id: ActorId,
    name: &str,
    jti: &str,
    issued_at_ms: u64,
    expires_at_ms: u64,
) -> String {
    validator.issue(&TokenClaims {
        issuer: ISSUER.into(),
        audience: AUDIENCE.into(),
        subject_actor_id: actor_id,
        tenant_id,
        display_name: name.into(),
        is_guest: false,
        room_scope: None,
        invite_id: None,
        guest_role: None,
        token_id: jti.into(),
        issued_at_ms,
        expires_at_ms,
    })
}

#[test]
fn guest_spoofing_is_denied_and_client_hints_are_ignored() {
    let validator = HmacTokenValidator::new(ISSUER, AUDIENCE, SIGNING_KEY);
    let rogue_validator = HmacTokenValidator::new(ISSUER, AUDIENCE, b"wrong-key");
    let mut invites = InMemoryInviteStore::new();
    let mut audit = InMemoryAuditSink::new();
    let mut entropy = DeterministicEntropy::new(1);

    let t1 = tenant(1);
    let owner = actor(1);
    let (diagram, _, _) = fixture_diagram(1);
    let room_id = RoomId::from(diagram.id);
    let mut room = Room::with_engine(diagram.clone(), RoomConfig::default());
    let mut guard = RoomAccessGuard::new_private(t1, room_id, owner);

    // 1. Plain display name without a signed token is rejected (name alone is not auth).
    let err = guard
        .open_session(
            &mut room,
            session(1),
            "Alex",
            open_request(diagram.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_000,
        )
        .unwrap_err();
    assert!(matches!(err, GuardError::Auth(AuthError::InvalidFormat)));

    // 2. Forged signature (signed with attacker's key) is rejected.
    let forged = rogue_validator.issue(&TokenClaims {
        issuer: ISSUER.into(),
        audience: AUDIENCE.into(),
        subject_actor_id: owner,
        tenant_id: t1,
        display_name: "spoofed_owner".into(),
        is_guest: true,
        room_scope: Some(room_id),
        invite_id: Some(uid(777)),
        guest_role: Some(ClaimRole::Owner),
        token_id: "forged-1".into(),
        issued_at_ms: 0,
        expires_at_ms: 100_000,
    });
    let err = guard
        .open_session(
            &mut room,
            session(2),
            &forged,
            open_request(diagram.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_000,
        )
        .unwrap_err();
    assert!(matches!(err, GuardError::Auth(AuthError::InvalidSignature)));

    // 3. Guest token missing invite binding or room scope is rejected.
    let no_invite = validator.issue(&TokenClaims {
        issuer: ISSUER.into(),
        audience: AUDIENCE.into(),
        subject_actor_id: actor(99),
        tenant_id: t1,
        display_name: "rogue".into(),
        is_guest: true,
        room_scope: Some(room_id),
        invite_id: None,
        guest_role: Some(ClaimRole::Editor),
        token_id: "g-no-inv".into(),
        issued_at_ms: 0,
        expires_at_ms: 100_000,
    });
    let err = guard
        .open_session(
            &mut room,
            session(3),
            &no_invite,
            open_request(diagram.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_000,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GuardError::Auth(AuthError::MissingInviteBinding)
    ));

    // 4. Legitimate Viewer guest attempting to spoof Owner/Actor/Name via ClientHints:
    //    guard ignores hints completely and opens as Viewer with server-issued identity!
    let issued = invites
        .create(
            InviteConfig {
                tenant_id: t1,
                room_id,
                role: wire::SessionRole::Viewer,
                created_by: owner,
                expires_at_ms: 50_000,
                max_uses: Some(1),
            },
            1_000,
            &mut entropy,
        )
        .unwrap();
    let redeemed = invites
        .redeem(&issued.raw_token, t1, room_id, 1_100)
        .unwrap();
    let claims = redeemed
        .build_guest_claims(
            ISSUER,
            AUDIENCE,
            "Guest Viewer",
            1_100,
            10_000,
            &mut entropy,
        )
        .unwrap();
    let token = validator.issue(&claims);

    let spoofed_hints = ClientHints {
        claimed_actor: Some(owner),
        claimed_tenant: Some(tenant(999)),
        claimed_role: Some(wire::SessionRole::Owner),
        claimed_display_name: Some("IMPOSTER_ADMIN".into()),
    };
    let principal = guard
        .open_session(
            &mut room,
            session(4),
            &token,
            open_request(diagram.id),
            Some(&spoofed_hints),
            &validator,
            Some(&invites),
            &mut audit,
            1_200,
        )
        .unwrap();
    assert!(matches!(principal, Principal::Guest(ref g) if g.role == Role::Viewer));
    let info = room.session_info(session(4)).unwrap();
    assert_eq!(info.role, Role::Viewer, "spoofed role hint must be ignored");
    assert_eq!(info.display_name, "Guest Viewer");
    assert_ne!(
        info.actor, owner,
        "spoofed actor hint must never impersonate owner"
    );
}

#[test]
fn viewer_is_denied_writes_while_editor_admin_owner_can_write() {
    let validator = HmacTokenValidator::new(ISSUER, AUDIENCE, SIGNING_KEY);
    let mut audit = InMemoryAuditSink::new();

    let t1 = tenant(1);
    let owner = actor(1);
    let admin = actor(2);
    let editor = actor(3);
    let viewer = actor(4);

    let (diagram, entity_id, _) = fixture_diagram(2);
    let room_id = RoomId::from(diagram.id);
    let mut room = Room::with_engine(diagram.clone(), RoomConfig::default());
    let mut guard = RoomAccessGuard::new_private(t1, room_id, owner);
    guard.grant_member(admin, Role::Admin);
    guard.grant_member(editor, Role::Editor);
    guard.grant_member(viewer, Role::Viewer);

    for (idx, (act, name)) in [
        (owner, "owner"),
        (admin, "admin"),
        (editor, "editor"),
        (viewer, "viewer"),
    ]
    .into_iter()
    .enumerate()
    {
        let tok = account_token(&validator, t1, act, name, &format!("jti-{idx}"), 0, 100_000);
        guard
            .open_session(
                &mut room,
                session(idx as u128 + 1),
                &tok,
                open_request(diagram.id),
                None,
                &validator,
                None,
                &mut audit,
                1_000,
            )
            .unwrap();
    }

    // Viewer can subscribe and send presence/pings...
    let ping = wire::ClientEnvelope::heartbeat(42);
    guard
        .handle_envelope(
            &mut room,
            session(4),
            &ping,
            &validator,
            None,
            &mut audit,
            1_100,
        )
        .expect("viewer can heartbeat");
    let presence = wire::ClientEnvelope {
        body: Some(ClientBody::Presence(wire::Presence {
            sequence: 1,
            cursor: Some(wire::Cursor {
                x: 100,
                y: 200,
                visible: true,
            }),
            ..Default::default()
        })),
    };
    guard
        .handle_envelope(
            &mut room,
            session(4),
            &presence,
            &validator,
            None,
            &mut audit,
            1_150,
        )
        .expect("viewer can publish presence");

    // ...but Viewer is DENIED writes!
    let err = guard
        .handle_envelope(
            &mut room,
            session(4),
            &rename_envelope(diagram.id, entity_id, 1, "hacked", 0),
            &validator,
            None,
            &mut audit,
            1_200,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GuardError::UnauthorizedWrite { role: Role::Viewer }
    ));
    assert_eq!(room.revision(), 0, "viewer write must never mutate room");

    // Owner, Admin, and Editor are all allowed to write.
    for (rev_idx, (sid, new_name)) in [
        (session(1), "owner_renamed"),
        (session(2), "admin_renamed"),
        (session(3), "editor_renamed"),
    ]
    .into_iter()
    .enumerate()
    {
        guard
            .handle_envelope(
                &mut room,
                sid,
                &rename_envelope(
                    diagram.id,
                    entity_id,
                    rev_idx as u128 + 10,
                    new_name,
                    rev_idx as u64,
                ),
                &validator,
                None,
                &mut audit,
                1_300 + rev_idx as u64,
            )
            .expect("write-capable role must succeed");
    }
    assert_eq!(room.revision(), 3);
    assert_eq!(room.diagram().entities[&entity_id].name, "editor_renamed");
}

#[test]
fn cross_room_cross_tenant_and_private_room_access_are_denied() {
    let validator = HmacTokenValidator::new(ISSUER, AUDIENCE, SIGNING_KEY);
    let mut invites = InMemoryInviteStore::new();
    let mut audit = InMemoryAuditSink::new();
    let mut entropy = DeterministicEntropy::new(77);

    let tenant_a = tenant(1);
    let tenant_b = tenant(2);
    let owner_a = actor(1);
    let stranger_a = actor(2);
    let owner_b = actor(3);

    let (diagram_a, _, _) = fixture_diagram(10);
    let (diagram_b, _, _) = fixture_diagram(20);
    let room_a_id = RoomId::from(diagram_a.id);
    let room_b_id = RoomId::from(diagram_b.id);

    let mut room_a = Room::with_engine(diagram_a.clone(), RoomConfig::default());
    let mut guard_a = RoomAccessGuard::new_private(tenant_a, room_a_id, owner_a);

    // 1. Default private room: same-tenant account who is NOT a member is denied!
    let stranger_tok = account_token(
        &validator, tenant_a, stranger_a, "stranger", "j-1", 0, 100_000,
    );
    let err = guard_a
        .open_session(
            &mut room_a,
            session(1),
            &stranger_tok,
            open_request(diagram_a.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_000,
        )
        .unwrap_err();
    assert!(matches!(err, GuardError::NotAMember { actor_id, .. } if actor_id == stranger_a));

    // 2. Cross-tenant account (even if added to members by accident? never — tenant checked first!)
    let tenant_b_tok = account_token(&validator, tenant_b, owner_b, "tenantB", "j-2", 0, 100_000);
    let err = guard_a
        .open_session(
            &mut room_a,
            session(2),
            &tenant_b_tok,
            open_request(diagram_a.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_000,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GuardError::TenantIsolationViolation {
            principal_tenant,
            room_tenant
        } if principal_tenant == tenant_b && room_tenant == tenant_a
    ));

    // 3. Cross-room guest: invite issued for room B cannot be redeemed or opened against room A!
    let invite_b = invites
        .create(
            InviteConfig {
                tenant_id: tenant_a,
                room_id: room_b_id,
                role: wire::SessionRole::Editor,
                created_by: owner_a,
                expires_at_ms: 50_000,
                max_uses: Some(2),
            },
            1_000,
            &mut entropy,
        )
        .unwrap();
    // Redeeming room B invite against room A fails with RoomMismatch.
    assert!(matches!(
        invites.redeem(&invite_b.raw_token, tenant_a, room_a_id, 1_100),
        Err(InviteError::RoomMismatch { expected, actual })
            if expected == room_b_id && actual == room_a_id
    ));
    // Redeeming room B invite for room B succeeds, but presenting that guest token to room A fails!
    let redeemed_b = invites
        .redeem(&invite_b.raw_token, tenant_a, room_b_id, 1_100)
        .unwrap();
    let guest_b_claims = redeemed_b
        .build_guest_claims(ISSUER, AUDIENCE, "Bob", 1_100, 10_000, &mut entropy)
        .unwrap();
    let guest_b_token = validator.issue(&guest_b_claims);
    let err = guard_a
        .open_session(
            &mut room_a,
            session(3),
            &guest_b_token,
            open_request(diagram_a.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_200,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GuardError::RoomScopeViolation { requested, target }
            if requested == room_b_id && target == room_a_id
    ));

    // 4. Member opening room A with request.diagram_id pointing to room B is also denied.
    let owner_a_tok = account_token(&validator, tenant_a, owner_a, "ownerA", "j-3", 0, 100_000);
    let err = guard_a
        .open_session(
            &mut room_a,
            session(4),
            &owner_a_tok,
            open_request(diagram_b.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_200,
        )
        .unwrap_err();
    assert!(matches!(
        err,
        GuardError::RoomScopeViolation { requested, target }
            if requested == room_b_id && target == room_a_id
    ));
    assert_eq!(room_a.open_session_count(), 0);
}

#[test]
fn expired_revoked_and_exhausted_invites_are_rejected_and_tokens_hashed_at_rest() {
    let mut invites = InMemoryInviteStore::new();
    let mut entropy = DeterministicEntropy::new(42);
    let t1 = tenant(1);
    let room_id = RoomId::new(uid(55));
    let owner = actor(1);

    // 1. Use-limit invite (max_uses = 2) + hash-at-rest verification.
    let issued = invites
        .create(
            InviteConfig {
                tenant_id: t1,
                room_id,
                role: wire::SessionRole::Editor,
                created_by: owner,
                expires_at_ms: 10_000,
                max_uses: Some(2),
            },
            1_000,
            &mut entropy,
        )
        .unwrap();
    // Serialize the entire store at rest: raw_token MUST NOT appear anywhere!
    let serialized_store = serde_json::to_string(&invites).unwrap();
    assert!(
        !serialized_store.contains(&issued.raw_token),
        "raw invite token must NEVER be stored at rest"
    );
    assert_eq!(
        issued.record.token_hash,
        sqlly_diagram_cloud::invite::hash_invite_token(&issued.raw_token)
    );

    // 1st and 2nd redemptions succeed; 3rd fails with UseLimitExhausted.
    let r1 = invites
        .redeem(&issued.raw_token, t1, room_id, 2_000)
        .unwrap();
    assert_eq!(r1.uses, 1);
    let r2 = invites
        .redeem(&issued.raw_token, t1, room_id, 3_000)
        .unwrap();
    assert_eq!(r2.uses, 2);
    assert!(matches!(
        invites.redeem(&issued.raw_token, t1, room_id, 4_000),
        Err(InviteError::UseLimitExhausted { max_uses: 2 })
    ));

    // 2. Expired invite fails at and after expires_at_ms.
    let exp = invites
        .create(
            InviteConfig {
                tenant_id: t1,
                room_id,
                role: wire::SessionRole::Viewer,
                created_by: owner,
                expires_at_ms: 5_000,
                max_uses: None,
            },
            1_000,
            &mut entropy,
        )
        .unwrap();
    assert!(matches!(
        invites.redeem(&exp.raw_token, t1, room_id, 5_000),
        Err(InviteError::Expired {
            expires_at_ms: 5_000,
            now_ms: 5_000
        })
    ));

    // 3. Revoked invite fails with Revoked.
    let rev = invites
        .create(
            InviteConfig {
                tenant_id: t1,
                room_id,
                role: wire::SessionRole::Admin,
                created_by: owner,
                expires_at_ms: 50_000,
                max_uses: None,
            },
            1_000,
            &mut entropy,
        )
        .unwrap();
    invites.revoke(rev.record.id, 2_000).unwrap();
    assert!(!invites.is_active(rev.record.id, 2_000));
    assert!(matches!(
        invites.redeem(&rev.raw_token, t1, room_id, 2_500),
        Err(InviteError::Revoked)
    ));
}

#[test]
fn active_session_revocation_disconnects_guest_and_account_sessions_immediately() {
    let mut validator = HmacTokenValidator::new(ISSUER, AUDIENCE, SIGNING_KEY);
    let mut invites = InMemoryInviteStore::new();
    let mut audit = InMemoryAuditSink::new();
    let mut entropy = DeterministicEntropy::new(99);

    let t1 = tenant(1);
    let owner = actor(1);
    let member = actor(2);
    let (diagram, entity_id, _) = fixture_diagram(30);
    let room_id = RoomId::from(diagram.id);
    let mut room = Room::with_engine(diagram.clone(), RoomConfig::default());
    let mut guard = RoomAccessGuard::new_private(t1, room_id, owner);
    guard.grant_member(member, Role::Editor);

    // Open a guest editor session via invite.
    let issued = invites
        .create(
            InviteConfig {
                tenant_id: t1,
                room_id,
                role: wire::SessionRole::Editor,
                created_by: owner,
                expires_at_ms: 50_000,
                max_uses: None,
            },
            1_000,
            &mut entropy,
        )
        .unwrap();
    let redeemed = invites
        .redeem(&issued.raw_token, t1, room_id, 1_100)
        .unwrap();
    let guest_claims = redeemed
        .build_guest_claims(ISSUER, AUDIENCE, "Temp Guest", 1_100, 20_000, &mut entropy)
        .unwrap();
    let guest_token = validator.issue(&guest_claims);
    guard
        .open_session(
            &mut room,
            session(10),
            &guest_token,
            open_request(diagram.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_200,
        )
        .unwrap();

    // Open an account editor session.
    let member_token = account_token(&validator, t1, member, "Member", "jti-member", 0, 50_000);
    guard
        .open_session(
            &mut room,
            session(20),
            &member_token,
            open_request(diagram.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_200,
        )
        .unwrap();
    assert_eq!(room.open_session_count(), 2);

    // 1. Revoke the guest invite: guest session is IMMEDIATELY disconnected with CloseReason::Revoked.
    let disconnected = guard
        .revoke_invite_and_disconnect(&mut room, issued.record.id, &mut invites, &mut audit, 2_000)
        .unwrap();
    assert_eq!(disconnected, vec![session(10)]);
    assert_eq!(
        room.session_info(session(10)).unwrap().state,
        SessionState::Closed(CloseReason::Revoked)
    );
    assert_eq!(room.open_session_count(), 1);
    // Subsequent command from the revoked guest session is denied.
    let err = guard
        .handle_envelope(
            &mut room,
            session(10),
            &rename_envelope(diagram.id, entity_id, 1, "post_revoke", 0),
            &validator,
            Some(&invites),
            &mut audit,
            2_100,
        )
        .unwrap_err();
    assert!(matches!(err, GuardError::SessionNotAuthorized(_)));

    // 2. Revoke the member's token in validator: next envelope detects revocation and disconnects!
    validator.revoke_token("jti-member");
    let err = guard
        .handle_envelope(
            &mut room,
            session(20),
            &rename_envelope(diagram.id, entity_id, 2, "revoked_member", 0),
            &validator,
            Some(&invites),
            &mut audit,
            2_200,
        )
        .unwrap_err();
    assert!(matches!(err, GuardError::SessionRevoked(sid) if sid == session(20)));
    assert_eq!(
        room.session_info(session(20)).unwrap().state,
        SessionState::Closed(CloseReason::Revoked)
    );
    assert_eq!(room.open_session_count(), 0);
    assert_eq!(room.revision(), 0);
}

#[test]
fn audit_log_records_metadata_only_and_redacts_schema_sql_cursors_and_secrets() {
    let validator = HmacTokenValidator::new(ISSUER, AUDIENCE, SIGNING_KEY);
    let mut invites = InMemoryInviteStore::new();
    let mut audit = InMemoryAuditSink::new();
    let mut entropy = DeterministicEntropy::new(123);

    let t1 = tenant(1);
    let owner = actor(1);
    let (diagram, entity_id, col_id) = fixture_diagram(40);
    let room_id = RoomId::from(diagram.id);
    let mut room = Room::with_engine(diagram.clone(), RoomConfig::default());
    let mut guard = RoomAccessGuard::new_private(t1, room_id, owner);

    let issued = invites
        .create(
            InviteConfig {
                tenant_id: t1,
                room_id,
                role: wire::SessionRole::Editor,
                created_by: owner,
                expires_at_ms: 50_000,
                max_uses: Some(1),
            },
            1_000,
            &mut entropy,
        )
        .unwrap();
    let redeemed = invites
        .redeem(&issued.raw_token, t1, room_id, 1_100)
        .unwrap();
    let guest_claims = redeemed
        .build_guest_claims(
            ISSUER,
            AUDIENCE,
            "PRIVATE_GUEST_NAME",
            1_100,
            20_000,
            &mut entropy,
        )
        .unwrap();
    let guest_token = validator.issue(&guest_claims);
    let guest_principal = guard
        .open_session(
            &mut room,
            session(1),
            &guest_token,
            open_request(diagram.id),
            None,
            &validator,
            Some(&invites),
            &mut audit,
            1_200,
        )
        .unwrap();

    // Submit a command containing sensitive schema/table/comment/SQL values.
    let cmd_id = CommandId::new(uid(0xABCD));
    let batch = engine_api::CommandBatch {
        diagram_id: diagram.id,
        command_id: cmd_id,
        actor: ActorId::NIL,
        base_revision: 0,
        operations: vec![
            engine_api::Operation::RenameEntity {
                id: entity_id,
                name: "EXECUTIVE_BONUS_SECRET_TABLE".into(),
            },
            engine_api::Operation::UpdateColumn {
                entity: entity_id,
                id: col_id,
                patch: engine_api::ColumnPatch {
                    set_fields: vec![engine_api::ColumnField::Comment],
                    comment: Some("SELECT ssn FROM payroll_secret WHERE id = 999".into()),
                    ..engine_api::ColumnPatch::default()
                },
            },
        ],
        preconditions: vec![],
    };
    let cmd_env = wire::ClientEnvelope {
        body: Some(ClientBody::Command(
            engine_api::command_batch_to_wire(&batch).unwrap(),
        )),
    };
    guard
        .handle_envelope(
            &mut room,
            session(1),
            &cmd_env,
            &validator,
            Some(&invites),
            &mut audit,
            1_300,
        )
        .unwrap();

    // Send cursor presence with distinct coordinates: must NEVER appear in audit log.
    let cursor_env = wire::ClientEnvelope {
        body: Some(ClientBody::Presence(wire::Presence {
            sequence: 1,
            cursor: Some(wire::Cursor {
                x: 847_291,
                y: 918_273,
                visible: true,
            }),
            selection: vec![entity_id.as_uuid().as_bytes().to_vec()],
            drag_preview: None,
        })),
    };
    guard
        .handle_envelope(
            &mut room,
            session(1),
            &cursor_env,
            &validator,
            Some(&invites),
            &mut audit,
            1_400,
        )
        .unwrap();

    // Verify metadata IS present.
    assert_eq!(
        audit.events().len(),
        2,
        "only RoomOpened + CommandSubmitted audited, never cursor"
    );
    let cmd_audit = &audit.events()[1];
    assert_eq!(cmd_audit.tenant_id, t1);
    assert_eq!(cmd_audit.room_id, room_id);
    assert_eq!(cmd_audit.actor_id, guest_principal.actor_id());
    assert_eq!(cmd_audit.command_id, Some(cmd_id));
    assert_eq!(cmd_audit.action, AuditAction::CommandSubmitted);
    assert_eq!(cmd_audit.outcome, AuditOutcome::Allowed);
    assert!(cmd_audit.object_ids.contains(&entity_id.as_uuid()));
    assert!(cmd_audit.object_ids.contains(&col_id.as_uuid()));

    // Verify ZERO sensitive strings, SQL, cursor coordinates, display names, or secrets leak!
    let json_dump = serde_json::to_string(audit.events()).unwrap();
    for forbidden in [
        "EXECUTIVE_BONUS_SECRET_TABLE",
        "payroll_salaries",
        "payroll_secret",
        "SELECT ssn",
        "CONFIDENTIAL",
        "PRIVATE_GUEST_NAME",
        "847291",
        "918273",
        issued.raw_token.as_str(),
        guest_token.as_str(),
        "super-secret-cloud-test-hmac-key-2026",
    ] {
        assert!(
            !json_dump.contains(forbidden),
            "audit log leaked forbidden content {forbidden:?}: {json_dump}"
        );
    }
}
