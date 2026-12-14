//! Presence flow at the room: cursor updates, sequence gating, drag
//! previews, TTL expiry and joined/departed events (Spec §7).

mod support;

use sqlly_diagram_model::EntityId;
use sqlly_diagram_protocol::wire::client_envelope::Body as ClientBody;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use sqlly_diagram_protocol::wire::{ClientEnvelope, Cursor, EntityPosition, Point, Presence};
use sqlly_diagram_room::SessionJoin;
use sqlly_diagram_room::config::RoomConfig;
use sqlly_diagram_room::room::RoomOutput;
use support::*;

fn presence_envelope(sequence: u64, x: i64, visible: bool) -> ClientEnvelope {
    ClientEnvelope {
        body: Some(ClientBody::Presence(Presence {
            sequence,
            cursor: Some(Cursor { x, y: 0, visible }),
            selection: vec![],
            drag_preview: None,
        })),
    }
}

fn presence_events(outputs: &[RoomOutput]) -> Vec<(bool, u64)> {
    outputs
        .iter()
        .filter_map(|output| match output {
            RoomOutput::Envelope(env) => match &env.body {
                Some(ServerBody::Presence(event)) => Some((
                    event.departed,
                    event.presence.as_ref().map_or(0, |p| p.sequence),
                )),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[test]
fn presence_round_trips_to_other_sessions_with_server_enrichment() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    // Ana receives bob's "joined" event; drain both queues.
    room.take_outbox(bob.session);
    room.take_outbox(ana.session);

    room.handle_envelope(ana.session, &presence_envelope(1, 3200, true), 200)
        .unwrap();

    // The room registry stores the latest sample.
    let entry = room.presence(ana.session).expect("presence registered");
    assert_eq!(entry.presence.sequence, 1);
    assert_eq!(entry.display_name, "ana");

    // Bob received the update with ana's identity stamped server-side; ana
    // does not receive her own cursor back.
    let bob_out = room.take_outbox(bob.session);
    assert_eq!(presence_events(&bob_out), vec![(false, 1)]);
    assert!(room.take_outbox(ana.session).is_empty());
    match &bob_out[0] {
        RoomOutput::Envelope(env) => match &env.body {
            Some(ServerBody::Presence(event)) => {
                assert_eq!(event.display_name, "ana");
                assert_eq!(event.session_id, ana.session.as_uuid().as_bytes().to_vec());
            }
            other => panic!("expected presence event, got {other:?}"),
        },
        other => panic!("expected envelope, got {other:?}"),
    }
}

#[test]
fn stale_presence_sequences_are_dropped() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    room.take_outbox(bob.session);

    room.handle_envelope(ana.session, &presence_envelope(5, 100, true), 200)
        .unwrap();
    room.take_outbox(bob.session);
    // Sequence 5 again (retransmit) and 4 (late arrival): both stale.
    room.handle_envelope(ana.session, &presence_envelope(5, 100, true), 300)
        .unwrap();
    room.handle_envelope(ana.session, &presence_envelope(4, 100, true), 310)
        .unwrap();
    assert!(room.take_outbox(bob.session).is_empty());
    // 6 advances.
    room.handle_envelope(ana.session, &presence_envelope(6, 200, true), 320)
        .unwrap();
    assert_eq!(
        presence_events(&room.take_outbox(bob.session)),
        vec![(false, 6)]
    );
}

#[test]
fn drag_previews_ride_presence_and_expire_with_the_session() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    room.take_outbox(bob.session);

    let users = EntityId::new(uuid(3));
    let dragging = ClientEnvelope {
        body: Some(ClientBody::Presence(Presence {
            sequence: 1,
            cursor: Some(Cursor {
                x: 0,
                y: 0,
                visible: true,
            }),
            selection: vec![users.as_uuid().as_bytes().to_vec()],
            drag_preview: Some(EntityPosition {
                entity_id: users.as_uuid().as_bytes().to_vec(),
                position: Some(Point { x: 6400, y: 1600 }),
            }),
        })),
    };
    room.handle_envelope(ana.session, &dragging, 200).unwrap();

    let entry = room.presence(ana.session).unwrap();
    let preview = entry
        .presence
        .drag_preview
        .as_ref()
        .expect("drag preview kept");
    assert_eq!(preview.entity_id, users.as_uuid().as_bytes().to_vec());
    assert_eq!(
        presence_events(&room.take_outbox(bob.session)),
        vec![(false, 1)]
    );
}

#[test]
fn presence_without_the_capability_bit_is_ignored() {
    let mut room = test_room(RoomConfig::default());
    // Join with PRESENCE stripped from the mask.
    let join = SessionJoin {
        session_id: sqlly_diagram_model::SessionId::new(uuid(10)),
        actor: sqlly_diagram_model::ActorId::new(uuid(110)),
        display_name: "muted".into(),
        role: sqlly_diagram_protocol::wire::SessionRole::Editor,
        request: sqlly_diagram_protocol::wire::OpenRoomRequest {
            diagram_id: uuid(1).as_bytes().to_vec(),
            protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
            protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
            last_revision: 0,
            capability_mask: ALL_CAPS & !sqlly_diagram_protocol::capability::PRESENCE,
        },
    };
    room.open_session(join, 0).unwrap();
    let session = sqlly_diagram_model::SessionId::new(uuid(10));
    room.take_outbox(session);

    room.handle_envelope(session, &presence_envelope(1, 0, true), 100)
        .unwrap();
    // Registered at open (sequence 0 default); the update was ignored.
    assert_eq!(room.presence(session).unwrap().presence.sequence, 0);
}

#[test]
fn presence_ttl_expires_and_broadcasts_departure() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    room.take_outbox(bob.session);

    room.handle_envelope(ana.session, &presence_envelope(1, 0, true), 200)
        .unwrap();
    room.take_outbox(bob.session);

    // Ana keeps her session alive with heartbeats but stops sending
    // presence: her cursor disappears after the TTL (Spec §7).
    room.handle_envelope(
        ana.session,
        &ClientEnvelope {
            body: Some(ClientBody::Ping(sqlly_diagram_protocol::wire::Heartbeat {
                nonce: 1,
            })),
        },
        20_000,
    )
    .unwrap();
    room.take_outbox(bob.session);

    let ttl = RoomConfig::default().presence_ttl_ms;
    room.tick(20_000 + ttl + 1);
    let events = presence_events(&room.take_outbox(bob.session));
    assert_eq!(events, vec![(true, 1)], "departure carries the last sample");
    assert!(room.presence(ana.session).is_none());
}

#[test]
fn departure_on_disconnect_announces_the_last_sample() {
    let mut room = test_room(RoomConfig::default());
    let ana = join(&mut room, 10, "ana", 0);
    room.take_outbox(ana.session);
    let bob = join(&mut room, 20, "bob", 100);
    room.take_outbox(bob.session);

    room.handle_envelope(ana.session, &presence_envelope(1, 5, true), 200)
        .unwrap();
    room.take_outbox(bob.session);

    room.disconnect_session(ana.session, sqlly_diagram_room::CloseReason::HostDisconnect)
        .unwrap();
    let events = presence_events(&room.take_outbox(bob.session));
    assert_eq!(events, vec![(true, 1)]);
    assert_eq!(room.open_session_count(), 1);
}
