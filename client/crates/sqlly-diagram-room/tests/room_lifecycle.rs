//! Session lifecycle + authoritative ordering: open handshake, submit → ACK
//! → broadcast, dedupe idempotency, replay, role enforcement, protocol
//! rejections.

mod support;

use sqlly_diagram_model::EntityId;
use sqlly_diagram_protocol::limits;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::{ClientEnvelope, Heartbeat, OpenRoomRequest};
use sqlly_diagram_room::config::RoomConfig;
use sqlly_diagram_room::engine_api as engine;
use sqlly_diagram_room::room::RoomOutput;
use sqlly_diagram_room::session::SessionState;
use sqlly_diagram_room::{CloseReason, RoomError, SessionJoin};
use support::*;

fn all_caps_request(last_revision: u64) -> OpenRoomRequest {
    OpenRoomRequest {
        diagram_id: uuid(1).as_bytes().to_vec(),
        protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
        protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
        last_revision,
        capability_mask: ALL_CAPS,
    }
}

#[test]
fn open_handshake_negotiates_and_delivers_snapshot() {
    let mut room = test_room(RoomConfig::default());
    let actor = join(&mut room, 10, "ana", 0);

    // Cold open: snapshot required, revision 0.
    let outputs = room.take_outbox(actor.session);
    assert!(matches!(outputs[0], RoomOutput::OpenRoom(_)));
    match &outputs[1] {
        RoomOutput::Snapshot(snapshot) => {
            assert_eq!(snapshot.revision, 0);
            assert_eq!(snapshot.sha256.len(), 32);
            assert!(matches!(
                snapshot.payload,
                Some(sqlly_diagram_protocol::wire::snapshot_response::Payload::Document(_))
            ));
        }
        other => panic!("expected snapshot, got {other:?}"),
    }
    // The joined presence event reaches nobody else (solo session).
    assert_eq!(room.open_session_count(), 1);
    let info = room.session_info(actor.session).unwrap();
    assert_eq!(info.role, sqlly_diagram_room::Role::Editor);
    assert_eq!(info.state, SessionState::Active);
    assert_eq!(info.color, sqlly_diagram_room::DEFAULT_PALETTE[0]);
}

#[test]
fn submit_ack_broadcast_and_revision_flow() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    room.take_outbox(bob.session);

    let users = EntityId::new(uuid(3));
    submit_engine_batch(
        &mut room,
        ana.session,
        rename_batch(ana.actor, 300, users, "people", 0),
        200,
    );

    // Submitter: ACK then its own commit.
    let ana_out = room.take_outbox(ana.session);
    let bob_out = room.take_outbox(bob.session);
    assert_eq!(
        commit_revisions(&ana_out),
        vec![1],
        "ACK first, then commit"
    );
    assert_eq!(commit_revisions(&bob_out), vec![1]);

    // ACK alone never advances state: the commit is what carries it.
    assert_eq!(room.revision(), 1);
    assert_eq!(room.diagram().entities[&users].name, "people");

    // Bob's commit names ana as the actor (verified principal).
    match &bob_out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(sqlly_diagram_protocol::wire::server_envelope::Body::Commit(commit)) => {
                assert_eq!(commit.actor_id, ana.actor.as_uuid().as_bytes().to_vec());
                assert!(!commit.state_hash.is_empty(), "rooms hash every commit");
            }
            other => panic!("expected commit, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
}

#[test]
fn dedupe_resends_the_cached_result_without_reapplying() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    let users = EntityId::new(uuid(3));
    let batch = rename_batch(ana.actor, 300, users, "people", 0);
    submit_engine_batch(&mut room, ana.session, batch.clone(), 100);
    assert_eq!(room.revision(), 1);
    room.take_outbox(ana.session);

    // Same (actor, command_id) again: cached result, no second revision.
    submit_engine_batch(&mut room, ana.session, batch, 200);
    assert_eq!(room.revision(), 1, "deduped batches never re-apply");
    let out = room.take_outbox(ana.session);
    assert_eq!(commit_revisions(&out).len(), 0);
    match &out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(sqlly_diagram_protocol::wire::server_envelope::Body::Result(result)) => {
                assert_eq!(
                    result.result,
                    Some(sqlly_diagram_protocol::wire::command_result::Result::Accepted(true))
                );
                assert_eq!(result.revision, 1, "the ORIGINAL revision is echoed");
            }
            other => panic!("expected result, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
}

#[test]
fn stale_base_revision_is_rebased_when_preconditions_hold() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    // base_revision 0 while the room is at 0: accepted.
    let users = EntityId::new(uuid(3));
    submit_engine_batch(
        &mut room,
        ana.session,
        rename_batch(ana.actor, 300, users, "people", 0),
        100,
    );
    assert_eq!(room.revision(), 1);
    room.take_outbox(ana.session); // drain the first ACK + commit

    // A batch based on the FUTURE is rejected outright.
    submit_engine_batch(
        &mut room,
        ana.session,
        rename_batch(ana.actor, 301, users, "folks", 5),
        200,
    );
    let out = room.take_outbox(ana.session);
    match &out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(sqlly_diagram_protocol::wire::server_envelope::Body::Result(result)) => {
                let Some(sqlly_diagram_protocol::wire::command_result::Result::Rejected(rejection)) =
                    &result.result
                else {
                    panic!("expected a rejection, got {result:?}");
                };
                assert_eq!(
                    rejection.code,
                    sqlly_diagram_protocol::wire::ErrorCode::RevisionConflict as i32
                );
                assert_eq!(rejection.current_revision, 1);
            }
            other => panic!("expected rejection, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
    assert_eq!(room.revision(), 1, "failed batches never bump the revision");
}

#[test]
fn viewers_cannot_submit() {
    let mut room = test_room(RoomConfig::default());
    let viewer = join_viewer(&mut room, 10, "vlc", 0);
    room.take_outbox(viewer.session);

    let users = EntityId::new(uuid(3));
    let batch = rename_batch(viewer.actor, 300, users, "people", 0);
    let wire_batch = engine::command_batch_to_wire(&batch).unwrap();
    room.handle_envelope(
        viewer.session,
        &ClientEnvelope {
            body: Some(ClientBody::Command(wire_batch)),
        },
        100,
    )
    .unwrap();
    assert_eq!(room.revision(), 0);
    let out = room.take_outbox(viewer.session);
    match &out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(sqlly_diagram_protocol::wire::server_envelope::Body::Result(result)) => {
                let Some(sqlly_diagram_protocol::wire::command_result::Result::Rejected(rejection)) =
                    &result.result
                else {
                    panic!("expected a rejection, got {result:?}");
                };
                assert_eq!(
                    rejection.code,
                    sqlly_diagram_protocol::wire::ErrorCode::Unauthorized as i32
                );
            }
            other => panic!("expected rejection, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
}

#[test]
fn heartbeat_pings_are_ponged_with_the_same_nonce() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    room.handle_envelope(
        ana.session,
        &ClientEnvelope {
            body: Some(ClientBody::Ping(Heartbeat { nonce: 77 })),
        },
        100,
    )
    .unwrap();
    let out = room.take_outbox(ana.session);
    match &out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(sqlly_diagram_protocol::wire::server_envelope::Body::Pong(pong)) => {
                assert_eq!(pong.nonce, 77);
            }
            other => panic!("expected pong, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
}

#[test]
fn bad_major_version_and_unknown_capabilities_are_refused() {
    let mut room = test_room(RoomConfig::default());
    let mut request = all_caps_request(0);
    request.protocol_major += 1;
    let join = SessionJoin {
        session_id: sqlly_diagram_model::SessionId::new(uuid(10)),
        actor: sqlly_diagram_model::ActorId::new(uuid(110)),
        display_name: "ana".into(),
        role: sqlly_diagram_protocol::wire::SessionRole::Editor,
        request,
    };
    assert!(matches!(
        room.open_session(join, 0),
        Err(RoomError::Protocol(
            sqlly_diagram_protocol::error::ProtocolError::MajorVersionMismatch { .. }
        ))
    ));

    let mut request = all_caps_request(0);
    request.capability_mask |= 1 << 40; // unknown capability bit
    let join = SessionJoin {
        session_id: sqlly_diagram_model::SessionId::new(uuid(11)),
        actor: sqlly_diagram_model::ActorId::new(uuid(111)),
        display_name: "bob".into(),
        role: sqlly_diagram_protocol::wire::SessionRole::Editor,
        request,
    };
    assert!(matches!(
        room.open_session(join, 0),
        Err(RoomError::ProtocolMismatch)
    ));
}

#[test]
fn unknown_operations_reject_as_protocol_mismatch() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    // An operation whose oneof did not survive decode: the room must reject
    // it at the envelope-validation boundary — an unknown operation is a
    // protocol violation, never a silent no-op (Spec §6.2).
    let batch = sqlly_diagram_protocol::wire::CommandBatch {
        diagram_id: uuid(1).as_bytes().to_vec(),
        command_id: uuid(300).as_bytes().to_vec(),
        base_revision: 0,
        operations: vec![sqlly_diagram_protocol::wire::Operation { kind: None }],
        preconditions: vec![],
    };
    let err = room
        .handle_envelope(
            ana.session,
            &ClientEnvelope {
                body: Some(ClientBody::Command(batch)),
            },
            100,
        )
        .expect_err("unknown operations must fail explicitly");
    assert!(matches!(
        err,
        RoomError::Protocol(
            sqlly_diagram_protocol::error::ProtocolError::UnknownVariant {
                message: "Operation"
            }
        )
    ));
    assert_eq!(room.revision(), 0);
    assert!(
        room.take_outbox(ana.session).is_empty(),
        "nothing was broadcast"
    );
}

#[test]
fn replay_serves_events_after_the_client_revision() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    let users = EntityId::new(uuid(3));
    let orders = EntityId::new(uuid(4));
    submit_engine_batch(
        &mut room,
        ana.session,
        rename_batch(ana.actor, 300, users, "people", 0),
        100,
    );
    submit_engine_batch(
        &mut room,
        ana.session,
        rename_batch(ana.actor, 301, orders, "purchases", 1),
        200,
    );
    assert_eq!(room.revision(), 2);

    // A fresh session resuming from revision 1 gets exactly event 2.
    let carol = join(&mut room, 30, "carol", 300);
    room.take_outbox(carol.session);
    let resumed = SessionJoin {
        session_id: sqlly_diagram_model::SessionId::new(uuid(31)),
        actor: carol.actor,
        display_name: "carol".into(),
        role: sqlly_diagram_protocol::wire::SessionRole::Editor,
        request: all_caps_request(1),
    };
    room.open_session(resumed, 400).unwrap();
    let out = room.take_outbox(sqlly_diagram_model::SessionId::new(uuid(31)));
    assert!(matches!(out[0], RoomOutput::OpenRoom(ref r) if !r.snapshot_required));
    assert_eq!(commit_revisions(&out), vec![2]);
}

#[test]
fn oversized_presence_is_rejected_before_the_room_sees_it() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    // The envelope validation (16 KiB presence bound) runs before routing.
    let huge = ClientEnvelope {
        body: Some(ClientBody::Presence(
            sqlly_diagram_protocol::wire::Presence {
                sequence: 1,
                selection: vec![vec![0u8; limits::MAX_PRESENCE_BYTES]],
                ..Default::default()
            },
        )),
    };
    let err = room
        .handle_envelope(ana.session, &huge, 100)
        .expect_err("oversize presence must fail");
    assert!(matches!(err, RoomError::Protocol(_)));
}

#[test]
fn heartbeat_timeout_disconnects_silent_sessions_and_broadcasts_departure() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    room.take_outbox(bob.session);

    // Bob stays alive: he pings inside the heartbeat window while ana is
    // silent, then ana times out.
    room.handle_envelope(
        bob.session,
        &ClientEnvelope {
            body: Some(ClientBody::Ping(Heartbeat { nonce: 1 })),
        },
        44_000,
    )
    .unwrap();
    room.take_outbox(bob.session);
    let closed = room.tick(100 + RoomConfig::default().heartbeat_timeout_ms + 1);
    assert_eq!(closed, vec![ana.session]);
    assert_eq!(room.open_session_count(), 1);

    // Bob learns ana departed (Spec §7: cursor disappears on disconnect).
    let out = room.take_outbox(bob.session);
    let departures: Vec<_> = out
        .iter()
        .filter_map(|output| match output {
            RoomOutput::Envelope(env) => match &env.body {
                Some(sqlly_diagram_protocol::wire::server_envelope::Body::Presence(event)) => {
                    Some(event.departed)
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(departures, vec![true]);
    assert!(room.presence(ana.session).is_none());
}

#[test]
fn duplicate_session_ids_are_refused() {
    let mut room = test_room(RoomConfig::default());
    let _ana = join(&mut room, 10, "ana", 0);
    let again = SessionJoin {
        session_id: sqlly_diagram_model::SessionId::new(uuid(10)),
        actor: sqlly_diagram_model::ActorId::new(uuid(999)),
        display_name: "imposter".into(),
        role: sqlly_diagram_protocol::wire::SessionRole::Editor,
        request: all_caps_request(0),
    };
    assert!(matches!(
        room.open_session(again, 100),
        Err(RoomError::SessionExists(_))
    ));
}

#[test]
fn closed_sessions_reject_further_envelopes() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.disconnect_session(ana.session, CloseReason::HostDisconnect)
        .unwrap();
    let err = room
        .handle_envelope(
            ana.session,
            &ClientEnvelope {
                body: Some(ClientBody::Ping(Heartbeat { nonce: 1 })),
            },
            200,
        )
        .expect_err("closed sessions reject traffic");
    assert!(matches!(err, RoomError::SessionClosed { .. }));
}

#[test]
fn admin_role_can_submit_commands() {
    let mut room = test_room(RoomConfig::default());
    let admin_session = sqlly_diagram_model::SessionId::new(uuid(50));
    let admin_actor = sqlly_diagram_model::ActorId::new(uuid(150));
    room.open_session(
        SessionJoin {
            session_id: admin_session,
            actor: admin_actor,
            display_name: "admin".into(),
            role: sqlly_diagram_protocol::wire::SessionRole::Admin,
            request: all_caps_request(0),
        },
        0,
    )
    .unwrap();
    let info = room.session_info(admin_session).unwrap();
    assert_eq!(info.role, sqlly_diagram_room::Role::Admin);
    assert!(info.role.can_submit());
    room.take_outbox(admin_session);

    let users = EntityId::new(uuid(3));
    submit_engine_batch(
        &mut room,
        admin_session,
        rename_batch(admin_actor, 400, users, "accounts", 0),
        100,
    );
    assert_eq!(room.revision(), 1);
    assert_eq!(room.diagram().entities[&users].name, "accounts");
}

#[test]
fn open_session_rejects_mismatched_and_malformed_diagram_ids() {
    let mut room = test_room(RoomConfig::default());
    let mut wrong_request = all_caps_request(0);
    wrong_request.diagram_id = uuid(999).as_bytes().to_vec();
    let err = room
        .open_session(
            SessionJoin {
                session_id: sqlly_diagram_model::SessionId::new(uuid(60)),
                actor: sqlly_diagram_model::ActorId::new(uuid(160)),
                display_name: "wrong".into(),
                role: sqlly_diagram_protocol::wire::SessionRole::Editor,
                request: wrong_request,
            },
            0,
        )
        .expect_err("mismatched diagram_id must be rejected");
    assert!(matches!(
        err,
        RoomError::DiagramMismatch { requested, actual }
            if requested == sqlly_diagram_model::DiagramId::new(uuid(999))
                && actual == sqlly_diagram_model::DiagramId::new(uuid(1))
    ));
    assert_eq!(room.open_session_count(), 0);

    let mut short_request = all_caps_request(0);
    short_request.diagram_id = vec![1, 2, 3];
    let err = room
        .open_session(
            SessionJoin {
                session_id: sqlly_diagram_model::SessionId::new(uuid(61)),
                actor: sqlly_diagram_model::ActorId::new(uuid(161)),
                display_name: "malformed".into(),
                role: sqlly_diagram_protocol::wire::SessionRole::Editor,
                request: short_request,
            },
            0,
        )
        .expect_err("malformed diagram_id must be rejected");
    assert!(matches!(
        err,
        RoomError::Protocol(sqlly_diagram_protocol::error::ProtocolError::InvalidUuid {
            field: "diagram_id",
            len: 3
        })
    ));
}

#[test]
fn open_session_disambiguates_identical_display_names() {
    let mut room = test_room(RoomConfig::default());
    let alex1 = join(&mut room, 70, "Alex", 0);
    let alex2 = join(&mut room, 71, "Alex", 10);
    let alex3 = join(&mut room, 72, "Alex", 20);

    assert_eq!(
        room.session_info(alex1.session).unwrap().display_name,
        "Alex"
    );
    assert_eq!(
        room.session_info(alex2.session).unwrap().display_name,
        "Alex (2)"
    );
    assert_eq!(
        room.session_info(alex3.session).unwrap().display_name,
        "Alex (3)"
    );
    assert_eq!(
        room.presence(alex2.session).unwrap().display_name,
        "Alex (2)"
    );

    // Disconnecting Alex (2) frees that suffix for a later Alex.
    room.disconnect_session(alex2.session, CloseReason::HostDisconnect)
        .unwrap();
    let alex4 = join(&mut room, 73, "Alex", 30);
    assert_eq!(
        room.session_info(alex4.session).unwrap().display_name,
        "Alex (2)"
    );
}

#[test]
fn stale_same_field_edit_rejects_with_current_value_and_distinct_field_rebases() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    let bob = join(&mut room, 20, "bob", 0);
    room.take_outbox(ana.session);
    room.take_outbox(bob.session);

    let users = EntityId::new(uuid(3));
    let orders = EntityId::new(uuid(4));

    // Ana renames users with precondition (users, NAME, 0) at base_revision 0.
    let mut ana_batch = rename_batch(ana.actor, 500, users, "customers", 0);
    ana_batch.preconditions.push(engine::Precondition {
        object_id: engine::ObjectId::from(users.as_uuid()),
        field: engine::fields::NAME,
        expected_version: 0,
    });
    submit_engine_batch(&mut room, ana.session, ana_batch, 100);
    assert_eq!(room.revision(), 1);
    assert_eq!(
        room.version_of(
            engine::ObjectId::from(users.as_uuid()),
            engine::fields::NAME
        ),
        1
    );
    room.take_outbox(ana.session);
    room.take_outbox(bob.session);

    // Bob submits a stale same-field edit on users at base_revision 0 expecting version 0:
    // rejected with PreconditionFailed AND current_value == Some("customers").
    let mut bob_conflict = rename_batch(bob.actor, 501, users, "members", 0);
    bob_conflict.preconditions.push(engine::Precondition {
        object_id: engine::ObjectId::from(users.as_uuid()),
        field: engine::fields::NAME,
        expected_version: 0,
    });
    submit_engine_batch(&mut room, bob.session, bob_conflict, 200);
    assert_eq!(room.revision(), 1, "conflicting batch must not commit");
    let bob_out = room.take_outbox(bob.session);
    match &bob_out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(sqlly_diagram_protocol::wire::server_envelope::Body::Result(result)) => {
                let Some(sqlly_diagram_protocol::wire::command_result::Result::Rejected(rejection)) =
                    &result.result
                else {
                    panic!("expected rejection, got {result:?}");
                };
                assert_eq!(
                    rejection.code,
                    sqlly_diagram_protocol::wire::ErrorCode::PreconditionFailed as i32
                );
                assert_eq!(rejection.current_value.as_deref(), Some("customers"));
                assert_eq!(rejection.current_revision, 1);
            }
            other => panic!("expected rejection result, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }

    // Bob submits a non-conflicting edit on orders at stale base_revision 0 with
    // precondition (orders, NAME, 0): rebases automatically onto revision 1!
    let mut bob_rebase = rename_batch(bob.actor, 502, orders, "invoices", 0);
    bob_rebase.preconditions.push(engine::Precondition {
        object_id: engine::ObjectId::from(orders.as_uuid()),
        field: engine::fields::NAME,
        expected_version: 0,
    });
    submit_engine_batch(&mut room, bob.session, bob_rebase, 300);
    assert_eq!(
        room.revision(),
        2,
        "non-conflicting stale batch must rebase"
    );
    assert_eq!(room.diagram().entities[&users].name, "customers");
    assert_eq!(room.diagram().entities[&orders].name, "invoices");
}

#[test]
fn delete_tombstone_rejects_stale_edit_and_prevents_resurrection() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    let bob = join(&mut room, 20, "bob", 0);
    room.take_outbox(ana.session);
    room.take_outbox(bob.session);

    let orders = EntityId::new(uuid(4));
    let deleted_orders_snapshot = room.diagram().entities[&orders].clone();

    // Ana deletes orders (cascading its FK).
    let delete_batch = engine::CommandBatch {
        diagram_id: sqlly_diagram_model::DiagramId::new(uuid(1)),
        command_id: sqlly_diagram_model::CommandId::new(uuid(600)),
        actor: ana.actor,
        base_revision: 0,
        operations: vec![engine::Operation::DeleteEntity {
            id: orders,
            cascade: true,
        }],
        preconditions: vec![],
    };
    submit_engine_batch(&mut room, ana.session, delete_batch, 100);
    assert_eq!(room.revision(), 1);
    assert!(
        room.field_versions()
            .is_deleted(engine::ObjectId::from(orders.as_uuid()))
    );
    room.take_outbox(ana.session);
    room.take_outbox(bob.session);

    // Bob had an in-flight stale rename targeting orders with precondition (orders, NAME, 0).
    let mut stale_edit = rename_batch(bob.actor, 601, orders, "orders_v2", 0);
    stale_edit.preconditions.push(engine::Precondition {
        object_id: engine::ObjectId::from(orders.as_uuid()),
        field: engine::fields::NAME,
        expected_version: 0,
    });
    submit_engine_batch(&mut room, bob.session, stale_edit, 200);
    assert_eq!(room.revision(), 1);
    let bob_out = room.take_outbox(bob.session);
    match &bob_out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(sqlly_diagram_protocol::wire::server_envelope::Body::Result(result)) => {
                let Some(sqlly_diagram_protocol::wire::command_result::Result::Rejected(rejection)) =
                    &result.result
                else {
                    panic!("expected rejection, got {result:?}");
                };
                assert_eq!(
                    rejection.code,
                    sqlly_diagram_protocol::wire::ErrorCode::PreconditionFailed as i32
                );
                assert_eq!(rejection.current_value, None);
            }
            other => panic!("expected rejection, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }

    // A stale-base CreateEntity with the tombstoned ID cannot silently resurrect it!
    let resurrect_batch = engine::CommandBatch {
        diagram_id: sqlly_diagram_model::DiagramId::new(uuid(1)),
        command_id: sqlly_diagram_model::CommandId::new(uuid(602)),
        actor: bob.actor,
        base_revision: 0,
        operations: vec![engine::Operation::CreateEntity(deleted_orders_snapshot)],
        preconditions: vec![],
    };
    submit_engine_batch(&mut room, bob.session, resurrect_batch, 300);
    assert_eq!(
        room.revision(),
        1,
        "stale-base create must not resurrect deleted entity"
    );
    assert!(!room.diagram().entities.contains_key(&orders));
}

#[test]
fn failed_commit_hook_leaves_room_untouched_and_broadcasts_nothing() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    let bob = join(&mut room, 20, "bob", 0);
    room.take_outbox(ana.session);
    room.take_outbox(bob.session);

    let users = EntityId::new(uuid(3));
    let before_diagram = room.diagram().clone();
    let before_versions = room.field_versions().clone();

    let batch = rename_batch(ana.actor, 700, users, "people", 0);
    let wire_batch = engine::command_batch_to_wire(&batch).unwrap();

    // 1. Failing per-call hook: must abort before install and broadcast nothing.
    let mut saw_prepared_revision = None;
    let err = room
        .submit_with_commit_hook(
            ana.session,
            wire_batch.clone(),
            100,
            &mut |prepared: &sqlly_diagram_room::PreparedCommit<'_>| {
                saw_prepared_revision = Some(prepared.revision);
                Err("disk full".to_owned())
            },
        )
        .expect_err("failed commit hook must surface RoomError::CommitFailed");
    assert!(matches!(err, RoomError::CommitFailed(ref msg) if msg == "disk full"));
    assert_eq!(saw_prepared_revision, Some(1));
    assert_eq!(room.revision(), 0, "revision untouched on commit failure");
    assert_eq!(room.diagram(), &before_diagram, "diagram untouched");
    assert_eq!(
        room.field_versions(),
        &before_versions,
        "versions untouched"
    );
    assert!(
        room.take_outbox(ana.session).is_empty(),
        "no ACK or commit sent to submitter"
    );
    assert!(
        room.take_outbox(bob.session).is_empty(),
        "nothing broadcast to peers"
    );

    // 2. Retrying the SAME command_id after storage recovers succeeds (dedupe was not polluted).
    let mut persisted_revisions = Vec::new();
    room.submit_with_commit_hook(
        ana.session,
        wire_batch,
        200,
        &mut |prepared: &sqlly_diagram_room::PreparedCommit<'_>| {
            persisted_revisions.push(prepared.revision);
            Ok(())
        },
    )
    .expect("retry succeeds once durable storage is healthy");
    assert_eq!(persisted_revisions, vec![1]);
    assert_eq!(room.revision(), 1);
    assert_eq!(room.diagram().entities[&users].name, "people");
    assert_eq!(commit_revisions(&room.take_outbox(ana.session)), vec![1]);
    assert_eq!(commit_revisions(&room.take_outbox(bob.session)), vec![1]);

    // 3. Room-level CommitSink via set_commit_sink behaves identically on failure.
    room.set_commit_sink(Some(Box::new(
        |_: &sqlly_diagram_room::PreparedCommit<'_>| Err("wal write error".to_owned()),
    )));
    let batch2 = rename_batch(ana.actor, 701, users, "folks", 1);
    let wire_batch2 = engine::command_batch_to_wire(&batch2).unwrap();
    let err = room
        .handle_envelope(
            ana.session,
            &ClientEnvelope {
                body: Some(ClientBody::Command(wire_batch2)),
            },
            300,
        )
        .expect_err("room-level sink failure aborts commit");
    assert!(matches!(err, RoomError::CommitFailed(ref msg) if msg == "wal write error"));
    assert_eq!(room.revision(), 1);
    assert_eq!(room.diagram().entities[&users].name, "people");
    assert!(room.take_outbox(ana.session).is_empty());
    assert!(room.take_outbox(bob.session).is_empty());
}

#[test]
fn wave_a_new_operations_and_chunked_snapshots_work_in_room() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    let users = EntityId::new(uuid(3));
    let new_schema = sqlly_diagram_model::SchemaId::new(uuid(90));
    let col_pk = sqlly_diagram_model::ColumnId::new(uuid(5));
    let col_email = sqlly_diagram_model::ColumnId::new(uuid(6));

    let batch = engine::CommandBatch {
        diagram_id: sqlly_diagram_model::DiagramId::new(uuid(1)),
        command_id: sqlly_diagram_model::CommandId::new(uuid(800)),
        actor: ana.actor,
        base_revision: 0,
        operations: vec![
            engine::Operation::SetSchema(engine::SchemaChange::Set(sqlly_diagram_model::Schema {
                id: new_schema,
                source: None,
                name: "analytics".into(),
                comment: Some("BI tables".into()),
                comparison: sqlly_diagram_model::NameComparison::CaseInsensitive,
            })),
            engine::Operation::UpdateEntity {
                id: users,
                patch: engine::EntityPatch {
                    set_fields: vec![engine::EntityField::Comment],
                    comment: Some("core users".into()),
                    ..engine::EntityPatch::default()
                },
            },
            engine::Operation::ReorderColumns {
                entity: users,
                columns: vec![col_email, col_pk],
            },
            engine::Operation::SetExtension(engine::ExtensionChange::Set {
                namespace: "com.sqlly.test".into(),
                key: "tag".into(),
                value: serde_json::json!("v1"),
            }),
        ],
        preconditions: vec![],
    };
    submit_engine_batch(&mut room, ana.session, batch, 100);
    assert_eq!(room.revision(), 1);
    assert!(room.diagram().schemas.contains_key(&new_schema));
    assert_eq!(
        room.diagram().entities[&users].comment.as_deref(),
        Some("core users")
    );
    assert_eq!(
        room.diagram().entities[&users].columns,
        vec![col_email, col_pk]
    );

    // Chunked snapshot pages cover the full document.
    let pages = room.snapshot_pages(64, 2);
    assert!(
        pages.len() >= 2,
        "expected multiple pages for 64-byte chunks"
    );
    for (idx, resp) in pages.iter().enumerate() {
        let Some(sqlly_diagram_protocol::wire::snapshot_response::Payload::Page(page)) =
            &resp.payload
        else {
            panic!("expected snapshot page");
        };
        assert_eq!(page.revision, 1);
        assert_eq!(page.final_page, idx + 1 == pages.len());
        assert_eq!(page.next_page_token.is_none(), page.final_page);
    }
}
