//! Real-engine multi-client convergence tests (Spec §§5.1, 7, 14):
//!
//! * 2-client conflict matrix with the real `sqlly-diagram-engine::Reducer`:
//!   simultaneous distinct-field edits (automatic rebase), same-field edit
//!   conflict (`PreconditionFailed` carrying `current_value`), delete-vs-edit
//!   rejection (tombstone prevents resurrection), Wave A typed operations,
//!   reconnect & resume, and identical final revision & canonical hash.
//! * 10-client and 50-client simulated rooms under latency, reordering,
//!   packet drops, and disconnects converging to the exact authoritative
//!   revision and canonical hash (Spec §14 Collaboration suite).

mod support;

use sqlly_diagram_client::engine_api as engine;
use sqlly_diagram_client::{ClientEvent, SessionState};
use sqlly_diagram_model::{
    ColumnId, EntityId, LogicalPx, NameComparison, Point, Schema, SchemaId, canonical_hash,
};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::RoomConfig;
use sqlly_diagram_transport_local::{LinkConditions, LocalRoomHarness, WireMode};
use support::*;

fn precond(id: EntityId, field: &'static str, expected_version: u64) -> engine::Precondition {
    engine::Precondition {
        object_id: engine::ObjectId::from(id.as_uuid()),
        field,
        expected_version,
    }
}

#[test]
fn two_clients_real_engine_rebase_conflict_tombstone_and_resume_converge() {
    let mut harness = LocalRoomHarness::with_test_reducers(
        fixture_diagram(),
        RoomConfig::default(),
        101,
        WireMode::RoundTrip,
    );
    let ana = harness.add_client("ana");
    let bob = harness.add_client_with_role("bob", wire::SessionRole::Admin);
    harness.run_until_idle(1_000);
    assert!(harness.client_is_open(ana));
    assert!(harness.client_is_open(bob));
    assert_eq!(harness.client(bob).role(), wire::SessionRole::Admin);
    assert!(harness.client(bob).can_submit());

    let users = users_id();
    let orders = orders_id();

    // 1. Simultaneous distinct-field edits from base_revision 0 with field
    //    preconditions: Ana renames `users`, Bob updates `users` comment and
    //    renames `orders`. Both must succeed via automatic rebase!
    harness.set_link(ana, link(5, 0.0, false));
    harness.set_link(bob, link(25, 0.0, false));
    harness
        .submit(
            ana,
            vec![rename_op(users, "customers")],
            vec![precond(users, engine::fields::NAME, 0)],
        )
        .expect("ana rename queues");
    harness
        .submit(
            bob,
            vec![
                engine::Operation::UpdateEntity {
                    id: users,
                    patch: engine::EntityPatch {
                        set_fields: vec![engine::EntityField::Comment],
                        comment: Some("active customer table".into()),
                        ..engine::EntityPatch::default()
                    },
                },
                rename_op(orders, "invoices"),
            ],
            vec![
                precond(users, engine::fields::COMMENT, 0),
                precond(orders, engine::fields::NAME, 0),
            ],
        )
        .expect("bob distinct-field edit queues");

    let report = harness.run_until_idle(2_000);
    assert_eq!(report.wire_errors, 0);
    assert_eq!(
        harness.room_revision(),
        2,
        "distinct-field stale-base batch must rebase automatically"
    );
    assert_eq!(harness.room().diagram().entities[&users].name, "customers");
    assert_eq!(
        harness.room().diagram().entities[&users].comment.as_deref(),
        Some("active customer table")
    );
    assert_eq!(harness.room().diagram().entities[&orders].name, "invoices");

    // 2. Same-field edit conflict: both Ana and Bob pin `(users, NAME, 1)` and
    //    submit competing renames concurrently. Ana's link is faster so Ana
    //    wins; Bob is rejected with PreconditionFailed + current_value == Some("members")!
    harness.clear_events(ana);
    harness.clear_events(bob);
    let ana_cmd = harness
        .submit(
            ana,
            vec![rename_op(users, "members")],
            vec![precond(users, engine::fields::NAME, 1)],
        )
        .expect("ana competing rename queues");
    let bob_cmd = harness
        .submit(
            bob,
            vec![rename_op(users, "accounts")],
            vec![precond(users, engine::fields::NAME, 1)],
        )
        .expect("bob competing rename queues");
    let report = harness.run_until_idle(2_000);
    assert_eq!(report.wire_errors, 0);
    assert_eq!(harness.room_revision(), 3);
    assert_eq!(harness.room().diagram().entities[&users].name, "members");
    assert!(harness.events(ana).iter().any(|ev| matches!(
        ev,
        ClientEvent::BatchCommitted { command_id, revision: 3, own: true } if *command_id == ana_cmd
    )));
    let bob_rejection = harness
        .events(bob)
        .iter()
        .find_map(|ev| match ev {
            ClientEvent::BatchRejected {
                command_id,
                rejection,
            } if *command_id == bob_cmd => Some(rejection),
            _ => None,
        })
        .expect("bob must receive BatchRejected on same-field conflict");
    assert_eq!(
        bob_rejection.code,
        wire::ErrorCode::PreconditionFailed as i32
    );
    assert_eq!(bob_rejection.current_value.as_deref(), Some("members"));
    assert_eq!(bob_rejection.current_revision, 3);
    assert_eq!(
        harness.client(bob).optimistic().entities[&users].name,
        "members",
        "bob rolled back optimistic overlay"
    );

    // 3. Delete-vs-edit rejection: Ana deletes `orders` (cascade), while Bob
    //    concurrently submits a stale rename of `orders` pinning `(orders, NAME, 1)`.
    //    Delete wins; Bob's edit is rejected and `orders` is never resurrected.
    harness.clear_events(bob);
    harness
        .submit(
            ana,
            vec![engine::Operation::DeleteEntity {
                id: orders,
                cascade: true,
            }],
            vec![],
        )
        .expect("ana delete queues");
    let bob_stale_cmd = harness
        .submit(
            bob,
            vec![rename_op(orders, "zombie_orders")],
            vec![precond(orders, engine::fields::NAME, 1)],
        )
        .expect("bob stale rename queues");
    let report = harness.run_until_idle(2_000);
    assert_eq!(report.wire_errors, 0);
    assert_eq!(harness.room_revision(), 4);
    assert!(!harness.room().diagram().entities.contains_key(&orders));
    assert!(
        harness
            .room()
            .field_versions()
            .is_deleted(engine::ObjectId::from(orders.as_uuid()))
    );
    let delete_conflict = harness
        .events(bob)
        .iter()
        .find_map(|ev| match ev {
            ClientEvent::BatchRejected {
                command_id,
                rejection,
            } if *command_id == bob_stale_cmd => Some(rejection),
            _ => None,
        })
        .expect("bob stale edit against deleted entity must be rejected");
    assert_eq!(
        delete_conflict.code,
        wire::ErrorCode::PreconditionFailed as i32
    );
    assert_eq!(delete_conflict.current_value, None);

    // 4. Reconnect & resume across Wave A operations: Bob disconnects, Ana
    //    commits Wave A ops (SetSchema, ReorderColumns, SetExtension), Bob
    //    reconnects and resumes from revision 4 via replay.
    harness.disconnect(bob);
    assert_eq!(harness.client(bob).state(), SessionState::Disconnected);

    let analytics_schema = SchemaId::new(uuid(99));
    let users_pk = ColumnId::new(uuid(5));
    let users_email = ColumnId::new(uuid(6));
    harness
        .submit(
            ana,
            vec![engine::Operation::SetSchema(engine::SchemaChange::Set(
                Schema {
                    id: analytics_schema,
                    source: None,
                    name: "analytics".into(),
                    comment: None,
                    comparison: NameComparison::CaseInsensitive,
                },
            ))],
            vec![],
        )
        .unwrap();
    harness.run_until_idle(1_000);
    harness
        .submit(
            ana,
            vec![
                engine::Operation::ReorderColumns {
                    entity: users,
                    columns: vec![users_email, users_pk],
                },
                engine::Operation::SetExtension(engine::ExtensionChange::Set {
                    namespace: "com.sqlly.studio".into(),
                    key: "version".into(),
                    value: serde_json::json!(2),
                }),
            ],
            vec![],
        )
        .unwrap();
    harness.run_until_idle(1_000);
    assert_eq!(harness.room_revision(), 6);

    harness.reconnect(bob);
    let report = harness.run_until_idle(2_000);
    assert_eq!(report.wire_errors, 0);

    // 5. Final convergence proof: identical revision, canonical hash & diagram.
    let room_rev = harness.room_revision();
    let room_hash = canonical_hash(harness.room().diagram());
    for client in [ana, bob] {
        assert_eq!(harness.client(client).state(), SessionState::Open);
        assert_eq!(harness.client(client).confirmed_revision(), room_rev);
        assert!(harness.client(client).pending().is_empty());
        assert_eq!(
            canonical_hash(harness.client(client).confirmed()),
            room_hash,
            "client {client} canonical hash must match room"
        );
        assert_eq!(
            harness.client(client).confirmed(),
            harness.room().diagram(),
            "client {client} confirmed diagram must match room"
        );
        assert_eq!(
            harness.client(client).optimistic(),
            harness.room().diagram(),
            "client {client} optimistic diagram must match room"
        );
    }
}

/// Shared driver for N-client collaboration stress tests (Spec §14: 10 and 50
/// simulated clients with latency, reordering, drops, and disconnects).
fn run_n_client_convergence(client_count: usize, rounds: usize, seed: u64, wire_mode: WireMode) {
    // Ensure outbox and replay capacities comfortably cover the burst while
    // still exercising real bounded queues.
    let config = RoomConfig {
        replay_log_capacity: 2048,
        dedupe_capacity: 4096,
        max_outbox_per_session: 1024,
        ..RoomConfig::default()
    };
    let mut harness =
        LocalRoomHarness::with_test_reducers(fixture_diagram(), config, seed, wire_mode);

    // 1. Connect all N clients cleanly so initial handshakes & snapshots land.
    let mut clients = Vec::with_capacity(client_count);
    for idx in 0..client_count {
        let id = harness.add_client(&format!("user_{idx}"));
        clients.push(id);
    }
    let init_report = harness.run_until_idle(5_000);
    assert_eq!(init_report.wire_errors, 0);
    for &c in &clients {
        assert!(harness.client_is_open(c), "client {c} opened");
    }

    // 2. Apply realistic varied link impairments (delay, reordering, drops).
    for (idx, &c) in clients.iter().enumerate() {
        let latency = 10 + ((idx as u64 * 17) % 80);
        let drop_rate = if idx % 3 == 0 { 0.12 } else { 0.05 };
        harness.set_link(
            c,
            LinkConditions {
                latency_ms: latency,
                drop_rate,
                reorder: true,
            },
        );
    }

    let users = users_id();
    let orders = orders_id();
    let mut total_wire_errors = 0usize;

    // 3. Editing storm with concurrent moves, renames, cursor traffic, and
    //    mid-storm disconnects/reconnects.
    for round in 0..rounds {
        let actor_a = clients[round % client_count];
        let actor_b = clients[(round * 7 + 3) % client_count];

        if harness.client_is_open(actor_a) {
            let x = (round as i64 * 32) % 4096;
            let _ = harness.submit(
                actor_a,
                vec![move_op(vec![(users, x, (round as i64) * 16)])],
                vec![],
            );
            harness.send_cursor(actor_a, x, 64, true);
        }
        if actor_b != actor_a && harness.client_is_open(actor_b) {
            let _ = harness.submit(
                actor_b,
                vec![rename_op(orders, &format!("orders_r{round}"))],
                vec![],
            );
        }

        // Periodically disconnect a subset of clients and reconnect them later.
        let victim = clients[(round * 5 + 1) % client_count];
        if round % 4 == 1 && harness.client_is_open(victim) {
            harness.disconnect(victim);
        } else if round % 4 == 3 && harness.client(victim).state() == SessionState::Disconnected {
            harness.reconnect(victim);
        }

        let r = harness.advance_time(30);
        total_wire_errors += r.wire_errors;
    }

    // 4. Heal links (zero drops, ordered delivery), reconnect any disconnected
    //    or resyncing clients, and trigger replay for clients that saw gaps.
    for &c in &clients {
        harness.set_link(
            c,
            LinkConditions {
                latency_ms: 5,
                drop_rate: 0.0,
                reorder: false,
            },
        );
    }
    total_wire_errors += harness.run_until_idle(5_000).wire_errors;

    for &c in &clients {
        match harness.client(c).state() {
            SessionState::Disconnected | SessionState::Resyncing | SessionState::Handshaking => {
                harness.reconnect(c);
            }
            SessionState::Open => {
                if harness.client(c).confirmed_revision() < harness.room_revision()
                    || !harness.client(c).pending().is_empty()
                {
                    // Re-establish clean resume if a drop lost an ACK or commit.
                    harness.disconnect(c);
                    harness.reconnect(c);
                }
            }
        }
    }
    total_wire_errors += harness.run_until_idle(10_000).wire_errors;

    // Second pass: if any client had a replay gap or needs-rebase pending intent
    // after snapshot recovery, request replay / clear stale intents and settle.
    for &c in &clients {
        if harness.client(c).confirmed_revision() < harness.room_revision() {
            harness.request_replay(c);
        }
    }
    total_wire_errors += harness.run_until_idle(10_000).wire_errors;

    assert_eq!(total_wire_errors, 0, "zero wire errors across storm");
    let room_rev = harness.room_revision();
    assert!(room_rev > 0, "room must have committed batches");
    let room_hash = canonical_hash(harness.room().diagram());

    for &c in &clients {
        assert_eq!(
            harness.client(c).state(),
            SessionState::Open,
            "client {c} must be open after recovery"
        );
        assert_eq!(
            harness.client(c).confirmed_revision(),
            room_rev,
            "client {c} revision diverged from room"
        );
        assert_eq!(
            canonical_hash(harness.client(c).confirmed()),
            room_hash,
            "client {c} canonical hash diverged from room"
        );
        assert_eq!(
            harness.client(c).confirmed(),
            harness.room().diagram(),
            "client {c} confirmed diagram diverged from room"
        );
    }

    // Sanity-check that a fresh move after the storm propagates to every client.
    let final_pos = Point {
        x: LogicalPx(777),
        y: LogicalPx(888),
    };
    harness
        .submit(
            clients[0],
            vec![move_op(vec![(users, final_pos.x.0, final_pos.y.0)])],
            vec![],
        )
        .expect("post-storm submit succeeds");
    let settle = harness.run_until_idle(5_000);
    assert_eq!(settle.wire_errors, 0);
    let final_rev = harness.room_revision();
    let final_hash = canonical_hash(harness.room().diagram());
    assert_eq!(final_rev, room_rev + 1);
    for &c in &clients {
        assert_eq!(harness.client(c).confirmed_revision(), final_rev);
        assert_eq!(canonical_hash(harness.client(c).confirmed()), final_hash);
        assert_eq!(
            harness.client(c).confirmed().layout.positions[&users],
            final_pos
        );
    }
}

#[test]
fn ten_clients_converge_under_delay_reordering_drops_and_disconnects() {
    run_n_client_convergence(10, 24, 202_610, WireMode::RoundTrip);
}

#[test]
fn fifty_clients_converge_under_delay_reordering_drops_and_disconnects() {
    run_n_client_convergence(50, 30, 202_650, WireMode::RoundTrip);
}
