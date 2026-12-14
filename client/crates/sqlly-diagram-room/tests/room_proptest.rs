//! Property tests for the room: with zero link loss, any interleaving of
//! valid batches converges every session's commit stream to the same
//! revision sequence, and dedupe keeps retried batches idempotent.

mod support;

use proptest::prelude::*;
use sqlly_diagram_model::EntityId;
use sqlly_diagram_protocol::wire::server_envelope::Body as ServerBody;
use sqlly_diagram_room::config::RoomConfig;
use sqlly_diagram_room::room::RoomOutput;
use support::*;

fn commits(outputs: &[RoomOutput]) -> Vec<u64> {
    outputs
        .iter()
        .filter_map(|output| match output {
            RoomOutput::Envelope(env) => match &env.body {
                Some(ServerBody::Commit(batch)) => Some(batch.revision),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Strategy: 2–6 batches, each renaming one of the two entities to a unique
/// name (duplicate names reject — also a fine path, but the property here is
/// convergence, so keep every batch valid).
fn batch_plan() -> impl Strategy<Value = Vec<(usize, u8)>> {
    proptest::collection::vec((0usize..2, 0u8..200), 1..=6)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn any_interleaving_converges_all_sessions(plan in batch_plan()) {
        let mut room = test_room(RoomConfig::default());
        let ana = join(&mut room, 10, "ana", 0);
        let _ = room.take_outbox(ana.session);
        let bob = join(&mut room, 20, "bob", 0);
        // Both queues: ana + bob joined events for the other.
        let _ = room.take_outbox(ana.session);
        let _ = room.take_outbox(bob.session);

        let entities = [EntityId::new(uuid(3)), EntityId::new(uuid(4))];
        let mut revision = 0u64;

        for ((entity_index, rename_n), command_n) in plan.iter().zip(300u128..) {
            let name = format!("entity_{rename_n}_{command_n}");
            submit_engine_batch(
                &mut room,
                ana.session,
                rename_batch(ana.actor, command_n, entities[*entity_index], &name, revision),
                1000,
            );
            revision += 1;
            // Drain ana so her outbox stays under the bound.
            let ana_out = room.take_outbox(ana.session);
            prop_assert_eq!(commits(&ana_out), vec![revision]);
            let bob_out = room.take_outbox(bob.session);
            prop_assert_eq!(commits(&bob_out), vec![revision], "bob sees every commit in order");
            prop_assert_eq!(room.revision(), revision);
        }
    }

    #[test]
    fn retried_batches_never_change_the_revision(plan in batch_plan()) {
        let mut room = test_room(RoomConfig::default());
        let ana = join(&mut room, 10, "ana", 0);
        let _ = room.take_outbox(ana.session);

        let entities = [EntityId::new(uuid(3)), EntityId::new(uuid(4))];
        let mut revision = 0u64;
        let mut submitted: Vec<_> = Vec::new();

        for ((entity_index, rename_n), command_n) in plan.iter().zip(300u128..) {
            let batch = rename_batch(ana.actor, command_n, entities[*entity_index], &format!("e{rename_n}_{command_n}"), revision);
            submit_engine_batch(&mut room, ana.session, batch.clone(), 1000);
            submitted.push(batch);
            revision += 1;
            let _ = room.take_outbox(ana.session);
        }

        // Replay every submitted batch verbatim (same actor + command ids):
        // the room must serve cached results and never bump the revision.
        for batch in submitted {
            submit_engine_batch(&mut room, ana.session, batch, 2000);
        }
        prop_assert_eq!(room.revision(), revision, "retries are idempotent");
    }
}
