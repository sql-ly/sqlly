//! Presence behavior at the client: 20 Hz coalescing, remote table, drag
//! previews, TTL expiry (Spec §7).

mod support;

use sqlly_diagram_client::ClientEvent;
use sqlly_diagram_client::engine_api::EntityPosition;
use sqlly_diagram_client::presence::presence_color;
use sqlly_diagram_model::{LogicalPx, Point, SessionId};
use sqlly_diagram_protocol::limits;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use sqlly_diagram_protocol::wire::{Cursor, Presence, PresenceEvent, ServerEnvelope};
use support::*;

fn point(x: i64) -> Point {
    Point {
        x: LogicalPx(x),
        y: LogicalPx(0),
    }
}

fn presence_event(session: u128, sequence: u64, x: i64, departed: bool) -> ServerEnvelope {
    ServerEnvelope {
        body: Some(ServerBody::Presence(PresenceEvent {
            session_id: uuid(session).as_bytes().to_vec(),
            display_name: "bob".into(),
            presence: Some(Presence {
                sequence,
                cursor: Some(Cursor {
                    x,
                    y: 0,
                    visible: true,
                }),
                selection: vec![],
                drag_preview: None,
            }),
            departed,
        })),
    }
}

#[test]
fn cursor_traffic_coalesces_to_20hz() {
    let mut session = open_session();

    // 10 cursor updates within one 50 ms window → exactly 1 envelope.
    for step in 0..10u64 {
        session.stage_cursor(point(step as i64 * 4000), true);
        session.flush_presence(step * 5);
    }
    let batch = session.take_outgoing();
    assert_eq!(batch.len(), 1, "coalesced to the 20 Hz budget");

    // The window opens: the latest position goes out with sequence 2.
    session.stage_cursor(point(50_000), true);
    assert!(session.flush_presence(50));
    let outgoing = session.take_outgoing();
    assert_eq!(outgoing.len(), 1);
    match &outgoing[0].body {
        Some(sqlly_diagram_protocol::wire::client_envelope::Body::Presence(presence)) => {
            assert_eq!(presence.sequence, 2, "the loop's send was sequence 1");
            assert_eq!(presence.cursor.as_ref().unwrap().x, 50_000);
        }
        other => panic!("expected presence, got {other:?}"),
    }
}

#[test]
fn selection_changes_mirror_the_view_and_publish() {
    let mut session = open_session();
    let users = users_id();

    session.stage_selection(vec![users]);
    assert_eq!(
        session.view().selection,
        vec![users],
        "single source of truth"
    );
    assert!(session.flush_presence(0));
    let outgoing = session.take_outgoing();
    match &outgoing[0].body {
        Some(sqlly_diagram_protocol::wire::client_envelope::Body::Presence(presence)) => {
            assert_eq!(
                presence.selection,
                vec![users.as_uuid().as_bytes().to_vec()]
            );
        }
        other => panic!("expected presence, got {other:?}"),
    }
}

#[test]
fn drag_previews_are_presence_only() {
    let mut session = open_session();
    let users = users_id();

    session.stage_drag_preview(Some(EntityPosition {
        entity: users,
        position: point(999),
    }));
    assert!(session.flush_presence(0));
    let outgoing = session.take_outgoing();
    match &outgoing[0].body {
        Some(sqlly_diagram_protocol::wire::client_envelope::Body::Presence(presence)) => {
            let preview = presence.drag_preview.as_ref().expect("preview present");
            assert_eq!(preview.entity_id, users.as_uuid().as_bytes().to_vec());
        }
        other => panic!("expected presence, got {other:?}"),
    }

    // The document never changed: drag previews are not durable moves.
    assert!(!session.confirmed().entities[&users].column_data.is_empty());
    assert_eq!(session.confirmed_revision(), 0);
    assert_eq!(session.optimistic(), session.confirmed());
}

#[test]
fn remote_presence_tracks_updates_departures_and_ttl() {
    let mut session = open_session();
    let bob = SessionId::new(uuid(200));

    let events = session.handle_server_envelope(&presence_event(200, 1, 42, false), 100);
    assert!(matches!(
        &events[0],
        ClientEvent::PresenceUpdated { session, display_name, .. } if *session == bob && display_name == "bob"
    ));
    let remote = session.remote_presence().get(bob).expect("bob tracked");
    assert_eq!(remote.cursor(), Some(point(42)));
    assert_eq!(remote.color(bob), presence_color(bob));

    // Departure removes the entry.
    let events = session.handle_server_envelope(&presence_event(200, 2, 42, true), 200);
    assert!(matches!(&events[0], ClientEvent::PresenceDeparted { session } if *session == bob));
    assert!(session.remote_presence().get(bob).is_none());

    // TTL expiry: a silent remote disappears on tick.
    let carol = SessionId::new(uuid(300));
    let _events = session.handle_server_envelope(&presence_event(300, 1, 7, false), 1_000);
    let ttl = sqlly_diagram_client::config::REMOTE_PRESENCE_TTL_MS;
    let events = session.tick(1_000 + ttl + 1);
    assert!(matches!(&events[0], ClientEvent::PresenceExpired { session } if *session == carol));
    assert!(session.remote_presence().get(carol).is_none());
}

#[test]
fn oversized_selection_is_rejected_by_the_envelope_validation_on_arrival() {
    let mut session = open_session();

    // A hostile peer stuffing >16 KiB into a presence event: the client
    // flags a protocol violation instead of applying it.
    let envelope = ServerEnvelope {
        body: Some(ServerBody::Presence(PresenceEvent {
            session_id: uuid(200).as_bytes().to_vec(),
            display_name: "evil".into(),
            presence: Some(Presence {
                sequence: 1,
                cursor: None,
                selection: vec![vec![0u8; limits::MAX_PRESENCE_BYTES]],
                drag_preview: None,
            }),
            departed: false,
        })),
    };
    // ServerEnvelope::validate enforces the 16 KiB presence bound (Spec §6.3),
    // so an oversized presence event surfaces as a ProtocolViolation rather than
    // being applied.
    let events = session.handle_server_envelope(&envelope, 100);
    assert!(matches!(
        &events[0],
        ClientEvent::ProtocolViolation(sqlly_diagram_protocol::error::ProtocolError::TooLarge {
            limit,
            ..
        }) if *limit == limits::MAX_PRESENCE_BYTES
    ));
}
