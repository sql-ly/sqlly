//! Property: with zero link loss, any interleaving (and any reordering the
//! links produce) converges every client's confirmed document to the room's
//! authoritative state.

mod support;

use proptest::prelude::*;
use sqlly_diagram_room::RoomConfig;
use sqlly_diagram_transport_local::{LocalRoomHarness, WireMode};
use support::*;

/// Submits: (client index, rename number, move x). Renames are unique per
/// command so nothing rejects.
fn plan_strategy() -> impl Strategy<Value = Vec<(u8, u8, i64)>> {
    proptest::collection::vec((0u8..2, 0u8..100, 0i64..4000), 1..=8)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn any_interleaving_converges_all_clients(plan in plan_strategy()) {
        let mut harness = LocalRoomHarness::with_test_reducers(
            fixture_diagram(),
            RoomConfig::default(),
            7,
            WireMode::RoundTrip,
        );
        let _ana = harness.add_client("ana");
        let _bob = harness.add_client("bob");
        harness.run_until_idle(1_000);

        let mut now = harness.now();
        let batch_count = plan.len();
        for (client, rename_n, move_x) in plan {
            now += 10;
            harness.advance_to(now);
            match client {
                0 => {
                    harness.submit(0, vec![
                        rename_op(users_id(), &format!("people_{rename_n}")),
                        move_op(vec![(users_id(), move_x, 0)]),
                    ], vec![]).unwrap();
                }
                _ => {
                    harness.submit(1, vec![
                        rename_op(orders_id(), &format!("purchases_{rename_n}")),
                        move_op(vec![(orders_id(), move_x, 0)]),
                    ], vec![]).unwrap();
                }
            }
        }
        harness.run_until_idle(10_000);

        let revision = harness.room_revision();
        prop_assert_eq!(revision, batch_count as u64, "one revision per batch");
        for client in 0..2 {
            prop_assert_eq!(harness.client(client).confirmed_revision(), revision);
            prop_assert!(
                harness.client(client).pending().is_empty(),
                "every intent resolved"
            );
        }
        // Both clients' confirmed documents match the room's exactly.
        for client in 0..2 {
            prop_assert_eq!(harness.client(client).confirmed(), harness.room().diagram());
            prop_assert_eq!(harness.client(client).optimistic(), harness.room().diagram());
        }
    }
}
