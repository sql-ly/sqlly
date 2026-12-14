//! DocumentHead tests: undo/redo as new commands under server-ordered
//! optimistic concurrency — including the Spec §5.2 rule that undoing a
//! shared change must not silently overwrite another actor's later work.

mod support;

use support::*;

use sqlly_diagram_engine::{
    CommandBatch, DiagramError, DocumentHead, ObjectId, Operation, Precondition, operation_objects,
};
use sqlly_diagram_model::{ActorId, CommandId};

fn batch(command: u128, base_revision: u64, operations: Vec<Operation>) -> CommandBatch {
    CommandBatch {
        diagram_id: diagram_id(1),
        command_id: CommandId::from(uid(command)),
        actor: ActorId::from(uid(3)),
        base_revision,
        operations,
        preconditions: Vec::new(),
    }
}

/// Two entities with columns, then one rename by each of two actors.
fn staged() -> DocumentHead {
    let mut room = DocumentHead::new(base_diagram());
    for (command, slot, name) in [(10u128, 0x10u128, "customers"), (11, 0x12, "orders")] {
        let mut payload = batch(
            command,
            room.revision(),
            vec![
                Operation::CreateEntity(entity(entity_id(slot), name)),
                Operation::InsertColumn {
                    entity: entity_id(slot),
                    column: column(column_id(0x30 + slot - 0x10), "id", 0),
                    after: None,
                },
            ],
        );
        payload.actor = ActorId::from(uid(command));
        room.submit(&payload).expect("fixture applies");
    }
    room
}

#[test]
fn undo_is_a_new_command_with_preconditions_from_the_committed_result() {
    let mut room = staged();

    // Actor A renames customers.
    let mut rename = batch(
        20,
        room.revision(),
        vec![Operation::RenameEntity {
            id: entity_id(0x10),
            name: "customers_v2".into(),
        }],
    );
    rename.actor = ActorId::from(uid(10));
    let applied = room.submit(&rename).expect("renames");
    let after_rename = room.diagram().clone();

    // The undo batch: the inverse operations, pinned at the committed result.
    let mut undo = batch(21, room.revision(), applied.inverse.clone());
    undo.preconditions = {
        let mut objects: Vec<ObjectId> = operation_objects(&applied.inverse);
        objects.push(object_id(1));
        room.preconditions_for(&objects)
    };
    room.submit(&undo).expect("undo applies");
    assert_eq!(
        room.diagram(),
        staged().diagram(),
        "undo restores the fixture state"
    );

    // Redo resubmits the original operations and converges.
    let mut redo = batch(22, room.revision(), rename.operations.clone());
    redo.preconditions = {
        let mut objects: Vec<ObjectId> = operation_objects(&rename.operations);
        objects.push(object_id(1));
        room.preconditions_for(&objects)
    };
    let redone = room.submit(&redo).expect("redo applies");
    assert_eq!(redone.diagram, after_rename);
}

#[test]
fn undoing_onto_another_actors_change_is_rejected_not_silent() {
    let mut room = staged();

    // Actor A renames customers.
    let mut rename_a = batch(
        20,
        room.revision(),
        vec![Operation::RenameEntity {
            id: entity_id(0x10),
            name: "big_customers".into(),
        }],
    );
    rename_a.actor = ActorId::from(uid(10));
    let applied_a = room.submit(&rename_a).expect("A renames");

    // A's client pins its undo at the versions it observed on commit.
    let pins_from_commit = {
        let mut objects: Vec<ObjectId> = operation_objects(&applied_a.inverse);
        objects.push(object_id(1));
        room.preconditions_for(&objects)
    };

    // Actor B renames the same entity on top.
    let mut rename_b = batch(
        21,
        room.revision(),
        vec![Operation::RenameEntity {
            id: entity_id(0x10),
            name: "renamed_by_b".into(),
        }],
    );
    rename_b.actor = ActorId::from(uid(11));
    room.submit(&rename_b).expect("B renames");

    // Actor A's undo pins the entity at the version its batch committed; B's
    // rename advanced it. The undo must fail loudly, never overwrite.
    let mut undo_a = batch(22, room.revision(), applied_a.inverse.clone());
    undo_a.preconditions = pins_from_commit;
    let error = room.submit(&undo_a).unwrap_err();
    assert!(matches!(error, DiagramError::PreconditionFailed { .. }));
    assert_eq!(
        room.diagram().entities[&entity_id(0x10)].name,
        "renamed_by_b",
        "B's change survived A's failed undo"
    );
}

#[test]
fn offline_batches_replay_in_order_and_conflicting_ones_reject() {
    let mut room = staged();

    // Two offline batches targeting the same field (diagram name), both based
    // on the same revision with matching field preconditions.
    let mut first = batch(
        20,
        room.revision(),
        vec![Operation::RenameDiagram("offline one".into())],
    );
    first.preconditions = vec![Precondition {
        object_id: object_id(1),
        field: sqlly_diagram_engine::fields::NAME,
        expected_version: 0,
    }];
    let mut second = batch(
        21,
        room.revision(),
        vec![Operation::RenameDiagram("offline two".into())],
    );
    second.preconditions = vec![Precondition {
        object_id: object_id(1),
        field: sqlly_diagram_engine::fields::NAME,
        expected_version: 0,
    }];

    // Replay in the original order: the first applies, the second conflicts
    // on the pinned field and carries the current value (Spec §5.1).
    room.submit(&first).expect("first applies");
    let error = room.submit(&second).unwrap_err();
    assert_eq!(
        error,
        DiagramError::PreconditionFailed {
            object: object_id(1),
            field: sqlly_diagram_engine::fields::NAME,
            expected_version: 0,
            current_version: 1,
            current_value: Some("offline one".into()),
        }
    );
    assert_eq!(room.diagram().name, "offline one");
}

#[test]
fn a_follower_rejects_gap_events_and_resyncs_from_snapshot() {
    let mut authority = staged();
    let mut payload = batch(
        20,
        authority.revision(),
        vec![Operation::RenameDiagram("renamed".into())],
    );
    payload.actor = ActorId::from(uid(10));
    let applied = authority.submit(&payload).expect("commits");
    let _ = applied.event().revision;

    let mut follower = DocumentHead::new(base_diagram());
    for historical in authority.events().to_vec() {
        follower
            .install_committed(&historical)
            .expect("contiguous history installs");
    }
    assert_eq!(follower.diagram(), authority.diagram());
    assert_eq!(follower.state_hash(), authority.state_hash());

    // A gap is surfaced, never guessed over: a fresh follower (revision 0)
    // handed an event claiming revision 2 reports corrupt history instead of
    // silently skipping.
    let mut gapped_authority = staged();
    let mut later = batch(
        30,
        gapped_authority.revision(),
        vec![Operation::RenameDiagram("x".into())],
    );
    later.actor = ActorId::from(uid(10));
    let applied_later = gapped_authority.submit(&later).expect("commits");
    let mut event = applied_later.event().clone();
    assert_eq!(event.revision, 3);
    event.revision += 5;
    let error = DocumentHead::new(base_diagram())
        .install_committed(&event)
        .unwrap_err();
    assert!(matches!(error, DiagramError::CorruptHistory { .. }));
}

#[test]
fn the_head_rebuilds_from_a_snapshot_alone() {
    let room = staged();
    let snapshot = room.snapshot();
    let rebuilt = DocumentHead::from_snapshot(snapshot).expect("valid snapshot");
    assert_eq!(rebuilt.diagram(), room.diagram());
    assert_eq!(rebuilt.versions(), room.versions());
    assert_eq!(rebuilt.revision(), room.revision());
    assert!(rebuilt.events().is_empty());
}

#[test]
fn field_preconditions_gate_the_same_field_but_not_other_fields() {
    let mut room = staged();

    // A renames the entity; B edits a DIFFERENT field (position) — both fly.
    let mut rename = batch(
        20,
        room.revision(),
        vec![Operation::RenameEntity {
            id: entity_id(0x10),
            name: "renamed".into(),
        }],
    );
    rename.preconditions = vec![Precondition {
        object_id: object_id(0x10),
        field: sqlly_diagram_engine::fields::NAME,
        expected_version: 0,
    }];
    room.submit(&rename).expect("name version 0 holds");

    let mut move_it = batch(21, room.revision(), vec![move_op(entity_id(0x10), 5, 5)]);
    move_it.preconditions = vec![Precondition {
        object_id: object_id(0x10),
        field: sqlly_diagram_engine::fields::POSITION,
        expected_version: 0,
    }];
    room.submit(&move_it)
        .expect("the position field is untouched by the rename");

    // Same-field edit pinning the old version fails; pinning the new one flies.
    let mut stale = batch(
        22,
        room.revision(),
        vec![Operation::RenameEntity {
            id: entity_id(0x10),
            name: "stale".into(),
        }],
    );
    stale.preconditions = vec![Precondition {
        object_id: object_id(0x10),
        field: sqlly_diagram_engine::fields::NAME,
        expected_version: 0,
    }];
    let error = room.submit(&stale).unwrap_err();
    assert!(matches!(error, DiagramError::PreconditionFailed { .. }));

    let mut fresh = batch(
        23,
        room.revision(),
        vec![Operation::RenameEntity {
            id: entity_id(0x10),
            name: "fresh".into(),
        }],
    );
    fresh.preconditions = vec![Precondition {
        object_id: object_id(0x10),
        field: sqlly_diagram_engine::fields::NAME,
        expected_version: 1,
    }];
    room.submit(&fresh).expect("name version 1 holds");
}

#[test]
fn concurrent_non_conflicting_edits_rebase_automatically_from_older_base_revision() {
    let mut room = staged();
    let shared_base = room.revision();

    // Actor A renames customers at base_revision = shared_base.
    let mut edit_a = batch(
        30,
        shared_base,
        vec![Operation::RenameEntity {
            id: entity_id(0x10),
            name: "customers_a".into(),
        }],
    );
    edit_a.actor = ActorId::from(uid(10));
    edit_a.preconditions = vec![Precondition {
        object_id: object_id(0x10),
        field: sqlly_diagram_engine::fields::NAME,
        expected_version: 0,
    }];
    room.submit(&edit_a).expect("A commits");

    // Actor B concurrently renames a DIFFERENT entity (orders), still based on shared_base.
    let mut edit_b = batch(
        31,
        shared_base,
        vec![Operation::RenameEntity {
            id: entity_id(0x12),
            name: "orders_b".into(),
        }],
    );
    edit_b.actor = ActorId::from(uid(11));
    edit_b.preconditions = vec![Precondition {
        object_id: object_id(0x12),
        field: sqlly_diagram_engine::fields::NAME,
        expected_version: 0,
    }];
    let applied_b = room
        .submit(&edit_b)
        .expect("B rebases automatically because its preconditions still hold");
    assert_eq!(applied_b.revision, shared_base + 2);
    assert_eq!(
        room.diagram().entities[&entity_id(0x10)].name,
        "customers_a"
    );
    assert_eq!(room.diagram().entities[&entity_id(0x12)].name, "orders_b");
}

#[test]
fn delete_tombstones_prevent_stale_edit_resurrection_but_allow_acknowledged_undo() {
    use sqlly_diagram_engine::{NoteChange, Reducer, fields};

    let mut room = staged();
    let n = note(note_id(0x90), "original text", None);
    let create_rev = room
        .submit(&batch(
            40,
            room.revision(),
            vec![Operation::SetNote(NoteChange::Set(n.clone()))],
        ))
        .expect("create note")
        .revision;

    // Actor A deletes the note.
    let del_applied = room
        .submit(&batch(
            41,
            room.revision(),
            vec![Operation::SetNote(NoteChange::Remove(note_id(0x90)))],
        ))
        .expect("delete note");
    assert!(room.field_versions().is_deleted(object_id(0x90)));

    // Actor B had a stale field edit pinning (note_id, TEXT, 0): must fail
    // with PreconditionFailed even though TEXT counter was still 0.
    let mut edited = n.clone();
    edited.text = "stale edit".into();
    let mut stale_field_edit = batch(
        42,
        room.revision(),
        vec![Operation::SetNote(NoteChange::Set(edited.clone()))],
    );
    stale_field_edit.preconditions = vec![Precondition {
        object_id: object_id(0x90),
        field: fields::TEXT,
        expected_version: 0,
    }];
    let err = room.submit(&stale_field_edit).unwrap_err();
    assert!(
        matches!(
            err,
            DiagramError::PreconditionFailed {
                object,
                field: fields::TEXT,
                current_value: None,
                ..
            } if object == object_id(0x90)
        ),
        "expected PreconditionFailed on tombstoned note, got {err:?}"
    );
    assert!(!room.diagram().notes.contains_key(&note_id(0x90)));

    // Same check via Reducer::apply_with_versions directly.
    let direct_err = Reducer
        .apply_with_versions(room.diagram(), room.field_versions(), &stale_field_edit)
        .unwrap_err();
    assert!(matches!(
        direct_err,
        DiagramError::PreconditionFailed { .. }
    ));

    // Stale-base SetNote without preconditions also cannot resurrect the note.
    let stale_upsert = batch(
        43,
        create_rev,
        vec![Operation::SetNote(NoteChange::Set(edited))],
    );
    let err = room.submit(&stale_upsert).unwrap_err();
    assert!(matches!(err, DiagramError::PreconditionFailed { .. }));
    assert!(!room.diagram().notes.contains_key(&note_id(0x90)));

    // Actor A's undo pinning the post-delete OBJECT version restores the note
    // cleanly and clears the tombstone.
    let mut undo = batch(44, room.revision(), del_applied.inverse.clone());
    undo.preconditions = room.preconditions_for(&[object_id(0x90)]);
    room.submit(&undo).expect("undo of delete restores note");
    assert!(room.diagram().notes.contains_key(&note_id(0x90)));
    assert!(!room.field_versions().is_deleted(object_id(0x90)));
}

#[test]
fn move_area_validates_membership_version_and_expands_before_commit() {
    use sqlly_diagram_engine::{AreaChange, fields};
    use sqlly_diagram_model::LogicalPx;

    let mut room = staged();
    let a = area(area_id(0x80), "core", vec![entity_id(0x10)]);
    room.submit(&batch(
        50,
        room.revision(),
        vec![Operation::SetArea(AreaChange::Set(a.clone()))],
    ))
    .expect("create area");
    let before_rev = room.revision();
    let members_ver = room.version_of(object_id(0x80), fields::MEMBERS);

    // Actor A edits area membership concurrently (adds orders to the area).
    let mut updated_area = a.clone();
    updated_area.members.push(entity_id(0x12));
    room.submit(&batch(
        51,
        before_rev,
        vec![Operation::SetArea(AreaChange::Set(updated_area))],
    ))
    .expect("membership edit");

    // Actor B's MoveArea pinning the stale MEMBERS version is rejected.
    let mut stale_move = batch(
        52,
        before_rev,
        vec![Operation::MoveArea {
            id: area_id(0x80),
            dx: LogicalPx(160),
            dy: LogicalPx(320),
        }],
    );
    stale_move.preconditions = vec![Precondition {
        object_id: object_id(0x80),
        field: fields::MEMBERS,
        expected_version: members_ver,
    }];
    let err = room.submit(&stale_move).unwrap_err();
    assert!(matches!(
        err,
        DiagramError::PreconditionFailed {
            field: fields::MEMBERS,
            ..
        }
    ));

    // Retrying with fresh MEMBERS version succeeds and expands MoveArea into
    // explicit SetArea + MoveEntities in the committed event.
    let pre_move = room.diagram().clone();
    let mut fresh_move = batch(
        53,
        room.revision(),
        vec![Operation::MoveArea {
            id: area_id(0x80),
            dx: LogicalPx(160),
            dy: LogicalPx(320),
        }],
    );
    fresh_move.preconditions = vec![Precondition {
        object_id: object_id(0x80),
        field: fields::MEMBERS,
        expected_version: room.version_of(object_id(0x80), fields::MEMBERS),
    }];
    let applied = room.submit(&fresh_move).expect("fresh MoveArea commits");
    assert!(
        applied
            .event()
            .operations
            .iter()
            .all(|op| !matches!(op, Operation::MoveArea { .. })),
        "committed events must carry expanded SetArea + MoveEntities, never MoveArea"
    );
    assert_eq!(
        room.diagram().layout.positions[&entity_id(0x10)],
        point(10, 20)
    );
    assert_eq!(
        room.diagram().layout.positions[&entity_id(0x12)],
        point(10, 20)
    );

    // Undo restores exact pre-move state (including clearing newly inserted positions).
    room.submit(&batch(54, room.revision(), applied.inverse.clone()))
        .expect("undo MoveArea");
    assert_eq!(room.diagram(), &pre_move);
}
