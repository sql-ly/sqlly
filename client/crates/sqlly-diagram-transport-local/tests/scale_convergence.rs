//! Spec §14 Scale Collaboration & Chaos Tests for `sqlly-diagram-transport-local`.
//!
//! Covers:
//! 1. 10-client concurrent editing with simulated RTT, reordering, packet drops
//!    (including dropped ACKs), deliberate same-column conflicts, reconnect/resume,
//!    and exact revision + `canonical_hash()` convergence.
//! 2. 50-client room stress test (Spec §13 & §14 target: 50 active clients) with
//!    20 Hz-throttled presence fan-out bounds, concurrent non-conflicting and
//!    conflicting commands under simulated latency, zero divergent confirmed
//!    states, and wall-clock convergence timing reported under `--nocapture`.
//! 3. Stale undo protection: Client A edits a column, Client B edits the same
//!    column, Client A's undo is rejected by field precondition rather than
//!    silently overwriting Client B's change (while a non-overlapping field undo
//!    still succeeds cleanly).
//! 4. Slow subscriber eviction & resync: outbox overflow evicts the slow
//!    subscriber with `CloseReason::SlowSubscriber` + `ResyncRequired` + snapshot,
//!    and reconnect replays the post-eviction tail back to the room's exact
//!    revision and `canonical_hash()`.
//! 5. Presence TTL expiry & cursor isolation: explicit departure, idle room-side
//!    TTL expiry (while the client stays connected), and client-side local TTL
//!    expiry (when a departure packet is lost) all clean up cursors without ever
//!    incrementing document revision or changing `canonical_hash()`.

mod support;

use sqlly_diagram_client::engine_api as engine;
use sqlly_diagram_client::{ClientEvent, SessionState};
use sqlly_diagram_model::{
    self as model, ColumnId, EntityId, LogicalPx, Point, SchemaId, canonical_hash,
};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::{CloseReason, RoomConfig, SessionState as RoomSessionState};
use sqlly_diagram_transport_local::{
    Delivery, Direction, LinkConditions, LocalRoomHarness, WireMode,
};
use std::collections::BTreeMap;
use std::time::Instant;
use support::*;

const USERS_EMAIL_COL: u128 = 6;
const ORDERS_USER_COL: u128 = 8;

fn users_email_id() -> ColumnId {
    ColumnId::new(uuid(USERS_EMAIL_COL))
}

fn orders_user_id() -> ColumnId {
    ColumnId::new(uuid(ORDERS_USER_COL))
}

fn col_precond(id: ColumnId, field: &'static str, expected_version: u64) -> engine::Precondition {
    engine::Precondition {
        object_id: engine::ObjectId::from(id.as_uuid()),
        field,
        expected_version,
    }
}

fn update_col_name_op(entity: EntityId, column: ColumnId, name: &str) -> engine::Operation {
    engine::Operation::UpdateColumn {
        entity,
        id: column,
        patch: engine::ColumnPatch {
            set_fields: vec![engine::ColumnField::Name],
            name: Some(name.to_owned()),
            ..engine::ColumnPatch::default()
        },
    }
}

fn update_col_comment_op(
    entity: EntityId,
    column: ColumnId,
    comment: Option<&str>,
) -> engine::Operation {
    engine::Operation::UpdateColumn {
        entity,
        id: column,
        patch: engine::ColumnPatch {
            set_fields: vec![engine::ColumnField::Comment],
            comment: comment.map(str::to_owned),
            ..engine::ColumnPatch::default()
        },
    }
}

fn update_col_nullable_op(entity: EntityId, column: ColumnId, nullable: bool) -> engine::Operation {
    engine::Operation::UpdateColumn {
        entity,
        id: column,
        patch: engine::ColumnPatch {
            set_fields: vec![engine::ColumnField::Nullable],
            nullable: Some(nullable),
            ..engine::ColumnPatch::default()
        },
    }
}

/// Extends `fixture_diagram()` with `extra_entities` tables, each with its own
/// deterministic `EntityId` and two columns (`id`, `label`) so N clients can
/// concurrently edit distinct entities/columns alongside shared contention tables.
fn scale_fixture_diagram(extra_entities: usize) -> (model::Diagram, Vec<(EntityId, ColumnId)>) {
    let mut diagram = fixture_diagram();
    let schema_id = SchemaId::new(uuid(2));
    let mut owned = Vec::with_capacity(extra_entities);

    for i in 0..extra_entities {
        let base = 0x10_000 + (i as u128) * 16;
        let entity_id = EntityId::new(uuid(base + 1));
        let pk_col = ColumnId::new(uuid(base + 2));
        let label_col = ColumnId::new(uuid(base + 3));

        let make_col = |id: ColumnId, name: &str, ordinal: u32, raw_type: &str| model::Column {
            id,
            name: name.to_owned(),
            ordinal,
            normalized_type: if ordinal == 0 {
                "integer".into()
            } else {
                "varchar".into()
            },
            raw_type: raw_type.into(),
            length: None,
            precision: None,
            scale: None,
            nullable: ordinal > 0,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        };

        let mut column_data = BTreeMap::new();
        column_data.insert(pk_col, make_col(pk_col, "id", 0, "int4"));
        column_data.insert(label_col, make_col(label_col, "label", 1, "text"));

        let entity = model::Entity {
            id: entity_id,
            schema: schema_id,
            kind: model::EntityKind::Table,
            name: format!("item_{i}"),
            columns: vec![pk_col, label_col],
            column_data,
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        };

        diagram.entities.insert(entity_id, entity);
        diagram.layout.positions.insert(
            entity_id,
            Point {
                x: LogicalPx((i as i64 % 10) * 3200),
                y: LogicalPx((i as i64 / 10 + 1) * 2400),
            },
        );
        diagram.layout.z_order.push(entity_id);
        owned.push((entity_id, label_col));
    }

    (diagram, owned)
}

/// Settle all clients after link impairments are removed: reconnect any clients
/// that disconnected, fell behind, or retain pending commands from dropped ACKs,
/// then pump until idle and return accumulated wire errors.
fn heal_and_converge_all(harness: &mut LocalRoomHarness, clients: &[usize]) -> usize {
    let mut wire_errors = 0;

    for &c in clients {
        harness.set_link(
            c,
            LinkConditions {
                latency_ms: 5,
                drop_rate: 0.0,
                reorder: false,
            },
        );
    }
    wire_errors += harness.run_until_idle(5_000).wire_errors;

    for &c in clients {
        match harness.client(c).state() {
            SessionState::Disconnected => {
                harness.reconnect(c);
            }
            SessionState::Resyncing | SessionState::Handshaking => {
                harness.disconnect(c);
                harness.reconnect(c);
            }
            SessionState::Open => {
                if harness.client(c).confirmed_revision() < harness.room_revision()
                    || !harness.client(c).pending().is_empty()
                {
                    harness.disconnect(c);
                    harness.reconnect(c);
                }
            }
        }
    }
    wire_errors += harness.run_until_idle(10_000).wire_errors;

    for &c in clients {
        if harness.client(c).confirmed_revision() < harness.room_revision() {
            harness.request_replay(c);
        }
    }
    wire_errors += harness.run_until_idle(10_000).wire_errors;

    // Any intents demoted to `NeedsRebase` by a gap-overflow resync require
    // explicit user retry per Spec §5.1; retry them so every pending intent
    // reaches a final authoritative verdict (committed or rejected).
    for &c in clients {
        let stale_ids: Vec<model::CommandId> = harness
            .client(c)
            .pending()
            .entries()
            .iter()
            .filter(|entry| entry.status == sqlly_diagram_client::PendingStatus::NeedsRebase)
            .map(|entry| entry.batch.command_id)
            .collect();
        for cmd_id in stale_ids {
            let _ = harness.retry(c, cmd_id);
        }
    }
    wire_errors += harness.run_until_idle(10_000).wire_errors;

    wire_errors
}

fn assert_all_clients_converged(harness: &LocalRoomHarness, clients: &[usize]) {
    let room_rev = harness.room_revision();
    let room_hash = canonical_hash(harness.room().diagram());
    for &c in clients {
        assert_eq!(
            harness.client(c).state(),
            SessionState::Open,
            "client {c} must be open after convergence"
        );
        assert_eq!(
            harness.client(c).confirmed_revision(),
            room_rev,
            "client {c} confirmed revision must match room ({room_rev})"
        );
        assert!(
            harness.client(c).pending().is_empty(),
            "client {c} must have no unresolved pending commands: {:?}",
            harness.client(c).pending().entries()
        );
        assert_eq!(
            canonical_hash(harness.client(c).confirmed()),
            room_hash,
            "client {c} canonical hash must match room"
        );
        assert_eq!(
            harness.client(c).confirmed(),
            harness.room().diagram(),
            "client {c} confirmed diagram must match room"
        );
        assert_eq!(
            harness.client(c).optimistic(),
            harness.room().diagram(),
            "client {c} optimistic diagram must match room"
        );
    }
}

/// 1. 10-client concurrent editing with simulated RTT, reordering, packet drops
///    (including explicit dropped ACKs), deliberate same-column conflicts,
///    reconnect/resume, and exact revision + `canonical_hash()` convergence.
#[test]
fn ten_clients_concurrent_edits_conflicts_drops_reordering_and_resume_converge() {
    const CLIENT_COUNT: usize = 10;

    let (diagram, owned) = scale_fixture_diagram(CLIENT_COUNT);
    let config = RoomConfig {
        replay_log_capacity: 2048,
        dedupe_capacity: 4096,
        max_outbox_per_session: 1024,
        ..RoomConfig::default()
    };
    let mut harness =
        LocalRoomHarness::with_test_reducers(diagram, config, 14_010, WireMode::RoundTrip);

    let clients: Vec<usize> = (0..CLIENT_COUNT)
        .map(|idx| harness.add_client(&format!("editor_{idx}")))
        .collect();
    let init = harness.run_until_idle(5_000);
    assert_eq!(init.wire_errors, 0);
    for &c in &clients {
        assert!(harness.client_is_open(c));
    }

    let users = users_id();
    let orders = orders_id();
    let email_col = users_email_id();
    let order_user_col = orders_user_id();
    let mut total_wire_errors = 0usize;

    // Establish a warm baseline revision (rev 1) across all 10 clients so
    // subsequent reconnects perform warm resume + replay rather than cold open.
    harness
        .submit(clients[0], vec![rename_op(users, "users_v1")], vec![])
        .expect("baseline edit submits");
    total_wire_errors += harness.run_until_idle(1_000).wire_errors;
    assert_eq!(harness.room_revision(), 1);
    for &c in &clients {
        assert_eq!(harness.client(c).confirmed_revision(), 1);
    }

    // Phase A: Explicit dropped-ACK scenario on clients 0 and 1.
    // Their commands reach the room and commit, then we drop the in-flight
    // ServerEnvelope::Result (ACK) and Commit replies heading back to them.
    // Reconnect/resume must resolve their pending intents via the room's dedupe
    // cache without duplicating commits.
    for &c in &clients {
        harness.set_link(c, link(25, 0.0, false));
    }
    let ack_drop_a = harness
        .submit(
            clients[0],
            vec![update_col_comment_op(
                owned[0].0,
                owned[0].1,
                Some("ack-drop-a"),
            )],
            vec![],
        )
        .expect("client 0 submits");
    let ack_drop_b = harness
        .submit(
            clients[1],
            vec![update_col_comment_op(
                owned[1].0,
                owned[1].1,
                Some("ack-drop-b"),
            )],
            vec![],
        )
        .expect("client 1 submits");

    // Advance exactly one-way latency so both commands reach the room and their
    // ACKs + commits are scheduled in-flight back to the clients.
    total_wire_errors += harness.advance_time(25).wire_errors;
    assert_eq!(
        harness.room_revision(),
        3,
        "both commands committed at room"
    );

    let dropped_acks = harness.drop_in_flight(|client, dir, delivery| {
        if dir != Direction::ToClient || (client != clients[0] && client != clients[1]) {
            return false;
        }
        matches!(
            delivery,
            Delivery::ServerEnvelope(wire::ServerEnvelope {
                body: Some(
                    wire::server_envelope::Body::Result(_) | wire::server_envelope::Body::Commit(_)
                )
            })
        )
    });
    assert!(
        dropped_acks >= 2,
        "expected dropped ACKs/commits for clients 0 & 1, dropped {dropped_acks}"
    );
    total_wire_errors += harness.run_until_idle(500).wire_errors;
    assert!(
        harness
            .client(clients[0])
            .pending()
            .find(ack_drop_a)
            .is_some(),
        "client 0 must still track pending intent after its ACK/commit dropped"
    );
    assert!(
        harness
            .client(clients[1])
            .pending()
            .find(ack_drop_b)
            .is_some(),
        "client 1 must still track pending intent after its ACK/commit dropped"
    );

    // Reconnect clients 0 and 1: resume + idempotent retry must settle from
    // dedupe without bumping room_revision beyond 3.
    harness.disconnect(clients[0]);
    harness.disconnect(clients[1]);
    harness.reconnect(clients[0]);
    harness.reconnect(clients[1]);
    total_wire_errors += harness.run_until_idle(1_000).wire_errors;
    assert_eq!(
        harness.room_revision(),
        3,
        "idempotent resume after dropped ACK must not duplicate commits"
    );
    assert!(harness.client(clients[0]).pending().is_empty());
    assert!(harness.client(clients[1]).pending().is_empty());

    // Phase B: Deliberate same-column conflicts + distinct entity/column edits
    // and moves across all 10 clients under simulated RTT, reordering, and drops.
    for (idx, &c) in clients.iter().enumerate() {
        let one_way_ms = 15 + ((idx as u64 * 13) % 65);
        let drop_rate = if idx % 3 == 0 { 0.14 } else { 0.07 };
        harness.set_link(c, link(one_way_ms, drop_rate, true));
    }

    // First conflict wave: all 10 clients race to rename `users.email` pinning
    // version 0 — at most one wins, the rest must be rejected with PreconditionFailed.
    for &c in &clients {
        let _ = harness.submit(
            c,
            vec![update_col_name_op(
                users,
                email_col,
                &format!("email_owner_{c}"),
            )],
            vec![col_precond(email_col, engine::fields::NAME, 0)],
        );
    }
    total_wire_errors += harness.advance_time(120).wire_errors;

    // Sustained concurrent storm: distinct per-client entity renames, column
    // edits, moves, plus additional same-column conflicts on `orders.user_id`
    // and mid-storm disconnects/reconnects.
    for round in 0..16usize {
        for (idx, &c) in clients.iter().enumerate() {
            if !harness.client_is_open(c) {
                continue;
            }
            let (entity_id, label_col) = owned[idx];
            match (round + idx) % 4 {
                0 => {
                    let _ = harness.submit(
                        c,
                        vec![
                            rename_op(entity_id, &format!("item_{idx}_r{round}")),
                            move_op(vec![(
                                entity_id,
                                (idx as i64) * 3200 + (round as i64) * 64,
                                2400 + (round as i64) * 48,
                            )]),
                        ],
                        vec![],
                    );
                }
                1 => {
                    let _ = harness.submit(
                        c,
                        vec![update_col_comment_op(
                            entity_id,
                            label_col,
                            Some(&format!("c{idx}-r{round}")),
                        )],
                        vec![],
                    );
                }
                2 => {
                    // Deliberate same-column conflict on `orders.user_id` comment.
                    let pinned = harness.room().version_of(
                        engine::ObjectId::from(order_user_col.as_uuid()),
                        engine::fields::COMMENT,
                    );
                    let _ = harness.submit(
                        c,
                        vec![update_col_comment_op(
                            orders,
                            order_user_col,
                            Some(&format!("contend_{idx}_r{round}")),
                        )],
                        vec![col_precond(order_user_col, engine::fields::COMMENT, pinned)],
                    );
                }
                _ => {
                    let _ = harness.submit(
                        c,
                        vec![update_col_nullable_op(
                            entity_id,
                            label_col,
                            (round + idx).is_multiple_of(2),
                        )],
                        vec![],
                    );
                }
            }
        }

        // Disconnect and later reconnect rotating clients mid-storm.
        let victim = clients[(round * 3 + 2) % CLIENT_COUNT];
        if round % 3 == 1 && harness.client_is_open(victim) {
            harness.disconnect(victim);
        } else if round % 3 == 2 && harness.client(victim).state() == SessionState::Disconnected {
            harness.reconnect(victim);
        }

        total_wire_errors += harness.advance_time(35).wire_errors;
    }

    // Phase C: Heal links, reconnect/resume everyone, verify exact convergence.
    total_wire_errors += heal_and_converge_all(&mut harness, &clients);
    assert_eq!(
        total_wire_errors, 0,
        "zero wire errors across 10-client storm"
    );

    let precondition_rejections: usize = clients
        .iter()
        .flat_map(|&c| harness.events(c).iter())
        .filter(|ev| {
            matches!(
                ev,
                ClientEvent::BatchRejected { rejection, .. }
                    if rejection.code == wire::ErrorCode::PreconditionFailed as i32
            )
        })
        .count();
    assert!(
        precondition_rejections > 0,
        "deliberate same-column conflicts must trigger PreconditionFailed rejections"
    );
    assert!(
        harness.room_revision() > 20,
        "expected substantial committed history across 10 clients, got rev {}",
        harness.room_revision()
    );

    assert_all_clients_converged(&harness, &clients);
}

/// 2. 50-client stress test (Spec §13 & §14 target: 50 active clients per room):
///    20 Hz-throttled presence cursors with bounded fan-out, concurrent
///    non-conflicting + conflicting commands under simulated latency, zero
///    divergent confirmed states, and timing reported with `--nocapture`.
#[test]
fn fifty_clients_stress_presence_fanout_conflicts_and_convergence_timing() {
    const CLIENT_COUNT: usize = 50;

    let total_start = Instant::now();
    let (diagram, owned) = scale_fixture_diagram(CLIENT_COUNT);
    let config = RoomConfig {
        replay_log_capacity: 4096,
        dedupe_capacity: 8192,
        max_outbox_per_session: 4096,
        ..RoomConfig::default()
    };
    let mut harness =
        LocalRoomHarness::with_test_reducers(diagram, config, 14_050, WireMode::RoundTrip);

    // 1. Join 50 active clients.
    let join_start = Instant::now();
    let clients: Vec<usize> = (0..CLIENT_COUNT)
        .map(|idx| harness.add_client(&format!("collab_{idx}")))
        .collect();
    let init = harness.run_until_idle(5_000);
    let join_elapsed = join_start.elapsed();
    assert_eq!(init.wire_errors, 0);
    assert_eq!(harness.room().open_session_count(), CLIENT_COUNT);

    // Establish baseline revision 1 across all 50 clients so later reconnects
    // perform warm resume rather than cold snapshot open.
    harness
        .submit(clients[0], vec![rename_op(users_id(), "users_50")], vec![])
        .expect("baseline commit submits");
    let baseline = harness.run_until_idle(2_000);
    assert_eq!(baseline.wire_errors, 0);
    assert_eq!(harness.room_revision(), 1);
    for &c in &clients {
        assert!(harness.client_is_open(c));
        assert_eq!(harness.client(c).confirmed_revision(), 1);
        harness.clear_events(c);
    }

    // Assign varied simulated latency across all 50 clients (10..85 ms).
    for (idx, &c) in clients.iter().enumerate() {
        let latency = 10 + ((idx as u64 * 11) % 75);
        harness.set_link(c, link(latency, 0.0, true));
    }

    // 2. Presence 20 Hz-throttling & bounded fan-out phase.
    //    40 raw cursor moves per client over 200 ms simulated time (every 5 ms)
    //    = 2,000 raw moves total. At 20 Hz (50 ms interval), each client can
    //    publish at most 5 updates (at t=0, 50, 100, 150, 200), so each peer
    //    must receive <= (CLIENT_COUNT - 1) * 5 = 245 presence events (far
    //    below the unthrottled 49 * 40 = 1,960).
    let presence_start = Instant::now();
    let mut total_wire_errors = 0usize;
    let raw_steps = 40usize;
    let step_ms = 5u64;
    for step in 0..raw_steps {
        for (idx, &c) in clients.iter().enumerate() {
            // Move by 320 units (20 logical px) each step so threshold never
            // hides updates — only the 20 Hz rate limiter governs emission.
            let x = (idx as i64) * 1000 + (step as i64) * 320;
            let y = (step as i64) * 160;
            harness.send_cursor(c, x, y, true);
        }
        total_wire_errors += harness.advance_time(step_ms).wire_errors;
    }
    total_wire_errors += harness.run_until_idle(2_000).wire_errors;
    let presence_elapsed = presence_start.elapsed();

    assert_eq!(
        harness.room_revision(),
        1,
        "pure presence traffic must never bump document revision"
    );

    let max_expected_per_client = (CLIENT_COUNT - 1) * 5;
    let unthrottled_fanout = (CLIENT_COUNT - 1) * raw_steps;
    let mut total_presence_delivered = 0usize;
    let mut max_presence_per_client = 0usize;
    for &c in &clients {
        let own_sid = harness
            .client(c)
            .session_id()
            .expect("open session")
            .as_uuid();
        let updates = presence_updates(&harness, c);
        assert!(
            !updates.is_empty(),
            "client {c} must observe peer presence updates"
        );
        assert!(
            updates.iter().all(|(sid, _, _)| *sid != own_sid),
            "client {c} must never receive self-echo presence"
        );
        assert!(
            updates.len() <= max_expected_per_client,
            "client {c} received {} presence updates, exceeding 20 Hz fan-out bound {max_expected_per_client} (unthrottled would be {unthrottled_fanout})",
            updates.len()
        );
        total_presence_delivered += updates.len();
        max_presence_per_client = max_presence_per_client.max(updates.len());
        harness.clear_events(c);
    }

    // 3. Concurrent non-conflicting + conflicting command storm with latency,
    //    reordering, light drops, and occasional presence interleaved.
    let storm_start = Instant::now();
    for (idx, &c) in clients.iter().enumerate() {
        let latency = 10 + ((idx as u64 * 11) % 75);
        let drop_rate = if idx % 5 == 0 { 0.08 } else { 0.02 };
        harness.set_link(c, link(latency, drop_rate, true));
    }

    let users = users_id();
    let email_col = users_email_id();
    let storm_rounds = 12usize;

    for round in 0..storm_rounds {
        // Every round: 10 clients perform distinct non-conflicting edits on
        // their own entities/columns, while 5 clients deliberately race on
        // `users.email` NAME with the same pinned field version.
        let email_ver = harness.room().version_of(
            engine::ObjectId::from(email_col.as_uuid()),
            engine::fields::NAME,
        );

        for slot in 0..10usize {
            let idx = (round * 10 + slot) % CLIENT_COUNT;
            let c = clients[idx];
            if !harness.client_is_open(c) {
                continue;
            }
            let (entity_id, label_col) = owned[idx];
            let _ = harness.submit(
                c,
                vec![
                    move_op(vec![(
                        entity_id,
                        (idx as i64) * 3200 + (round as i64) * 80,
                        (round as i64) * 96,
                    )]),
                    update_col_comment_op(entity_id, label_col, Some(&format!("u{idx}_r{round}"))),
                ],
                vec![],
            );
            harness.send_cursor(c, (round as i64 + 1) * 640, (idx as i64) * 128, true);
        }

        for racer in 0..5usize {
            let idx = (round * 7 + racer) % CLIENT_COUNT;
            let c = clients[idx];
            if !harness.client_is_open(c) {
                continue;
            }
            let _ = harness.submit(
                c,
                vec![update_col_name_op(
                    users,
                    email_col,
                    &format!("email_r{round}_c{idx}"),
                )],
                vec![col_precond(email_col, engine::fields::NAME, email_ver)],
            );
        }

        // Rotate a couple of disconnects & reconnects mid-storm.
        let victim = clients[(round * 9 + 4) % CLIENT_COUNT];
        if round % 2 == 0 && harness.client_is_open(victim) {
            harness.disconnect(victim);
        } else if round % 2 == 1 && harness.client(victim).state() == SessionState::Disconnected {
            harness.reconnect(victim);
        }

        total_wire_errors += harness.advance_time(60).wire_errors;
    }
    let storm_elapsed = storm_start.elapsed();

    // 4. Heal links and measure convergence time for all 50 clients.
    let converge_start = Instant::now();
    total_wire_errors += heal_and_converge_all(&mut harness, &clients);
    let converge_elapsed = converge_start.elapsed();
    let total_elapsed = total_start.elapsed();

    assert_eq!(
        total_wire_errors, 0,
        "zero wire errors across 50-client test"
    );
    assert_eq!(harness.room().open_session_count(), CLIENT_COUNT);

    let conflict_rejections: usize = clients
        .iter()
        .flat_map(|&c| harness.events(c).iter())
        .filter(|ev| {
            matches!(
                ev,
                ClientEvent::BatchRejected { rejection, .. }
                    if rejection.code == wire::ErrorCode::PreconditionFailed as i32
            )
        })
        .count();
    assert!(
        conflict_rejections > 0,
        "conflicting column edits must produce PreconditionFailed rejections"
    );
    assert!(
        harness.room_revision() >= 40,
        "expected >= 40 committed revisions across 50-client storm, got {}",
        harness.room_revision()
    );

    // Zero divergent confirmed states across all 50 clients.
    assert_all_clients_converged(&harness, &clients);

    println!(
        "[50-client stress metrics] clients={CLIENT_COUNT} final_rev={} conflict_rejections={} \
         presence_delivered_total={} max_presence_per_client={}/{} (unthrottled={}) \
         join_ms={:.2} presence_ms={:.2} storm_ms={:.2} converge_ms={:.2} total_ms={:.2}",
        harness.room_revision(),
        conflict_rejections,
        total_presence_delivered,
        max_presence_per_client,
        max_expected_per_client,
        unthrottled_fanout,
        join_elapsed.as_secs_f64() * 1_000.0,
        presence_elapsed.as_secs_f64() * 1_000.0,
        storm_elapsed.as_secs_f64() * 1_000.0,
        converge_elapsed.as_secs_f64() * 1_000.0,
        total_elapsed.as_secs_f64() * 1_000.0,
    );
}

/// 3. Stale undo protection: Client A edits a column, Client B subsequently
///    edits the same column, Client A attempts to undo its earlier edit — the
///    undo must be precondition-rejected without silently overwriting Client B's
///    edit. Also verifies a non-overlapping field undo succeeds cleanly.
#[test]
fn stale_undo_does_not_overwrite_subsequent_column_edit() {
    let mut harness = two_clients(WireMode::RoundTrip);
    let alice = 0;
    let bob = 1;
    let users = users_id();
    let email_col = users_email_id();
    let email_oid = engine::ObjectId::from(email_col.as_uuid());

    // Step 1: Client A edits `users.email` name ("email" -> "work_email").
    // Compute the exact inverse from the engine reducer just as an undo stack does.
    let alice_edit = vec![update_col_name_op(users, email_col, "work_email")];
    let alice_inverse =
        engine::apply_operations(&mut harness.client(alice).confirmed().clone(), &alice_edit)
            .expect("alice edit applies cleanly")
            .inverse();

    harness
        .submit(
            alice,
            alice_edit,
            vec![col_precond(email_col, engine::fields::NAME, 0)],
        )
        .expect("alice submits column rename");
    let r = harness.run_until_idle(500);
    assert_eq!(r.wire_errors, 0);
    assert_eq!(harness.room_revision(), 1);

    let version_after_alice = harness.room().version_of(email_oid, engine::fields::NAME);
    assert_eq!(version_after_alice, 1);
    assert_eq!(
        harness.room().diagram().entities[&users].column_data[&email_col].name,
        "work_email"
    );

    // Step 2: Client B subsequently edits the SAME column field ("work_email" -> "primary_email").
    harness
        .submit(
            bob,
            vec![update_col_name_op(users, email_col, "primary_email")],
            vec![col_precond(
                email_col,
                engine::fields::NAME,
                version_after_alice,
            )],
        )
        .expect("bob submits subsequent column rename");
    let r = harness.run_until_idle(500);
    assert_eq!(r.wire_errors, 0);
    assert_eq!(harness.room_revision(), 2);
    assert_eq!(
        harness.room().version_of(email_oid, engine::fields::NAME),
        2
    );
    assert_eq!(
        harness.room().diagram().entities[&users].column_data[&email_col].name,
        "primary_email"
    );

    let hash_after_bob = canonical_hash(harness.room().diagram());

    // Step 3: Client A attempts to undo her earlier edit, pinning the field
    // version her edit had produced (`version_after_alice == 1`).
    harness.clear_events(alice);
    let undo_cmd = harness
        .submit(
            alice,
            alice_inverse,
            vec![col_precond(
                email_col,
                engine::fields::NAME,
                version_after_alice,
            )],
        )
        .expect("undo batch passes local syntactic pre-check");
    let r = harness.run_until_idle(500);
    assert_eq!(r.wire_errors, 0);

    // Room must reject the stale undo and preserve Client B's edit untouched.
    let rejection = harness
        .events(alice)
        .iter()
        .find_map(|ev| match ev {
            ClientEvent::BatchRejected {
                command_id,
                rejection,
            } if *command_id == undo_cmd => Some(rejection),
            _ => None,
        })
        .expect("stale undo must be rejected by room precondition check");
    assert_eq!(rejection.code, wire::ErrorCode::PreconditionFailed as i32);
    assert_eq!(
        rejection.current_value.as_deref(),
        Some("primary_email"),
        "rejection must report Client B's current value"
    );
    assert_eq!(rejection.current_revision, 2);
    assert_eq!(
        harness.room_revision(),
        2,
        "stale undo must not bump revision"
    );
    assert_eq!(
        canonical_hash(harness.room().diagram()),
        hash_after_bob,
        "stale undo must not alter canonical hash"
    );
    for client in [alice, bob] {
        assert_eq!(
            harness.client(client).confirmed().entities[&users].column_data[&email_col].name,
            "primary_email"
        );
        assert_eq!(
            harness.client(client).optimistic().entities[&users].column_data[&email_col].name,
            "primary_email",
            "alice's optimistic overlay must roll back to bob's value"
        );
    }
    assert_all_clients_converged(&harness, &[alice, bob]);

    // Complementary check: if Client A edits `nullable` and Client B edits a
    // DIFFERENT field (`comment`) on the same column, Client A's undo of
    // `nullable` succeeds cleanly without disturbing Client B's `comment`.
    let nullable_edit = vec![update_col_nullable_op(users, email_col, true)];
    let nullable_inverse = engine::apply_operations(
        &mut harness.client(alice).confirmed().clone(),
        &nullable_edit,
    )
    .expect("nullable edit applies")
    .inverse();
    harness
        .submit(
            alice,
            nullable_edit,
            vec![col_precond(email_col, engine::fields::NULLABLE, 0)],
        )
        .expect("alice edits nullable");
    harness.run_until_idle(500);
    let nullable_ver = harness
        .room()
        .version_of(email_oid, engine::fields::NULLABLE);
    assert_eq!(nullable_ver, 1);

    harness
        .submit(
            bob,
            vec![update_col_comment_op(
                users,
                email_col,
                Some("verified contact address"),
            )],
            vec![col_precond(email_col, engine::fields::COMMENT, 0)],
        )
        .expect("bob edits comment");
    harness.run_until_idle(500);
    assert_eq!(harness.room_revision(), 4);

    // Alice's undo of `nullable` is NOT stale (nullable_ver is still 1).
    harness
        .submit(
            alice,
            nullable_inverse,
            vec![col_precond(
                email_col,
                engine::fields::NULLABLE,
                nullable_ver,
            )],
        )
        .expect("non-stale nullable undo submits");
    let r = harness.run_until_idle(500);
    assert_eq!(r.wire_errors, 0);
    assert_eq!(harness.room_revision(), 5);

    let col = &harness.room().diagram().entities[&users].column_data[&email_col];
    assert!(!col.nullable, "alice's nullable edit was undone cleanly");
    assert_eq!(
        col.comment.as_deref(),
        Some("verified contact address"),
        "bob's comment on the same column remained intact"
    );
    assert_eq!(col.name, "primary_email");
    assert_all_clients_converged(&harness, &[alice, bob]);
}

/// 4. Slow subscriber eviction & resync: overflowing a subscriber's outbox
///    evicts it with `CloseReason::SlowSubscriber`, delivers `ResyncRequired`
///    and a snapshot, and a subsequent reconnect replays the post-eviction tail
///    back to the room's exact revision and `canonical_hash()`.
#[test]
fn slow_subscriber_eviction_and_resync_via_snapshot_plus_tail_replay() {
    let config = RoomConfig {
        max_outbox_per_session: 6,
        replay_log_capacity: 64,
        ..RoomConfig::default()
    };
    let mut harness = LocalRoomHarness::with_test_reducers(
        fixture_diagram(),
        config,
        14_004,
        WireMode::RoundTrip,
    );
    let fast = harness.add_client("fast");
    let slow = harness.add_client("slow");
    let init = harness.run_until_idle(1_000);
    assert_eq!(init.wire_errors, 0);
    assert!(harness.client_is_open(fast));
    assert!(harness.client_is_open(slow));

    let slow_initial_sid = harness.client(slow).session_id().expect("slow has session");
    harness.clear_events(fast);
    harness.clear_events(slow);

    // Pause draining `slow`'s room-side outbox to simulate a stalled socket.
    harness.set_outbox_paused(slow, true);

    let users = users_id();
    let email_col = users_email_id();

    // Commit 7 edits from `fast`: edits 1..=6 fill `slow`'s outbox (bound 6),
    // and edit 7 overflows it, triggering eviction + ResyncRequired + Snapshot(rev 7).
    for rev in 1..=7usize {
        harness
            .submit(
                fast,
                vec![
                    move_op(vec![(users, rev as i64 * 160, rev as i64 * 80)]),
                    update_col_comment_op(users, email_col, Some(&format!("rev-{rev}"))),
                ],
                vec![],
            )
            .expect("fast submits");
        let r = harness.run_until_idle(500);
        assert_eq!(r.wire_errors, 0);
    }

    assert_eq!(harness.room_revision(), 7);
    assert_eq!(harness.client(fast).confirmed_revision(), 7);
    assert_eq!(
        harness.client(slow).confirmed_revision(),
        0,
        "slow client has not received anything while stalled"
    );

    // Verify room flagged `slow` as evicted for slow-subscriber overflow and
    // replaced its stale backlog with exactly [ResyncRequired, Snapshot].
    let slow_info = harness
        .room()
        .session_info(slow_initial_sid)
        .expect("room tracks closed session info");
    assert_eq!(
        slow_info.state,
        RoomSessionState::Closed(CloseReason::SlowSubscriber),
        "room must evict slow subscriber with CloseReason::SlowSubscriber"
    );
    assert_eq!(
        harness.room().outbox_len(slow_initial_sid),
        2,
        "eviction clears stale backlog and queues ResyncRequired + Snapshot"
    );
    assert!(
        harness.events(fast).iter().any(|ev| matches!(
            ev,
            ClientEvent::PresenceDeparted { session } if *session == slow_initial_sid
        )),
        "eviction must broadcast slow subscriber's presence departure to fast peers"
    );

    // While `slow` is still stalled/evicted, `fast` commits 3 MORE edits
    // (revs 8, 9, 10) — completely unblocked — creating a replay tail beyond
    // the rev 7 eviction snapshot.
    for rev in 8..=10usize {
        harness
            .submit(
                fast,
                vec![update_col_comment_op(
                    users,
                    email_col,
                    Some(&format!("tail-rev-{rev}")),
                )],
                vec![],
            )
            .expect("fast remains unblocked after slow eviction");
        let r = harness.run_until_idle(500);
        assert_eq!(r.wire_errors, 0);
    }
    assert_eq!(harness.room_revision(), 10);

    // Step 1 of recovery: unblock `slow`'s socket so ResyncRequired + Snapshot(7) arrive.
    harness.set_outbox_paused(slow, false);
    let r = harness.run_until_idle(1_000);
    assert_eq!(r.wire_errors, 0);

    assert!(
        harness.events(slow).iter().any(|ev| matches!(
            ev,
            ClientEvent::ResyncRequired { revision: 7, reason }
                if reason.contains("slow subscriber")
        )),
        "slow client must observe ResyncRequired(rev=7): {:?}",
        harness.events(slow)
    );
    assert!(
        harness
            .events(slow)
            .iter()
            .any(|ev| matches!(ev, ClientEvent::SnapshotApplied { revision: 7 })),
        "slow client must apply eviction snapshot at rev 7"
    );
    assert_eq!(
        harness.client(slow).confirmed_revision(),
        7,
        "snapshot advanced slow client to rev 7"
    );

    // Step 2 of recovery: reconnect `slow` from rev 7. Because the replay log
    // covers 7..=10, the room serves tail replay (revs 8, 9, 10) without
    // sending another snapshot.
    harness.clear_events(slow);
    harness.reconnect(slow);
    let r = harness.run_until_idle(1_000);
    assert_eq!(r.wire_errors, 0);

    assert!(
        harness.events(slow).iter().any(|ev| matches!(
            ev,
            ClientEvent::SessionOpen {
                snapshot_required: false,
                revision: 10,
                ..
            }
        )),
        "reconnect after snapshot must resume via tail replay without a second snapshot: {:?}",
        harness.events(slow)
    );
    assert!(
        !harness
            .events(slow)
            .iter()
            .any(|ev| matches!(ev, ClientEvent::SnapshotApplied { .. })),
        "tail replay must not trigger a redundant snapshot"
    );
    let replayed_revs: Vec<u64> = harness
        .events(slow)
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::BatchCommitted { revision, .. } => Some(*revision),
            _ => None,
        })
        .collect();
    assert_eq!(replayed_revs, vec![8, 9, 10], "exact tail replay 8..=10");

    assert_all_clients_converged(&harness, &[fast, slow]);

    // Recovered client can immediately submit new edits that propagate back.
    harness
        .submit(
            slow,
            vec![rename_op(orders_id(), "recovered_orders")],
            vec![],
        )
        .expect("recovered client can submit");
    let r = harness.run_until_idle(500);
    assert_eq!(r.wire_errors, 0);
    assert_eq!(harness.room_revision(), 11);
    assert_all_clients_converged(&harness, &[fast, slow]);
}

/// 5. Presence TTL expiry & cursor isolation: verify departed clients, idle
///    connected clients (room-side presence TTL), and lost-departure clients
///    (client-side local TTL) all expire cleanly without ever incrementing
///    document revision or changing `canonical_hash()`.
#[test]
fn presence_ttl_expiry_and_cursor_isolation() {
    let config = RoomConfig {
        // Expire idle presence after 10 s while keeping heartbeating sessions
        // alive for 45 s so we can test presence TTL independently of session timeout.
        presence_ttl_ms: 10_000,
        heartbeat_timeout_ms: 45_000,
        ..RoomConfig::default()
    };
    let mut harness = LocalRoomHarness::with_test_reducers(
        fixture_diagram(),
        config,
        14_005,
        WireMode::RoundTrip,
    );
    let active = harness.add_client("active");
    let idle = harness.add_client("idle");
    let departing = harness.add_client("departing");
    let init = harness.run_until_idle(1_000);
    assert_eq!(init.wire_errors, 0);

    // Commit one baseline edit so we test against a non-zero revision.
    harness
        .submit(active, vec![rename_op(users_id(), "members")], vec![])
        .expect("baseline edit");
    harness.run_until_idle(500);
    let baseline_rev = harness.room_revision();
    let baseline_hash = canonical_hash(harness.room().diagram());
    assert_eq!(baseline_rev, 1);

    let active_sid = harness.client(active).session_id().unwrap();
    let idle_sid = harness.client(idle).session_id().unwrap();
    let departing_sid = harness.client(departing).session_id().unwrap();

    // All three publish visible cursors and a drag preview.
    harness.send_cursor(active, 1000, 1000, true);
    harness.send_cursor(idle, 2000, 2000, true);
    harness.send_cursor(departing, 3000, 3000, true);
    harness.send_drag_preview(
        idle,
        Some(engine::EntityPosition {
            entity: users_id(),
            position: Point {
                x: LogicalPx(4444),
                y: LogicalPx(5555),
            },
        }),
    );
    harness.run_until_idle(500);

    assert_eq!(
        harness
            .client(active)
            .remote_presence()
            .get(idle_sid)
            .and_then(|p| p.cursor()),
        Some(Point {
            x: LogicalPx(2000),
            y: LogicalPx(2000),
        })
    );
    assert_eq!(
        harness
            .client(active)
            .remote_presence()
            .get(departing_sid)
            .and_then(|p| p.cursor()),
        Some(Point {
            x: LogicalPx(3000),
            y: LogicalPx(3000),
        })
    );
    assert_eq!(harness.room_revision(), baseline_rev);
    assert_eq!(canonical_hash(harness.room().diagram()), baseline_hash);

    // Case A: Explicit departure cleans up cursor immediately without touching the document.
    harness.clear_events(active);
    harness.disconnect(departing);
    harness.run_until_idle(500);

    assert!(harness.room().presence(departing_sid).is_none());
    assert!(
        harness
            .client(active)
            .remote_presence()
            .get(departing_sid)
            .is_none(),
        "departed cursor must be removed from peers"
    );
    assert!(harness.events(active).iter().any(|ev| matches!(
        ev,
        ClientEvent::PresenceDeparted { session } if *session == departing_sid
    )));
    assert_eq!(harness.room_revision(), baseline_rev);
    assert_eq!(canonical_hash(harness.room().diagram()), baseline_hash);

    // Case B: Idle client stays connected (heartbeating) but stops sending
    // presence for > presence_ttl_ms (10 s). Its cursor must expire room-side
    // and vanish from `active` while `idle` remains open.
    harness.clear_events(active);
    for step in 1..=6i64 {
        harness.advance_time(2_000);
        // Keep `active`'s cursor fresh so only `idle` expires.
        harness.send_cursor(active, 1000 + step * 320, 1000, true);
        harness.run_until_idle(200);
    }

    assert!(
        harness.client_is_open(idle),
        "idle client must remain connected while only its presence expired"
    );
    assert_eq!(harness.room().open_session_count(), 2);
    assert!(
        harness.room().presence(idle_sid).is_none(),
        "room must expire idle presence past presence_ttl_ms"
    );
    assert!(
        harness.room().presence(active_sid).is_some(),
        "active client's refreshed presence must stay alive"
    );
    assert!(
        harness
            .client(active)
            .remote_presence()
            .get(idle_sid)
            .is_none(),
        "active client must clear expired idle cursor"
    );
    assert!(harness.events(active).iter().any(|ev| matches!(
        ev,
        ClientEvent::PresenceDeparted { session } if *session == idle_sid
    )));
    assert_eq!(harness.room_revision(), baseline_rev);
    assert_eq!(canonical_hash(harness.room().diagram()), baseline_hash);

    // Case C: Client-side local TTL expiry when a departure notification is
    // dropped on the network.
    let ghost = harness.add_client("ghost");
    harness.run_until_idle(500);
    let ghost_sid = harness.client(ghost).session_id().unwrap();
    harness.send_cursor(ghost, 6000, 7000, true);
    harness.run_until_idle(500);
    assert!(
        harness
            .client(active)
            .remote_presence()
            .get(ghost_sid)
            .is_some()
    );

    // Drop the departure packet heading to `active` by blackholing `active`
    // briefly while `ghost` disconnects.
    harness.set_link(active, link(5, 1.0, false));
    harness.disconnect(ghost);
    harness.run_until_idle(500);
    harness.set_link(active, link(5, 0.0, false));
    assert!(
        harness
            .client(active)
            .remote_presence()
            .get(ghost_sid)
            .is_some(),
        "active missed the dropped departure event"
    );

    // Advance past client-side REMOTE_PRESENCE_TTL_MS (45 s) in 5 s steps so
    // heartbeats keep `active` and `idle` connected.
    harness.clear_events(active);
    for _ in 0..10 {
        harness.advance_time(5_000);
        harness.run_until_idle(200);
    }

    assert!(
        harness
            .client(active)
            .remote_presence()
            .get(ghost_sid)
            .is_none(),
        "client-side TTL sweep must evict stale remote cursor even if departure was lost"
    );
    assert!(harness.events(active).iter().any(|ev| matches!(
        ev,
        ClientEvent::PresenceExpired { session } if *session == ghost_sid
    )));

    // Cursor isolation guarantee: revision & canonical hash never moved once.
    assert_eq!(harness.room_revision(), baseline_rev);
    assert_eq!(canonical_hash(harness.room().diagram()), baseline_hash);
    assert_all_clients_converged(&harness, &[active, idle]);
}
