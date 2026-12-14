//! Gap handling, resync and explicit retry (Spec §5.1/§6).

mod support;

use sqlly_diagram_client::engine_api as engine;
use sqlly_diagram_client::{ClientError, ClientEvent, SessionState};
use sqlly_diagram_model::{ActorId, CommandId, DiagramId};
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use sqlly_diagram_protocol::wire::{ResyncRequired, ServerEnvelope, SnapshotResponse};
use support::*;

#[test]
fn revision_gaps_buffer_and_drain_in_order() {
    let mut session = open_session();
    let users = users_id();
    let orders = orders_id();

    // Event 2 arrives while the session sits at revision 0: a gap.
    let events =
        session.handle_server_envelope(&commit_rename(301, 2, orders, "purchases", 200), 100);
    assert!(matches!(
        &events[0],
        ClientEvent::ReplayGap { have: 0, saw: 2 }
    ));
    assert_eq!(session.confirmed_revision(), 0);
    assert_eq!(session.pending().len(), 0);

    // Event 1 fills the hole: both events drain in order.
    let events = session.handle_server_envelope(&commit_rename(300, 1, users, "people", 200), 200);
    assert!(matches!(
        &events[0],
        ClientEvent::BatchCommitted { revision: 1, .. }
    ));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ClientEvent::BatchCommitted { revision: 2, .. })),
        "the buffered event drained: {:?}",
        events
    );
    assert_eq!(session.confirmed_revision(), 2);
    assert_eq!(session.confirmed().entities[&orders].name, "purchases");
}

#[test]
fn resume_request_carries_the_confirmed_revision_and_pending_ids() {
    let mut session = open_session();
    let users = users_id();
    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![engine::Operation::RenameEntity {
                id: users,
                name: "people".into(),
            }],
            vec![],
            100,
        )
        .unwrap();
    let _ = session.take_outgoing();

    let resume = session.resume_request();
    match resume.body {
        Some(ClientBody::Resume(resume)) => {
            assert_eq!(resume.last_revision, 0);
            assert_eq!(
                resume.pending_command_ids,
                vec![uuid(300).as_bytes().to_vec()]
            );
        }
        other => panic!("expected resume, got {other:?}"),
    }
}

#[test]
fn resync_demand_suspends_prediction_and_retains_intent() {
    let mut session = open_session();
    let users = users_id();
    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![engine::Operation::RenameEntity {
                id: users,
                name: "people".into(),
            }],
            vec![],
            100,
        )
        .unwrap();
    let _ = session.take_outgoing();
    assert_eq!(session.optimistic().entities[&users].name, "people");

    let events = session.handle_server_envelope(
        &ServerEnvelope {
            body: Some(ServerBody::Resync(ResyncRequired {
                revision: 7,
                reason: "replay log compacted".into(),
            })),
        },
        200,
    );
    assert!(matches!(
        &events[0],
        ClientEvent::ResyncRequired { revision: 7, .. }
    ));
    assert_eq!(session.state(), SessionState::Resyncing);
    // Prediction suspended (overlay == confirmed), intent RETAINED.
    assert_eq!(session.optimistic().entities[&users].name, "users");
    assert_eq!(session.pending().len(), 1);
    assert_eq!(
        session.pending().entries()[0].status,
        sqlly_diagram_client::PendingStatus::NeedsRebase
    );
    // New batches are blocked while resyncing.
    let err = session
        .submit_with_id(CommandId::new(uuid(301)), vec![], vec![], 300)
        .unwrap_err();
    assert!(matches!(err, ClientError::ResyncInProgress));
}

#[test]
fn snapshot_rebases_and_retry_re_activates_the_intent() {
    let mut session = open_session();
    let users = users_id();
    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![engine::Operation::RenameEntity {
                id: users,
                name: "people".into(),
            }],
            vec![],
            100,
        )
        .unwrap();
    let _ = session.take_outgoing();
    let _ = session.handle_server_envelope(
        &ServerEnvelope {
            body: Some(ServerBody::Resync(ResyncRequired {
                revision: 7,
                reason: "test".into(),
            })),
        },
        200,
    );

    // The host applies a snapshot at revision 7 (users already renamed by
    // someone else).
    let mut snapshot_diagram = fixture_diagram();
    snapshot_diagram.entities.get_mut(&users).unwrap().name = "people".into();
    let document = sqlly_diagram_protocol::wire::Document::try_from(&snapshot_diagram).unwrap();
    let bytes = {
        use prost::Message as _;
        document.encode_to_vec()
    };
    let snapshot = SnapshotResponse {
        revision: 7,
        sha256: sqlly_diagram_client::session::sha256(&bytes).to_vec(),
        payload: Some(sqlly_diagram_protocol::wire::snapshot_response::Payload::Document(bytes)),
    };
    let events = session.apply_snapshot(&snapshot).unwrap();
    assert!(matches!(
        &events[0],
        ClientEvent::SnapshotApplied { revision: 7 }
    ));
    assert_eq!(session.state(), SessionState::Open);
    assert_eq!(session.confirmed_revision(), 7);
    assert_eq!(session.pending().len(), 1, "intent retained");
    assert_eq!(
        session.optimistic().entities[&users].name,
        "people",
        "overlay == snapshot"
    );

    // Explicit retry: re-based onto revision 7 and re-queued in-flight.
    let retried = session.retry(CommandId::new(uuid(300))).unwrap();
    assert_eq!(retried, CommandId::new(uuid(300)));
    assert_eq!(
        session.pending().entries()[0].status,
        sqlly_diagram_client::PendingStatus::InFlight
    );
    assert_eq!(session.pending().entries()[0].batch.base_revision, 7);

    // The outgoing queue carries the re-based batch.
    let outgoing = session.take_outgoing();
    match &outgoing[0].body {
        Some(ClientBody::Command(batch)) => {
            assert_eq!(batch.base_revision, 7);
            assert_eq!(batch.command_id, uuid(300).as_bytes().to_vec());
        }
        other => panic!("expected command, got {other:?}"),
    }
}

#[test]
fn snapshot_hash_mismatch_is_rejected() {
    let mut session = open_session();
    let bytes = b"tampered payload".to_vec();
    let snapshot = SnapshotResponse {
        revision: 3,
        sha256: vec![0u8; 32],
        payload: Some(sqlly_diagram_protocol::wire::snapshot_response::Payload::Document(bytes)),
    };
    let err = session.apply_snapshot(&snapshot).unwrap_err();
    assert!(matches!(err, ClientError::InvalidSnapshot(_)));
}

#[test]
fn reconnect_with_pending_intents_sends_resume_then_retries() {
    let mut session = open_session();
    let users = users_id();
    session
        .submit_with_id(
            CommandId::new(uuid(300)),
            vec![engine::Operation::RenameEntity {
                id: users,
                name: "people".into(),
            }],
            vec![],
            100,
        )
        .unwrap();
    let _ = session.take_outgoing();
    session.connection_lost();
    assert_eq!(session.state(), SessionState::Disconnected);
    assert_eq!(session.pending().len(), 1, "intents survive the drop");
    assert_eq!(
        session.optimistic().entities[&users].name,
        "users",
        "prediction suspended"
    );

    // Reconnect: same confirmed revision, the room need not re-snapshot.
    let request = session.connect_request(DiagramId::new(uuid(1)));
    assert_eq!(request.last_revision, 0);
    let events = session.open_room(response_open(0, false)).unwrap();
    assert!(matches!(&events[0], ClientEvent::SessionOpen { .. }));

    // Resume first, then the pending batch again (idempotent retry).
    let outgoing = session.take_outgoing();
    assert_eq!(outgoing.len(), 2);
    assert!(matches!(&outgoing[0].body, Some(ClientBody::Resume(_))));
    assert!(matches!(&outgoing[1].body, Some(ClientBody::Command(_))));
    assert_eq!(session.state(), SessionState::Open);
}

#[test]
fn heartbeat_cadence_follows_the_configured_interval() {
    let mut session = open_session();

    // First heartbeat: immediately due.
    let ping = session.heartbeat_envelope(0).expect("first ping");
    match &ping.body {
        Some(ClientBody::Ping(beat)) => assert_eq!(beat.nonce, 1),
        other => panic!("expected ping, got {other:?}"),
    }

    // Inside the interval: nothing.
    assert!(session.heartbeat_envelope(14_999).is_none());
    let _ = session.take_outgoing();

    // Past the interval: due again, nonce advanced.
    let ping = session.heartbeat_envelope(15_000).expect("second ping");
    match &ping.body {
        Some(ClientBody::Ping(beat)) => assert_eq!(beat.nonce, 2),
        other => panic!("expected ping, got {other:?}"),
    }

    // A pong marks liveness.
    let events = session.handle_server_envelope(
        &ServerEnvelope {
            body: Some(ServerBody::Pong(sqlly_diagram_protocol::wire::Heartbeat {
                nonce: 2,
            })),
        },
        15_100,
    );
    assert!(matches!(
        &events[0],
        ClientEvent::HeartbeatPong { nonce: 2 }
    ));

    // Disconnected sessions do not heartbeat.
    session.connection_lost();
    assert!(session.heartbeat_envelope(45_000).is_none());
    let _ = ActorId::new(uuid(0));
}

#[test]
fn gap_buffer_sorts_deduplicates_and_drains_out_of_order_commits() {
    let mut session = open_session();
    let users = users_id();
    let orders = orders_id();

    // Compute exact post-commit hashes for revisions 1, 2, 3.
    let mut d = fixture_diagram();
    let op1 = vec![engine::Operation::RenameEntity {
        id: users,
        name: "people".into(),
    }];
    engine::apply_operations(&mut d, &op1).unwrap();
    let hash1 = sqlly_diagram_model::canonical_hash(&d);

    let op2 = vec![engine::Operation::RenameEntity {
        id: orders,
        name: "purchases".into(),
    }];
    engine::apply_operations(&mut d, &op2).unwrap();
    let hash2 = sqlly_diagram_model::canonical_hash(&d);

    let op3 = vec![engine::Operation::RenameEntity {
        id: users,
        name: "accounts".into(),
    }];
    engine::apply_operations(&mut d, &op3).unwrap();
    let hash3 = sqlly_diagram_model::canonical_hash(&d);

    let make_commit = |cmd: u128, rev: u64, ops: Vec<engine::Operation>, hash: [u8; 32]| {
        let event = engine::CommittedEvent {
            revision: rev,
            command_id: CommandId::new(uuid(cmd)),
            actor: ActorId::new(uuid(200)),
            operations: ops,
            state_hash: hash,
        };
        ServerEnvelope {
            body: Some(ServerBody::Commit(
                engine::committed_batch_to_wire(&event).unwrap(),
            )),
        }
    };

    // Rev 3 arrives first (while confirmed is 0), then a duplicate rev 3, then rev 2.
    let ev = session.handle_server_envelope(&make_commit(403, 3, op3.clone(), hash3), 100);
    assert!(matches!(&ev[0], ClientEvent::ReplayGap { have: 0, saw: 3 }));
    let dup = session.handle_server_envelope(&make_commit(403, 3, op3, hash3), 105);
    assert!(
        dup.is_empty(),
        "duplicate buffered revision must be ignored"
    );
    let ev = session.handle_server_envelope(&make_commit(402, 2, op2, hash2), 110);
    assert!(matches!(&ev[0], ClientEvent::ReplayGap { have: 0, saw: 2 }));
    assert_eq!(session.confirmed_revision(), 0);

    // Rev 1 fills the hole → 1, 2, 3 all drain in strict revision order!
    let drained = session.handle_server_envelope(&make_commit(401, 1, op1, hash1), 120);
    let revs: Vec<u64> = drained
        .iter()
        .filter_map(|e| match e {
            ClientEvent::BatchCommitted { revision, .. } => Some(*revision),
            _ => None,
        })
        .collect();
    assert_eq!(revs, vec![1, 2, 3]);
    assert_eq!(session.confirmed_revision(), 3);
    assert_eq!(session.confirmed().entities[&users].name, "accounts");
    assert_eq!(session.confirmed().entities[&orders].name, "purchases");
}

#[test]
fn corrupt_state_hash_inside_gap_drain_demands_resync() {
    let mut session = open_session();
    let users = users_id();
    let orders = orders_id();

    let mut d = fixture_diagram();
    let op1 = vec![engine::Operation::RenameEntity {
        id: users,
        name: "people".into(),
    }];
    engine::apply_operations(&mut d, &op1).unwrap();
    let hash1 = sqlly_diagram_model::canonical_hash(&d);

    let op2 = vec![engine::Operation::RenameEntity {
        id: orders,
        name: "purchases".into(),
    }];

    // Rev 2 arrives with a CORRUPT state hash and is buffered.
    let bad_rev2 = ServerEnvelope {
        body: Some(ServerBody::Commit(
            engine::committed_batch_to_wire(&engine::CommittedEvent {
                revision: 2,
                command_id: CommandId::new(uuid(412)),
                actor: ActorId::new(uuid(200)),
                operations: op2,
                state_hash: [0xAB; 32],
            })
            .unwrap(),
        )),
    };
    let ev = session.handle_server_envelope(&bad_rev2, 100);
    assert!(matches!(&ev[0], ClientEvent::ReplayGap { have: 0, saw: 2 }));

    // Rev 1 arrives with a valid hash: rev 1 installs, then rev 2 fails hash check during drain!
    let good_rev1 = ServerEnvelope {
        body: Some(ServerBody::Commit(
            engine::committed_batch_to_wire(&engine::CommittedEvent {
                revision: 1,
                command_id: CommandId::new(uuid(411)),
                actor: ActorId::new(uuid(200)),
                operations: op1,
                state_hash: hash1,
            })
            .unwrap(),
        )),
    };
    let events = session.handle_server_envelope(&good_rev1, 200);
    assert!(matches!(
        &events[0],
        ClientEvent::BatchCommitted { revision: 1, .. }
    ));
    assert!(matches!(
        &events[1],
        ClientEvent::ResyncRequired { revision: 2, reason } if reason.contains("hash mismatch")
    ));
    assert_eq!(session.state(), SessionState::Resyncing);
    assert_eq!(
        session.confirmed_revision(),
        1,
        "corrupt buffered revision must NOT be installed"
    );
    assert_eq!(session.confirmed().entities[&orders].name, "orders");
}

#[test]
fn chunked_snapshot_reassembles_and_applies_to_session() {
    let mut session = open_session();
    let users = users_id();

    let mut updated = fixture_diagram();
    updated.entities.get_mut(&users).unwrap().name = "chunked_users".into();
    let single = snapshot_response(&updated, 9);
    let pages = sqlly_diagram_client::chunk_snapshot(&single, 64, 2).unwrap();
    assert!(pages.len() >= 2);

    let mut assembler = sqlly_diagram_client::SnapshotAssembler::new();
    let mut assembled = None;
    for page in &pages {
        if let sqlly_diagram_client::SnapshotAssemblyStatus::Complete(full) =
            assembler.push_response(page).unwrap()
        {
            assembled = Some(full);
        }
    }
    let full = assembled.expect("chunked snapshot completes");
    let events = session.apply_snapshot(&full).unwrap();
    assert!(matches!(
        &events[0],
        ClientEvent::SnapshotApplied { revision: 9 }
    ));
    assert_eq!(session.confirmed_revision(), 9);
    assert_eq!(session.confirmed().entities[&users].name, "chunked_users");
}
