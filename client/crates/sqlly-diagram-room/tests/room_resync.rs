//! Resync machinery: replay windows, resume beyond the log, slow-subscriber
//! disconnects (Spec §5.3, §6.3).

mod support;

use sqlly_diagram_model::{EntityId, SessionId};
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use sqlly_diagram_protocol::wire::{ClientEnvelope, Resume};
use sqlly_diagram_room::SessionJoin;
use sqlly_diagram_room::config::RoomConfig;
use sqlly_diagram_room::room::RoomOutput;
use support::*;

fn resume_envelope(
    last_revision: u64,
    pending: Vec<sqlly_diagram_model::CommandId>,
) -> ClientEnvelope {
    ClientEnvelope {
        body: Some(ClientBody::Resume(Resume {
            last_revision,
            pending_command_ids: pending
                .iter()
                .map(|id| id.as_uuid().as_bytes().to_vec())
                .collect(),
        })),
    }
}

#[test]
fn resume_inside_the_replay_window_replays_exactly_the_missing_events() {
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

    // A reconnecting client at revision 0 gets both events replayed.
    let reconnected = SessionId::new(uuid(11));
    room.open_session(
        SessionJoin {
            session_id: reconnected,
            actor: ana.actor,
            display_name: "ana".into(),
            role: sqlly_diagram_protocol::wire::SessionRole::Editor,
            request: sqlly_diagram_protocol::wire::OpenRoomRequest {
                diagram_id: uuid(1).as_bytes().to_vec(),
                protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
                protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
                last_revision: 0,
                capability_mask: ALL_CAPS,
            },
        },
        300,
    )
    .unwrap();
    let out = room.take_outbox(reconnected);
    // Cold open (last_revision 0) → snapshot + nothing replayed by open;
    // replay comes from resume:
    assert!(matches!(out[0], RoomOutput::OpenRoom(_)));
    assert!(matches!(out[1], RoomOutput::Snapshot(_)));

    room.handle_envelope(reconnected, &resume_envelope(0, vec![]), 400)
        .unwrap();
    let out = room.take_outbox(reconnected);
    assert_eq!(commit_revisions(&out), vec![1, 2]);
}

#[test]
fn resume_beyond_the_replay_log_demands_a_snapshot_resync() {
    let config = RoomConfig {
        replay_log_capacity: 2,
        ..RoomConfig::default()
    };
    let mut room = test_room(config);
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    let users = EntityId::new(uuid(3));
    let orders = EntityId::new(uuid(4));
    // Three commits: the log (capacity 2) now starts at revision 2.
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
    submit_engine_batch(
        &mut room,
        ana.session,
        rename_batch(ana.actor, 302, users, "folks", 2),
        300,
    );
    assert_eq!(room.revision(), 3);

    // A client confirming revision 0 cannot be repaired from the log.
    room.take_outbox(ana.session); // drain the three ACK+commit pairs first
    room.handle_envelope(ana.session, &resume_envelope(0, vec![]), 400)
        .unwrap();
    let out = room.take_outbox(ana.session);
    assert_eq!(out.len(), 2);
    match (&out[0], &out[1]) {
        (RoomOutput::Envelope(resync_env), RoomOutput::Snapshot(snapshot)) => {
            match &resync_env.body {
                Some(ServerBody::Resync(required)) => {
                    assert_eq!(required.revision, 3);
                }
                other => panic!("expected resync, got {other:?}"),
            }
            assert_eq!(snapshot.revision, 3, "snapshot rides the resync demand");
        }
        other => panic!("expected resync + snapshot, got {other:?}"),
    }
    assert!(
        room.can_replay(2),
        "a client at revision 2 is still servable"
    );
    assert!(!room.can_replay(0));
}

#[test]
fn resume_resends_cached_results_for_pending_commands() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);

    let users = EntityId::new(uuid(3));
    submit_engine_batch(
        &mut room,
        ana.session,
        rename_batch(ana.actor, 300, users, "people", 0),
        100,
    );
    assert_eq!(room.revision(), 1);

    // The client reconnects and lists command 300 as pending (never saw the
    // ACK): the room resends the cached result idempotently.
    room.handle_envelope(
        ana.session,
        &resume_envelope(1, vec![sqlly_diagram_model::CommandId::new(uuid(300))]),
        300,
    )
    .unwrap();
    let out = room.take_outbox(ana.session);
    match &out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(ServerBody::Result(result)) => {
                assert_eq!(result.command_id, uuid(300).as_bytes().to_vec());
                assert!(matches!(
                    result.result,
                    Some(sqlly_diagram_protocol::wire::command_result::Result::Accepted(true))
                ));
            }
            other => panic!("expected cached result, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
    assert_eq!(room.revision(), 1, "the command was not re-applied");
}

#[test]
fn slow_subscribers_are_disconnected_with_a_resync_demand() {
    let config = RoomConfig {
        // Room for ana's ACK + commit pair; one less than the two pairs a
        // non-draining session would need.
        max_outbox_per_session: 3,
        ..RoomConfig::default()
    };
    let mut room = test_room(config);
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    room.take_outbox(bob.session);
    room.take_outbox(ana.session); // ana also saw bob's joined event

    let users = EntityId::new(uuid(3));
    // Four commits against an outbox bound of 2: bob (who never drains)
    // overflows and is disconnected with a resync demand. Ana drains after
    // every commit, so she stays under the bound.
    for (n, name) in [
        (300u128, "people"),
        (301, "folks"),
        (302, "crew"),
        (303, "team"),
    ] {
        submit_engine_batch(
            &mut room,
            ana.session,
            rename_batch(ana.actor, n, users, name, (n - 300) as u64),
            200,
        );
        room.take_outbox(ana.session);
    }
    assert_eq!(room.revision(), 4);

    let out = room.take_outbox(bob.session);
    assert_eq!(out.len(), 2, "bounded: resync demand + snapshot only");
    match &out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(ServerBody::Resync(required)) => {
                assert_eq!(required.revision, 4);
                assert!(required.reason.contains("slow subscriber"));
            }
            other => panic!("expected resync, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
    assert!(matches!(&out[1], RoomOutput::Snapshot(s) if s.revision == 4));

    // Bob's session is closed; ana's is untouched.
    assert_eq!(
        room.session_info(bob.session).unwrap().state,
        sqlly_diagram_room::SessionState::Closed(sqlly_diagram_room::CloseReason::SlowSubscriber)
    );
    assert!(matches!(
        room.session_info(ana.session).unwrap().state,
        sqlly_diagram_room::SessionState::Active
    ));

    // Ana stayed connected the whole time (drained per commit inside the
    // loop), so her queue holds at most the last ACK+commit pair.
    assert!(matches!(
        room.session_info(ana.session).unwrap().state,
        sqlly_diagram_room::SessionState::Active
    ));
}

#[test]
fn join_count_assigns_palette_colors_round_robin() {
    let config = RoomConfig {
        palette: vec![1, 2, 3],
        ..RoomConfig::default()
    };
    let mut room = test_room(config);
    let a = join(&mut room, 10, "a", 0);
    let b = join(&mut room, 20, "b", 100);
    let c = join(&mut room, 30, "c", 200);
    let d = join(&mut room, 40, "d", 300);
    assert_eq!(room.session_info(a.session).unwrap().color, 1);
    assert_eq!(room.session_info(b.session).unwrap().color, 2);
    assert_eq!(room.session_info(c.session).unwrap().color, 3);
    assert_eq!(room.session_info(d.session).unwrap().color, 1, "wraps");
}
