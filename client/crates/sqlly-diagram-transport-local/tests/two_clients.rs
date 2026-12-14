//! THE release-proof scenario (Spec §7): two clients, one room, simulated
//! links — submit→ack→apply, reject→rollback, resync, presence round trip,
//! heartbeat/TTL. Runs twice: Direct and wire RoundTrip mode.

mod support;

use sqlly_diagram_client::{ClientEvent, SessionState};
use sqlly_diagram_model::{LogicalPx, Point};
use sqlly_diagram_room::RoomConfig;
use sqlly_diagram_transport_local::{LocalRoomHarness, WireMode};
use support::*;

#[test]
fn two_clients_submit_ack_apply_and_converge() {
    for mode in [WireMode::Direct, WireMode::RoundTrip] {
        let mut harness = two_clients(mode);
        let ana = 0;
        let bob = 1;

        assert!(harness.client_is_open(ana));
        assert!(harness.client_is_open(bob));
        assert_eq!(harness.room_revision(), 0);

        // Ana renames users. The optimistic overlay shows it immediately.
        let command = harness
            .submit(ana, vec![rename_op(users_id(), "people")], vec![])
            .expect("submit queues");
        assert_eq!(
            harness.client(ana).optimistic().entities[&users_id()].name,
            "people",
            "prediction is visible before the round trip in mode {mode:?}"
        );
        assert_eq!(
            harness.client(ana).confirmed().entities[&users_id()].name,
            "users"
        );

        // Pump the link: room ACKs, commits; both clients converge.
        harness.run_until_idle(500);

        assert_eq!(harness.room_revision(), 1);
        for client in [ana, bob] {
            let confirmed = &harness.client(client).confirmed().entities[&users_id()].name;
            assert_eq!(
                confirmed, "people",
                "client {client} converged in mode {mode:?}"
            );
            assert_eq!(harness.client(client).confirmed_revision(), 1);
            assert!(harness.client(client).pending().is_empty());
            assert_eq!(
                harness.client(client).optimistic().entities[&users_id()].name,
                "people"
            );
        }

        // Ana saw ACK + own commit; bob saw the commit only.
        assert!(
            harness
                .events(ana)
                .iter()
                .any(|event| matches!(event, ClientEvent::BatchAccepted { .. }))
        );
        assert_eq!(commits(&harness, ana), vec![(command.as_uuid(), 1, true)]);
        assert_eq!(commits(&harness, bob), vec![(command.as_uuid(), 1, false)]);

        // Bob's rename in turn converges for ana (server order).
        harness.clear_events(ana);
        harness.clear_events(bob);
        harness
            .submit(bob, vec![rename_op(users_id(), "folks")], vec![])
            .expect("bob submits");
        harness.run_until_idle(500);
        assert_eq!(harness.room_revision(), 2);
        for client in [ana, bob] {
            assert_eq!(
                harness.client(client).confirmed().entities[&users_id()].name,
                "folks"
            );
        }
        assert!(harness.events(ana).iter().any(|event| matches!(
            event,
            ClientEvent::BatchCommitted {
                own: false,
                revision: 2,
                ..
            }
        )));
    }
}

#[test]
fn rejection_rolls_the_client_back() {
    // Lenient client pre-check: the duplicate-name rename survives it, so
    // the rejection happens at the ROOM and flows back as a BatchRejected
    // (the local-rejection path is covered by the client unit tests).
    let mut harness = LocalRoomHarness::with_lenient_clients(
        fixture_diagram(),
        RoomConfig::default(),
        7,
        WireMode::RoundTrip,
    );
    let ana = harness.add_client("ana");
    let _bob = harness.add_client("bob");
    harness.run_until_idle(1_000);
    harness.clear_events(ana);
    let command = harness
        .submit(ana, vec![rename_op(users_id(), "orders")], vec![])
        .expect("locally valid, server-rejected");
    assert_eq!(
        harness.client(ana).optimistic().entities[&users_id()].name,
        "orders",
        "prediction was optimistic"
    );
    harness.run_until_idle(500);

    assert_eq!(
        harness.room_revision(),
        0,
        "rejections never bump the revision"
    );
    assert!(harness.client(ana).pending().is_empty());
    assert_eq!(
        harness.client(ana).optimistic().entities[&users_id()].name,
        "users",
        "overlay rolled back to confirmed"
    );
    assert!(
        harness.events(ana).iter().any(|event| matches!(
            event,
            ClientEvent::BatchRejected { command_id, .. } if command_id.as_uuid() == command.as_uuid()
        )),
        "a BatchRejected for the right command must appear: {:?}",
        harness.events(ana)
    );
    assert!(
        harness.errors(ana).is_empty(),
        "server rejections are events, not errors"
    );
}

#[test]
fn concurrent_edits_of_different_fields_rebase() {
    let mut harness = two_clients(WireMode::RoundTrip);
    let ana = 0;
    let bob = 1;

    // Both edit the SAME entities with different fields, based on revision
    // 0. Server order arbitrates; both accepted (Spec §5.1: "different
    // entities/fields — rebase automatically").
    harness
        .submit(ana, vec![move_op(vec![(users_id(), 100, 200)])], vec![])
        .unwrap();
    harness
        .submit(bob, vec![rename_op(orders_id(), "purchases")], vec![])
        .unwrap();
    harness.run_until_idle(1_000);

    assert_eq!(
        harness.room_revision(),
        2,
        "different fields never conflict"
    );
    for client in [ana, bob] {
        let confirmed = harness.client(client).confirmed();
        assert_eq!(
            confirmed.layout.positions[&users_id()],
            Point {
                x: LogicalPx(100),
                y: LogicalPx(200)
            }
        );
        assert_eq!(confirmed.entities[&orders_id()].name, "purchases");
        assert!(harness.client(client).pending().is_empty());
        assert_eq!(harness.client(client).confirmed_revision(), 2);
    }
    assert!(harness.errors(ana).is_empty() && harness.errors(bob).is_empty());
}

#[test]
fn dropped_commit_causes_a_gap_then_replay_heals_it() {
    let mut harness = two_clients(WireMode::RoundTrip);
    let ana = 0;
    let bob = 1;

    // Bob's link eats EVERYTHING from here (drop rate 1.0).
    harness.set_link(bob, link(5, 1.0, false));

    // Ana commits two revisions; bob's copies vanish on the link.
    harness
        .submit(ana, vec![rename_op(users_id(), "people")], vec![])
        .unwrap();
    harness.run_until_idle(500);
    harness
        .submit(ana, vec![rename_op(orders_id(), "purchases")], vec![])
        .unwrap();
    harness.run_until_idle(500);
    assert_eq!(harness.room_revision(), 2);
    assert_eq!(
        harness.client(bob).confirmed_revision(),
        0,
        "bob got nothing"
    );

    // Bob's link recovers; the next commit arrives with a hole behind it.
    harness.set_link(bob, link(5, 0.0, false));
    harness.clear_events(bob);
    harness
        .submit(ana, vec![rename_op(users_id(), "folks")], vec![])
        .unwrap();
    harness.run_until_idle(500);

    assert!(
        harness
            .events(bob)
            .iter()
            .any(|event| matches!(event, ClientEvent::ReplayGap { have: 0, saw: 3 }))
    );
    assert_eq!(
        harness.client(bob).confirmed_revision(),
        0,
        "the gap did not lie"
    );

    // Bob requests replay; the room covers revisions 1..3.
    harness.request_replay(bob);
    harness.run_until_idle(500);

    assert_eq!(
        harness.client(bob).confirmed_revision(),
        3,
        "replay healed the gap"
    );
    let confirmed = harness.client(bob).confirmed();
    assert_eq!(confirmed.entities[&users_id()].name, "folks");
    assert_eq!(confirmed.entities[&orders_id()].name, "purchases");
}

#[test]
fn slow_subscriber_gets_resync_and_snapshot_heals() {
    let mut harness = LocalRoomHarness::with_test_reducers(
        fixture_diagram(),
        RoomConfig {
            // Two queued outputs overflow the bound: the room cuts the slow
            // subscriber loose with a resync demand (Spec §5.3).
            max_outbox_per_session: 2,
            ..RoomConfig::default()
        },
        7,
        WireMode::RoundTrip,
    );
    let ana = harness.add_client("ana");
    harness.run_until_idle(1_000);
    harness.clear_events(ana);

    // Ana's link stalls (10 s latency): nothing she is sent gets delivered,
    // so the room-side outbox accumulates while she keeps submitting.
    harness.set_link(ana, link(10_000, 0.0, false));

    // First batch: the room queues ACK+commit — at the bound.
    harness
        .submit(ana, vec![rename_op(users_id(), "people")], vec![])
        .unwrap();
    // Second batch: the broadcast overflows ana's queue → she is
    // disconnected with a resync demand + snapshot.
    harness
        .submit(ana, vec![rename_op(orders_id(), "purchases")], vec![])
        .unwrap();

    // Ana's own submissions also queue (ACK+commit pairs) — the third push
    // overflowed the bound and closed her session. The budget must cover
    // the stalled link's 10 s latency.
    harness.run_until_idle(25_000);
    assert_eq!(harness.room_revision(), 2);

    // The resync demand + snapshot rode the link: ana's session re-based
    // onto the room's head (the room-side refusal of further traffic from
    // the closed session is covered by the room unit tests).
    assert_eq!(harness.client(ana).confirmed_revision(), 2);
    assert_eq!(
        harness.client(ana).confirmed().entities[&users_id()].name,
        "people",
        "snapshot carried the committed state"
    );
    assert!(
        harness.client_is_open(ana),
        "the snapshot reopened the session"
    );
}

#[test]
fn presence_round_trips_between_clients_with_drag_previews() {
    let mut harness = two_clients(WireMode::RoundTrip);
    let ana = 0;
    let bob = 1;
    harness.clear_events(bob);
    harness.clear_events(ana);

    // Ana moves her cursor.
    harness.send_cursor(ana, 3200, 1600, true);
    harness.run_until_idle(500);

    // Bob saw ana's cursor; ana saw nothing of her own.
    let updates = presence_updates(&harness, bob);
    assert_eq!(updates.len(), 1, "one presence event for bob: {updates:?}");
    let (session, display_name, presence) = &updates[0];
    assert_eq!(display_name, "ana");
    assert_eq!(presence.sequence, 1);
    assert_eq!(presence.cursor.as_ref().unwrap().x, 3200);
    assert!(presence_updates(&harness, ana).is_empty(), "no self-echo");
    let _ = session;

    // 20 Hz cap: 10 updates inside 40 ms coalesce to at most 2 envelopes.
    harness.clear_events(bob);
    for step in 0..10u64 {
        harness.send_cursor(ana, step as i64 * 4000, 0, true);
        harness.advance_time(4); // total 36 ms < 50 ms window
    }
    let updates = presence_updates(&harness, bob);
    assert!(
        updates.len() <= 2,
        "coalesced under the 20 Hz budget: {updates:?}"
    );

    // Drag preview rides presence; the document is untouched.
    harness.clear_events(bob);
    harness.send_drag_preview(
        ana,
        Some(sqlly_diagram_client::engine_api::EntityPosition {
            entity: users_id(),
            position: Point {
                x: LogicalPx(9999),
                y: LogicalPx(0),
            },
        }),
    );
    harness.run_until_idle(500);
    let updates = presence_updates(&harness, bob);
    assert!(
        updates
            .iter()
            .any(|(_, _, presence)| presence.drag_preview.is_some())
    );
    assert_eq!(
        harness.client(bob).confirmed().layout.positions[&users_id()],
        Point {
            x: LogicalPx(0),
            y: LogicalPx(0)
        },
        "previews never touch the document"
    );
}

#[test]
fn heartbeat_ttl_sweeps_silent_sessions_and_departures_fan_out() {
    let mut harness = two_clients(WireMode::RoundTrip);
    let ana = 0;
    let bob = 1;
    harness.clear_events(bob);

    // Ana's transport dies silently: her link stalls for the whole window
    // (her client keeps pinging, but nothing crosses), while bob keeps
    // heartbeating. The room times ANA out at 45 s of silence.
    harness.set_link(ana, link(60_000, 0.0, false));
    for _ in 0..3 {
        harness.advance_time(15_000);
        harness.run_until_idle(500);
    }
    harness.advance_time(1_000);
    harness.run_until_idle(500);

    // Bob learned ana departed; ana's session is gone room-side.
    assert!(
        harness
            .events(bob)
            .iter()
            .any(|event| matches!(event, ClientEvent::PresenceDeparted { .. }))
    );
    assert_eq!(harness.room().open_session_count(), 1);

    // Ana's client noticed nothing yet (her transport is dead) — a
    // reconnect fixes it with a fresh session.
    assert_eq!(harness.client(ana).state(), SessionState::Open);
    harness.set_link(ana, link(5, 0.0, false));
    harness.reconnect(ana);
    harness.run_until_idle(1_000);
    assert!(harness.client_is_open(ana));
    assert_eq!(harness.room().open_session_count(), 2);
    let _ = bob;
}

#[test]
fn reconnect_resumes_from_the_confirmed_revision_without_a_snapshot() {
    let mut harness = two_clients(WireMode::RoundTrip);
    let ana = 0;

    // Ana accumulates two confirmed revisions then drops.
    harness
        .submit(ana, vec![rename_op(users_id(), "people")], vec![])
        .unwrap();
    harness.run_until_idle(500);
    harness
        .submit(ana, vec![rename_op(orders_id(), "purchases")], vec![])
        .unwrap();
    harness.run_until_idle(500);
    assert_eq!(harness.client(ana).confirmed_revision(), 2);

    harness.disconnect(ana);
    assert_eq!(harness.client(ana).state(), SessionState::Disconnected);

    harness.reconnect(ana);
    harness.run_until_idle(1_000);

    // The reconnect resumed from revision 2: no snapshot, no replay.
    assert!(harness.client_is_open(ana));
    assert_eq!(harness.client(ana).confirmed_revision(), 2);
    assert!(harness.room().can_replay(2));
    assert_eq!(
        harness.room().open_session_count(),
        2,
        "a fresh session id was issued"
    );
}

#[test]
fn heartbeats_flow_as_envelopes_and_pongs_come_back() {
    // In RoundTrip mode every ping must survive protobuf encoding and come
    // back as a pong with the same nonce.
    let mut harness = two_clients(WireMode::RoundTrip);
    let ana = 0;
    harness.clear_events(ana);

    harness.advance_time(15_000); // heartbeat interval fires
    harness.run_until_idle(500);

    // The FIRST ping fired during harness setup (its pong was cleared with
    // the event log); the interval has now elapsed again → nonce 2.
    let pongs: Vec<u64> = harness
        .events(ana)
        .iter()
        .filter_map(|event| match event {
            ClientEvent::HeartbeatPong { nonce } => Some(*nonce),
            _ => None,
        })
        .collect();
    assert_eq!(pongs, vec![2], "the interval ping was ponged by nonce");
}
