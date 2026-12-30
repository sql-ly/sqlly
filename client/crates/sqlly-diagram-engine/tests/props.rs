//! Reducer property tests (Spec §14: "random valid operations preserve
//! invariants; failed batches atomic; inverse round trip; deterministic
//! hash; fuzz malformed batches").
//!
//! Randomness comes from proptest; everything else is deterministic. The
//! [`World`] renderer in `support` turns random script instructions into
//! batches that are valid against a shadow of the head state — so accepted
//! batches are the *random valid operations* case, and the junk strategies
//! below are the *malformed batches* case.

mod support;

use support::*;

use proptest::prelude::*;
use sqlly_diagram_engine::{
    AreaChange, CommandBatch, ConstraintChange, DocumentHead, EntityPosition, HeadSnapshot,
    IndexChange, NoteChange, ObjectId, Operation, Precondition, PresentationChange, TypeChange,
    operation_objects,
};
use sqlly_diagram_model::document::{ConstraintKind, Diagram, DisplayMode, NoteAnchor};
use sqlly_diagram_model::{CommandId, Severity, validate};

fn batch(command: u128, base_revision: u64, operations: Vec<Operation>) -> CommandBatch {
    CommandBatch {
        diagram_id: diagram_id(1),
        command_id: CommandId::from(uid(command)),
        actor: sqlly_diagram_model::ActorId::from(uid(3)),
        base_revision,
        operations,
        preconditions: Vec::new(),
    }
}

/// Applies a script without undo/redo cycles: the committed-state baseline.
fn apply_only(script: &[ScriptOp]) -> DocumentHead {
    let mut world = World::new();
    let mut room = DocumentHead::new(base_diagram());
    for (step, instruction) in script.iter().enumerate() {
        let rendered = world.render(instruction);
        if rendered.operations.is_empty() {
            continue;
        }
        let payload = batch(10_000 + step as u128, room.revision(), rendered.operations);
        room.submit(&payload).unwrap_or_else(|error| {
            panic!("script step {step} ({instruction:?}) must apply: {error:?}")
        });
    }
    room
}

/// A snapshot at an arbitrary revision, rebuilt by applying the script up to
/// that revision (no undo/redo noise).
fn snapshot_at(script: &[ScriptOp], cut: u64) -> HeadSnapshot {
    let mut world = World::new();
    let mut room = DocumentHead::new(base_diagram());
    for (step, instruction) in script.iter().enumerate() {
        if room.revision() >= cut {
            break;
        }
        let rendered = world.render(instruction);
        if rendered.operations.is_empty() {
            continue;
        }
        let payload = batch(10_000 + step as u128, room.revision(), rendered.operations);
        room.submit(&payload)
            .unwrap_or_else(|error| panic!("script step {step} must apply: {error:?}"));
    }
    room.snapshot()
}

fn assert_committed_state_is_valid(diagram: &Diagram) {
    let errors: Vec<_> = validate(diagram)
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "committed state must be error-free: {errors:?}"
    );
}

/// Undo preconditions pin the whole-object version of every object the undo
/// batch touches (plus the diagram itself).
fn undo_preconditions(room: &DocumentHead, operations: &[Operation]) -> Vec<Precondition> {
    let mut objects: Vec<ObjectId> = operation_objects(operations);
    objects.push(object_id(1));
    room.preconditions_for(&objects)
}

/// Asserts nothing references `removed` (or anything else that is gone).
fn assert_no_dangling(diagram: &Diagram, removed: sqlly_diagram_model::EntityId) {
    assert!(!diagram.entities.contains_key(&removed));
    for relationship in diagram.relationships.values() {
        assert!(
            diagram.entities.contains_key(&relationship.source_entity),
            "relationship {} dangles on the source",
            relationship.id
        );
        assert!(
            diagram.entities.contains_key(&relationship.target_entity),
            "relationship {} dangles on the target",
            relationship.id
        );
        let source = &diagram.entities[&relationship.source_entity];
        let target = &diagram.entities[&relationship.target_entity];
        for (source_column, target_column) in &relationship.column_pairs {
            assert!(source.column_data.contains_key(source_column));
            assert!(target.column_data.contains_key(target_column));
        }
    }
    for note in diagram.notes.values() {
        match note.anchor {
            None => {}
            Some(NoteAnchor::Entity(entity)) => {
                assert!(diagram.entities.contains_key(&entity))
            }
            Some(NoteAnchor::Column(entity, column)) => {
                assert!(diagram.entities[&entity].column_data.contains_key(&column))
            }
        }
    }
    for area in diagram.areas.values() {
        for member in &area.members {
            assert!(
                diagram.entities.contains_key(member),
                "area {} lists a removed member",
                area.id
            );
        }
        if let Some(parent) = area.parent {
            assert!(diagram.areas.contains_key(&parent));
        }
    }
    for entity in diagram.entities.values() {
        for constraint in entity.constraints.values() {
            for column in &constraint.columns {
                assert!(entity.column_data.contains_key(column));
            }
            if let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                ..
            } = &constraint.kind
            {
                assert!(
                    diagram.entities.contains_key(ref_entity),
                    "constraint {} dangles on its FK target",
                    constraint.id
                );
                let target = &diagram.entities[ref_entity];
                for column in ref_columns {
                    assert!(target.column_data.contains_key(column));
                }
            }
        }
        for index in entity.indexes.values() {
            for key in &index.keys {
                if let Some(column) = key.column {
                    assert!(entity.column_data.contains_key(&column));
                }
            }
            for column in &index.includes {
                assert!(entity.column_data.contains_key(column));
            }
        }
    }
}

fn script_op() -> BoxedStrategy<ScriptOp> {
    prop_oneof![
        3 => (0u8..3).prop_map(|slot| ScriptOp::CreateEntity { slot }),
        3 => (0u8..3, 0u8..3).prop_map(|(slot, name_index)| ScriptOp::RenameEntity { slot, name_index }),
        2 => (0u8..3, any::<bool>()).prop_map(|(slot, cascade)| ScriptOp::DeleteEntity { slot, cascade }),
        4 => (0u8..3, 0u8..4, proptest::option::of(0u8..4))
            .prop_map(|(slot, column, after)| ScriptOp::InsertColumn { slot, column, after }),
        4 => (0u8..3, 0u8..4, 0u8..8)
            .prop_map(|(slot, column, kind)| ScriptOp::UpdateColumnPatch { slot, column, kind }),
        2 => (0u8..3, 0u8..4, any::<bool>())
            .prop_map(|(slot, column, cascade)| ScriptOp::DeleteColumn { slot, column, cascade }),
        4 => (0u8..3, -1500i16..1500, -1500i16..1500)
            .prop_map(|(slot, x, y)| ScriptOp::Move { slot, x, y }),
        3 => (0u8..3, 0u8..3, 0u8..3)
            .prop_map(|(slot, from, to)| ScriptOp::CreateRelationship { slot, from, to }),
        2 => (0u8..3).prop_map(|slot| ScriptOp::UpdateRelationship { slot }),
        2 => (0u8..3).prop_map(|slot| ScriptOp::DeleteRelationship { slot }),
        2 => (0u8..3, 0u8..2).prop_map(|(slot, index)| ScriptOp::SetIndex { slot, index }),
        1 => (0u8..3, 0u8..2).prop_map(|(slot, index)| ScriptOp::SetIndexRemove { slot, index }),
        2 => (0u8..3, 0u8..2).prop_map(|(slot, constraint)| ScriptOp::SetConstraintPk { slot, constraint }),
        2 => (0u8..3, 0u8..2, 0u8..3)
            .prop_map(|(slot, constraint, target)| ScriptOp::SetConstraintFk { slot, constraint, target }),
        1 => (0u8..3, 0u8..2)
            .prop_map(|(slot, constraint)| ScriptOp::SetConstraintRemove { slot, constraint }),
        1 => (0u8..2).prop_map(|slot| ScriptOp::SetType { slot }),
        1 => (0u8..2).prop_map(|slot| ScriptOp::SetTypeRemove { slot }),
        1 => (0u8..2).prop_map(|slot| ScriptOp::SetArea { slot }),
        1 => (0u8..2).prop_map(|slot| ScriptOp::SetAreaRemove { slot }),
        1 => (0u8..2).prop_map(|slot| ScriptOp::SetNote { slot }),
        1 => (0u8..2).prop_map(|slot| ScriptOp::SetNoteRemove { slot }),
        1 => (0u8..4).prop_map(|name_index| ScriptOp::RenameDiagram { name_index }),
    ]
    .boxed()
}

/// The full walk: every rendered batch applies, keeps invariants, undoes
/// exactly and redoes exactly.
#[test]
fn a_fixed_script_walks_the_whole_vocabulary() {
    let script: Vec<ScriptOp> = vec![
        ScriptOp::CreateEntity { slot: 0 },
        ScriptOp::CreateEntity { slot: 1 },
        ScriptOp::InsertColumn {
            slot: 0,
            column: 0,
            after: None,
        },
        ScriptOp::InsertColumn {
            slot: 1,
            column: 0,
            after: None,
        },
        ScriptOp::InsertColumn {
            slot: 0,
            column: 1,
            after: Some(0),
        },
        ScriptOp::CreateRelationship {
            slot: 0,
            from: 1,
            to: 0,
        },
        ScriptOp::SetIndex { slot: 0, index: 0 },
        ScriptOp::SetConstraintPk {
            slot: 0,
            constraint: 0,
        },
        ScriptOp::SetConstraintFk {
            slot: 1,
            constraint: 0,
            target: 0,
        },
        ScriptOp::SetArea { slot: 0 },
        ScriptOp::SetNote { slot: 0 },
        ScriptOp::SetType { slot: 0 },
        ScriptOp::RenameEntity {
            slot: 0,
            name_index: 2,
        },
        ScriptOp::UpdateColumnPatch {
            slot: 0,
            column: 0,
            kind: 1,
        },
        ScriptOp::Move {
            slot: 0,
            x: 40,
            y: -80,
        },
        ScriptOp::RenameDiagram { name_index: 1 },
        ScriptOp::DeleteColumn {
            slot: 0,
            column: 1,
            cascade: true,
        },
        ScriptOp::DeleteEntity {
            slot: 0,
            cascade: true,
        },
    ];
    walk_script(&script);
}

/// The column another table's foreign key points to, which has no other use.
#[test]
fn a_column_with_a_foreign_key_to_it_only_goes_with_a_cascade() {
    for cascade in [false, true] {
        let column = |slot, column| ScriptOp::InsertColumn {
            slot,
            column,
            after: None,
        };
        walk_script(&[
            ScriptOp::CreateEntity { slot: 2 },
            column(2, 0),
            ScriptOp::CreateEntity { slot: 1 },
            column(1, 1),
            ScriptOp::SetConstraintFk {
                slot: 2,
                constraint: 0,
                target: 1,
            },
            ScriptOp::DeleteColumn {
                slot: 1,
                column: 1,
                cascade,
            },
            ScriptOp::SetConstraintRemove {
                slot: 2,
                constraint: 0,
            },
        ]);
    }
}

fn walk_script(script: &[ScriptOp]) {
    let mut world = World::new();
    let mut room = DocumentHead::new(base_diagram());
    let mut command = 20_000u128;

    for (step, instruction) in script.iter().enumerate() {
        let rendered = world.render(instruction);
        if rendered.operations.is_empty() {
            continue;
        }
        let pre_batch = room.snapshot();
        let applied = {
            let payload = batch(command, room.revision(), rendered.operations.clone());
            room.submit(&payload).unwrap_or_else(|error| {
                panic!("script step {step} ({instruction:?}) must apply: {error:?}")
            })
        };
        command += 1;

        // Invariants: revision chain, event hash, error-free state, no
        // cascade markers in committed events.
        assert_eq!(applied.revision, pre_batch.revision + 1);
        assert_eq!(applied.state_hash(), room.state_hash());
        assert_committed_state_is_valid(room.diagram());
        for operation in applied.event().operations.clone() {
            if let Operation::DeleteEntity { cascade, .. } = operation {
                assert!(!cascade, "committed events are cascade-free");
            }
        }

        if !rendered.invertible {
            continue;
        }

        // Undo as a new batch, pinned at the committed result.
        let undo = CommandBatch {
            preconditions: undo_preconditions(&room, &applied.inverse),
            ..batch(command, room.revision(), applied.inverse.clone())
        };
        room.submit(&undo).unwrap_or_else(|error| {
            panic!(
                "undo of step {step} ({instruction:?}) must apply: {error:?}; forward ops: {:?}",
                rendered.operations
            )
        });
        command += 1;
        assert_eq!(
            room.diagram(),
            &pre_batch.diagram,
            "undo of step {step} ({instruction:?}) must restore the prior state exactly; forward ops: {:?}",
            rendered.operations
        );
        assert_eq!(room.state_hash(), pre_batch.state_hash);

        // Redo resubmits the original operations; the state converges back.
        let redo = CommandBatch {
            preconditions: undo_preconditions(&room, &rendered.operations),
            ..batch(command, room.revision(), rendered.operations.clone())
        };
        let redone = room.submit(&redo).unwrap_or_else(|error| {
            panic!("redo of step {step} ({instruction:?}) must apply: {error:?}")
        });
        command += 1;
        assert_eq!(redone.diagram, applied.diagram, "redo must converge");
        assert_eq!(redone.state_hash(), applied.state_hash());
    }
}

/// Malformed batch ingredients: operations over random (usually absent)
/// object IDs.
fn junk_operation() -> BoxedStrategy<Operation> {
    prop_oneof![
        3 => any::<u32>()
            .prop_map(|n| Operation::RenameEntity { id: entity_id(u128::from(n)), name: format!("junk{n}") }),
        3 => any::<u32>()
            .prop_map(|n| Operation::DeleteEntity { id: entity_id(u128::from(n)), cascade: n % 2 == 0 }),
        3 => (any::<u32>(), any::<i16>())
            .prop_map(|(n, x)| Operation::MoveEntities(vec![EntityPosition {
                entity: entity_id(u128::from(n)),
                position: point(i64::from(x), 0),
            }])),
        2 => any::<u32>().prop_map(|n| Operation::DeleteRelationship(relationship_id(u128::from(n)))),
        2 => (any::<u32>(), any::<u32>())
            .prop_map(|(n, m)| Operation::SetIndex(IndexChange::Remove {
                entity: entity_id(u128::from(n)),
                id: index_id(u128::from(m)),
            })),
        2 => (any::<u32>(), any::<u32>())
            .prop_map(|(n, m)| Operation::SetConstraint(ConstraintChange::Remove {
                entity: entity_id(u128::from(n)),
                id: constraint_id(u128::from(m)),
            })),
        2 => any::<u32>().prop_map(|n| Operation::SetCustomType(TypeChange::Remove(type_id(u128::from(n))))),
        2 => any::<u32>().prop_map(|n| Operation::SetArea(AreaChange::Remove(area_id(u128::from(n))))),
        2 => any::<u32>().prop_map(|n| Operation::SetNote(NoteChange::Remove(note_id(u128::from(n))))),
        2 => any::<u32>().prop_map(|n| Operation::RenameDiagram(format!("junk{n}"))),
        2 => (any::<u32>(), any::<u32>())
            .prop_map(|(n, m)| Operation::InsertColumn {
                entity: entity_id(u128::from(n)),
                column: column(column_id(u128::from(m)), "junk", 0),
                after: None,
            }),
        1 => any::<u32>().prop_map(|n| Operation::UpdateColumn {
            entity: entity_id(u128::from(n)),
            id: column_id(u128::from(n)),
            patch: sqlly_diagram_engine::ColumnPatch {
                set_fields: vec![sqlly_diagram_engine::ColumnField::Name],
                name: Some("junk".into()),
                ..Default::default()
            },
        }),
    ]
    .boxed()
}

/// A connected fixture for cascade-completeness checks: entities, two columns
/// each, a composite foreign key, an index, an anchored note and an area.
///
/// Column slots: customers 0x40/0x41, orders 0x42/0x43, line_items 0x44/0x45.
fn connected_room() -> DocumentHead {
    let mut room = DocumentHead::new(base_diagram());
    let mut command = 40_000u128;
    let mut submit = |room: &mut DocumentHead, operations: Vec<Operation>| {
        command += 1;
        let payload = batch(command, room.revision(), operations);
        room.submit(&payload).expect("fixture batch applies");
    };

    for (slot, name) in [
        (0x10u128, "customers"),
        (0x12, "orders"),
        (0x14, "line_items"),
    ] {
        submit(
            &mut room,
            vec![
                Operation::CreateEntity(entity(entity_id(slot), name)),
                move_op(entity_id(slot), 100, 100),
                Operation::SetPresentation(PresentationChange {
                    display_modes: [(entity_id(slot), DisplayMode::Expanded)]
                        .into_iter()
                        .collect(),
                    ..PresentationChange::default()
                }),
            ],
        );
        for column_slot in [0x30u128 + slot, 0x31 + slot] {
            submit(
                &mut room,
                vec![Operation::InsertColumn {
                    entity: entity_id(slot),
                    column: column(column_id(column_slot), &format!("c{column_slot}"), 0),
                    after: None,
                }],
            );
        }
    }

    // Composite FK: line_items(0x44, 0x45) -> orders(0x42, 0x43).
    submit(
        &mut room,
        vec![
            Operation::CreateRelationship(sqlly_diagram_model::Relationship {
                column_pairs: vec![
                    (column_id(0x44), column_id(0x42)),
                    (column_id(0x45), column_id(0x43)),
                ],
                ..relationship(
                    relationship_id(0x40),
                    entity_id(0x14),
                    column_id(0x44),
                    entity_id(0x12),
                    column_id(0x42),
                )
            }),
            Operation::SetIndex(IndexChange::Set {
                entity: entity_id(0x12),
                index: index(index_id(0x60), "orders_idx", column_id(0x42)),
            }),
            Operation::SetNote(NoteChange::Set(note(
                note_id(0x90),
                "anchored",
                Some(NoteAnchor::Column(entity_id(0x14), column_id(0x44))),
            ))),
            Operation::SetArea(AreaChange::Set(area(
                area_id(0x80),
                "billing",
                vec![entity_id(0x12), entity_id(0x14)],
            ))),
        ],
    );
    room
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn random_valid_scripts_preserve_invariants_and_invert(
        script in proptest::collection::vec(script_op(), 0..40),
    ) {
        walk_script(&script);
    }

    #[test]
    fn the_same_script_builds_identical_heads_twice(
        script in proptest::collection::vec(script_op(), 0..40),
    ) {
        let first = apply_only(&script);
        let second = apply_only(&script);
        assert_eq!(first.revision(), second.revision());
        assert_eq!(first.diagram(), second.diagram());
        assert_eq!(first.state_hash(), second.state_hash());
        assert_eq!(first.versions(), second.versions());
    }

    #[test]
    fn snapshot_plus_tail_replays_to_the_same_head(
        script in proptest::collection::vec(script_op(), 0..40),
    ) {
        let room = apply_only(&script);
        let cut = room.revision() / 2;
        let snapshot = snapshot_at(&script, cut);
        let tail: Vec<_> = room.events_after(cut).to_vec();
        let rebuilt = DocumentHead::replay(snapshot, tail)
            .unwrap_or_else(|error| panic!("replay must succeed: {error:?}"));
        assert_eq!(rebuilt.diagram(), room.diagram());
        assert_eq!(rebuilt.state_hash(), room.state_hash());
        assert_eq!(rebuilt.versions(), room.versions());
        assert_eq!(rebuilt.revision(), room.revision());
    }

    #[test]
    fn malformed_batches_never_leave_partial_state(
        junk in proptest::collection::vec(junk_operation(), 1..8),
    ) {
        let mut room = DocumentHead::new(base_diagram());
        for (step, operation) in junk.iter().enumerate() {
            let before = room.snapshot();
            let payload = batch(30_000 + step as u128, room.revision(), vec![operation.clone()]);
            match room.submit(&payload) {
                Ok(applied) => {
                    assert_eq!(applied.revision, before.revision + 1);
                    assert_eq!(applied.state_hash(), room.state_hash());
                    assert_committed_state_is_valid(room.diagram());
                }
                Err(error) => {
                    assert_eq!(room.snapshot(), before, "failed batches change nothing ({error:?})");
                }
            }
        }
    }

    #[test]
    fn cascading_entity_deletes_are_complete_and_invertible(pick in 0u8..5) {
        let mut room = connected_room();
        let entities: Vec<_> = room.diagram().entities.keys().copied().collect();
        let target = entities[usize::from(pick) % entities.len()];
        let pre_delete = room.diagram().clone();
        let pre_hash = room.state_hash();

        let payload = batch(
            60_000,
            room.revision(),
            vec![Operation::DeleteEntity { id: target, cascade: true }],
        );
        let applied = room
            .submit(&payload)
            .unwrap_or_else(|error| panic!("cascade delete must apply: {error:?}"));

        assert_no_dangling(room.diagram(), target);
        assert_committed_state_is_valid(room.diagram());
        for operation in applied.event().operations.clone() {
            if let Operation::DeleteEntity { cascade, .. } = operation {
                assert!(!cascade, "committed events are cascade-free");
            }
        }

        let undo = CommandBatch {
            preconditions: undo_preconditions(&room, &applied.inverse),
            ..batch(60_001, room.revision(), applied.inverse.clone())
        };
        room.submit(&undo)
            .unwrap_or_else(|error| panic!("cascade undo must apply: {error:?}"));
        assert_eq!(room.diagram(), &pre_delete, "undo restores the exact state");
        assert_eq!(room.state_hash(), pre_hash);
    }
}
