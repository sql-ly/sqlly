//! Reducer behavior tests: per-operation semantics, cascade expansion,
//! inverse derivation, error atomicity and event serde.

mod support;

use support::*;

use sqlly_diagram_engine::{
    AreaChange, ColumnField, ColumnPatch, CommittedEvent, ConstraintChange, DiagramError,
    DiagramReducer, DocumentHead, EntityPosition, IndexChange, NoteChange, Operation,
    PresentationChange, Reducer, TypeChange, apply_operations, operation_objects,
};
use sqlly_diagram_model::document::{DisplayMode, NoteAnchor};
use sqlly_diagram_model::{ActorId, CommandId, DefaultExpr, Severity, validate};

fn batch(command: u128, operations: Vec<Operation>) -> sqlly_diagram_engine::CommandBatch {
    sqlly_diagram_engine::CommandBatch {
        diagram_id: diagram_id(1),
        command_id: CommandId::from(uid(command)),
        actor: ActorId::from(uid(3)),
        base_revision: 0,
        operations,
        preconditions: Vec::new(),
    }
}

fn head() -> DocumentHead {
    DocumentHead::new(base_diagram())
}

/// A head plus batch bookkeeping (base revision = current head revision), so
/// test bodies submit batches without tracking revisions by hand.
struct Room(DocumentHead);

impl Room {
    fn run(
        &mut self,
        command: u128,
        operations: Vec<Operation>,
    ) -> Result<sqlly_diagram_engine::AppliedBatch, DiagramError> {
        let mut payload = batch(command, operations);
        payload.base_revision = self.0.revision();
        self.0.submit(&payload)
    }

    fn ok(
        &mut self,
        command: u128,
        operations: Vec<Operation>,
    ) -> sqlly_diagram_engine::AppliedBatch {
        self.run(command, operations)
            .unwrap_or_else(|error| panic!("batch {command} must apply: {error:?}"))
    }

    fn err(&mut self, command: u128, operations: Vec<Operation>) -> DiagramError {
        self.run(command, operations)
            .expect_err("batch was expected to fail")
    }

    fn undo(&mut self, command: u128, applied: &sqlly_diagram_engine::AppliedBatch) {
        self.ok(command, applied.inverse.clone());
    }
}

fn with_two_entities() -> Room {
    let mut room = Room(head());
    for (command, slot, name) in [(10u128, 0x10u128, "customers"), (11, 0x12, "orders")] {
        room.ok(
            command,
            vec![
                Operation::CreateEntity(entity(entity_id(slot), name)),
                move_op(entity_id(slot), (slot as i64) * 20 + 10, 20),
                Operation::SetPresentation(PresentationChange {
                    display_modes: [(entity_id(slot), DisplayMode::Expanded)]
                        .into_iter()
                        .collect(),
                    entity_colors: [(entity_id(slot), sqlly_diagram_model::Rgba8::NEUTRAL)]
                        .into_iter()
                        .collect(),
                    ..PresentationChange::default()
                }),
            ],
        );
    }
    room
}

fn add_column(room: &mut Room, entity_slot: u128, column_slot: u128, name: &str) {
    // Append explicitly: `after: None` anchors to the front of the list.
    let last = room.0.diagram().entities[&entity_id(entity_slot)]
        .columns
        .last()
        .copied();
    room.ok(
        100 + column_slot,
        vec![Operation::InsertColumn {
            entity: entity_id(entity_slot),
            column: column(column_id(column_slot), name, 0),
            after: last,
        }],
    );
}

#[test]
fn create_entity_inserts_and_reports_the_event() {
    let mut room = Room(head());
    let applied = room.ok(
        10,
        vec![
            Operation::CreateEntity(entity(entity_id(0x10), "customers")),
            move_op(entity_id(0x10), 10, 20),
        ],
    );

    assert_eq!(applied.revision, 1);
    assert_eq!(applied.committed.len(), 1, "one event per atomic batch");
    let event = applied.event();
    assert_eq!(event.revision, 1);
    assert_eq!(event.command_id, CommandId::from(uid(10)));
    // Normalized: the create plus the move, no cascade markers.
    assert_eq!(event.operations.len(), 2);
    assert_eq!(event.state_hash, applied.state_hash());
    assert_eq!(applied.state_hash(), room.0.state_hash());
    assert_eq!(room.0.diagram().entities.len(), 1);
}

#[test]
fn create_entity_rejects_missing_schemas_and_duplicate_ids() {
    let mut room = Room(head());
    let mut foreign_schema = entity(entity_id(0x10), "customers");
    foreign_schema.schema = schema_id(0x99);
    let error = room.err(10, vec![Operation::CreateEntity(foreign_schema)]);
    assert_eq!(
        error,
        DiagramError::NotFound {
            object: object_id(0x99),
            context: "entity schema",
        }
    );

    room.ok(
        11,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    let error = room.err(
        12,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers again",
        ))],
    );
    assert_eq!(
        error,
        DiagramError::AlreadyExists {
            object: object_id(0x10),
            context: "entity insert",
        }
    );
}

#[test]
fn duplicate_entity_names_are_rejected_through_validation() {
    let mut room = with_two_entities();
    let error = room.err(
        12,
        vec![Operation::CreateEntity(entity(
            entity_id(0x14),
            "customers",
        ))],
    );
    match error {
        DiagramError::Validation(diagnostics) => assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "duplicate_entity_name")
        ),
        other => panic!("expected validation error, got {other:?}"),
    }
    assert_eq!(
        room.0.diagram().entities.len(),
        2,
        "the failed batch changed nothing"
    );
}

#[test]
fn rename_entity_inverts_and_redo_reapplies() {
    let mut room = with_two_entities();

    let rename = Operation::RenameEntity {
        id: entity_id(0x10),
        name: "customers_v2".into(),
    };
    let applied = room.ok(20, vec![rename.clone()]);
    assert_eq!(
        room.0.diagram().entities[&entity_id(0x10)].name,
        "customers_v2"
    );
    let after_rename = room.0.diagram().clone();
    let after_rename_hash = applied.state_hash();

    let undone = room.ok(21, applied.inverse.clone());
    assert_eq!(
        room.0.diagram().entities[&entity_id(0x10)].name,
        "customers"
    );
    assert_ne!(undone.state_hash(), after_rename_hash);

    // Redo resubmits the original operations as a new batch.
    let redone = room.ok(22, vec![rename]);
    assert_eq!(redone.state_hash(), after_rename_hash);
    assert_eq!(room.0.diagram(), &after_rename);
}

#[test]
fn delete_entity_without_cascade_rejects_when_referenced() {
    let mut room = with_two_entities();
    add_column(&mut room, 0x10, 0x30, "id");
    add_column(&mut room, 0x12, 0x31, "customer_id");
    room.ok(
        12,
        vec![Operation::CreateRelationship(relationship(
            relationship_id(0x40),
            entity_id(0x12),
            column_id(0x31),
            entity_id(0x10),
            column_id(0x30),
        ))],
    );

    // Non-cascading delete of a referenced entity must fail validation.
    let error = room.err(
        13,
        vec![Operation::DeleteEntity {
            id: entity_id(0x10),
            cascade: false,
        }],
    );
    match error {
        DiagramError::Validation(diagnostics) => assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "dangling_entity_reference")
        ),
        other => panic!("expected validation error, got {other:?}"),
    }
    assert_eq!(room.0.diagram().entities.len(), 2);
    assert_eq!(room.0.diagram().relationships.len(), 1);
}

#[test]
fn cascading_entity_delete_expands_to_explicit_removals() {
    let mut room = with_two_entities();
    add_column(&mut room, 0x10, 0x30, "id");
    add_column(&mut room, 0x12, 0x31, "customer_id");
    room.ok(
        12,
        vec![
            Operation::CreateRelationship(relationship(
                relationship_id(0x40),
                entity_id(0x12),
                column_id(0x31),
                entity_id(0x10),
                column_id(0x30),
            )),
            Operation::SetNote(NoteChange::Set(note(
                note_id(0x90),
                "anchor",
                Some(NoteAnchor::Entity(entity_id(0x10))),
            ))),
            Operation::SetArea(AreaChange::Set(area(
                area_id(0x80),
                "billing",
                vec![entity_id(0x10), entity_id(0x12)],
            ))),
            Operation::SetConstraint(ConstraintChange::Set {
                entity: entity_id(0x12),
                constraint: fk_constraint(
                    constraint_id(0x41),
                    column_id(0x31),
                    entity_id(0x10),
                    column_id(0x30),
                ),
            }),
        ],
    );

    let pre_delete = room.0.diagram().clone();
    let applied = room.ok(
        13,
        vec![Operation::DeleteEntity {
            id: entity_id(0x10),
            cascade: true,
        }],
    );

    // The committed event never carries a cascade marker; every removal is
    // explicit.
    let event = applied.event();
    for operation in &event.operations {
        if let Operation::DeleteEntity { cascade, .. } = operation {
            assert!(!cascade, "committed events must be cascade-free");
        }
    }
    let removed_relationships = event
        .operations
        .iter()
        .filter(|operation| matches!(operation, Operation::DeleteRelationship(_)))
        .count();
    assert_eq!(removed_relationships, 1, "the edge is explicitly removed");

    // State: entity gone, note gone, area pruned to the surviving member,
    // orphaned FK constraint on orders gone.
    assert_eq!(room.0.diagram().entities.len(), 1);
    assert_eq!(room.0.diagram().relationships.len(), 0);
    assert_eq!(room.0.diagram().notes.len(), 0);
    let area = room
        .0
        .diagram()
        .areas
        .get(&area_id(0x80))
        .expect("survives");
    assert_eq!(area.members, vec![entity_id(0x12)]);
    let orders = room.0.diagram().entities[&entity_id(0x12)].clone();
    assert!(orders.constraints.is_empty(), "orphaned FK is removed");
    assert!(
        validate(room.0.diagram())
            .iter()
            .all(|diagnostic| diagnostic.severity != Severity::Error),
        "committed state must be error-free"
    );

    // Undo restores everything, same IDs.
    room.undo(14, &applied);
    assert_eq!(room.0.diagram(), &pre_delete);
    let restored = room.0.diagram().entities[&entity_id(0x10)].clone();
    assert_eq!(restored.columns, vec![column_id(0x30)]);
    assert!(restored.column_data.contains_key(&column_id(0x30)));
    assert_eq!(room.0.diagram().relationships.len(), 1);
    assert_eq!(room.0.diagram().notes.len(), 1);
    let area = room
        .0
        .diagram()
        .areas
        .get(&area_id(0x80))
        .expect("restored");
    assert_eq!(area.members.len(), 2);
    let orders = room.0.diagram().entities[&entity_id(0x12)].clone();
    assert_eq!(orders.constraints.len(), 1, "the FK constraint is restored");
}

#[test]
fn cascading_column_delete_expands_to_explicit_removals() {
    let mut room = with_two_entities();
    add_column(&mut room, 0x10, 0x30, "id");
    add_column(&mut room, 0x12, 0x31, "customer_id");
    room.ok(
        12,
        vec![
            Operation::CreateRelationship(relationship(
                relationship_id(0x40),
                entity_id(0x12),
                column_id(0x31),
                entity_id(0x10),
                column_id(0x30),
            )),
            Operation::SetIndex(IndexChange::Set {
                entity: entity_id(0x12),
                index: index(index_id(0x60), "orders_idx", column_id(0x31)),
            }),
            Operation::SetNote(NoteChange::Set(note(
                note_id(0x90),
                "anchor",
                Some(NoteAnchor::Column(entity_id(0x12), column_id(0x31))),
            ))),
        ],
    );

    let pre_delete = room.0.diagram().clone();
    let applied = room.ok(
        13,
        vec![Operation::DeleteColumn {
            entity: entity_id(0x12),
            id: column_id(0x31),
            cascade: true,
        }],
    );

    let event = applied.event();
    let removals: Vec<String> = event
        .operations
        .iter()
        .map(|operation| match operation {
            Operation::DeleteRelationship(_) => "relationship".to_string(),
            Operation::SetIndex(IndexChange::Remove { .. }) => "index".to_string(),
            Operation::SetNote(NoteChange::Remove(_)) => "note".to_string(),
            Operation::DeleteColumn { cascade, .. } => {
                assert!(!cascade);
                "column".to_string()
            }
            other => panic!("unexpected normalized operation {other:?}"),
        })
        .collect();
    assert_eq!(
        removals,
        vec!["relationship", "note", "index", "column"],
        "explicit removals in deterministic order"
    );
    assert_eq!(room.0.diagram().relationships.len(), 0);
    assert!(
        room.0.diagram().entities[&entity_id(0x12)]
            .indexes
            .is_empty()
    );

    room.undo(14, &applied);
    assert_eq!(room.0.diagram(), &pre_delete);
    let orders = room.0.diagram().entities[&entity_id(0x12)].clone();
    assert_eq!(orders.columns, vec![column_id(0x31)], "order is restored");
}

#[test]
fn insert_column_honors_anchors_and_rejects_missing_ones() {
    let mut room = Room(head());
    room.ok(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    add_column(&mut room, 0x10, 0x30, "id");
    add_column(&mut room, 0x10, 0x31, "email");

    room.ok(
        12,
        vec![Operation::InsertColumn {
            entity: entity_id(0x10),
            column: column(column_id(0x32), "name", 5),
            after: Some(column_id(0x30)),
        }],
    );

    let customers = room.0.diagram().entities[&entity_id(0x10)].clone();
    assert_eq!(
        customers.columns,
        vec![column_id(0x30), column_id(0x32), column_id(0x31)],
        "the new column sits right after its anchor"
    );

    let error = room.err(
        13,
        vec![Operation::InsertColumn {
            entity: entity_id(0x10),
            column: column(column_id(0x33), "phone", 9),
            after: Some(column_id(0x77)),
        }],
    );
    assert_eq!(
        error,
        DiagramError::NotFound {
            object: object_id(0x77),
            context: "insert anchor",
        }
    );

    let error = room.err(
        14,
        vec![Operation::InsertColumn {
            entity: entity_id(0x10),
            column: column(column_id(0x30), "collision", 9),
            after: None,
        }],
    );
    assert_eq!(error.code(), "already_exists");
}

#[test]
fn column_patch_set_clear_and_untouched() {
    let mut room = Room(head());
    room.ok(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    add_column(&mut room, 0x10, 0x30, "email");

    // Set length and default; clear comment (already cleared — legal).
    room.ok(
        11,
        vec![Operation::UpdateColumn {
            entity: entity_id(0x10),
            id: column_id(0x30),
            patch: ColumnPatch {
                set_fields: vec![
                    ColumnField::Length,
                    ColumnField::Default,
                    ColumnField::Comment,
                ],
                length: Some(50),
                default: Some(DefaultExpr::Literal("'n/a'".into())),
                comment: None,
                ..Default::default()
            },
        }],
    );

    let email = &room.0.diagram().entities[&entity_id(0x10)].column_data[&column_id(0x30)];
    assert_eq!(email.length, Some(50));
    assert_eq!(email.default, Some(DefaultExpr::Literal("'n/a'".into())));
    assert_eq!(email.comment, None, "masked without a value clears");
    assert_eq!(email.name, "email", "unmasked fields are untouched");

    // Clear the default again.
    room.ok(
        12,
        vec![Operation::UpdateColumn {
            entity: entity_id(0x10),
            id: column_id(0x30),
            patch: ColumnPatch {
                set_fields: vec![ColumnField::Default],
                default: None,
                ..Default::default()
            },
        }],
    );
    let email = &room.0.diagram().entities[&entity_id(0x10)].column_data[&column_id(0x30)];
    assert_eq!(email.default, None);
}

#[test]
fn invalid_column_patches_are_rejected() {
    let mut room = Room(head());
    room.ok(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    add_column(&mut room, 0x10, 0x30, "email");

    let cases: Vec<(&str, ColumnPatch)> = vec![
        ("empty mask", ColumnPatch::default()),
        (
            "masked non-optional without a value",
            ColumnPatch {
                set_fields: vec![ColumnField::Name],
                ..Default::default()
            },
        ),
        (
            "value without a mask entry",
            ColumnPatch {
                set_fields: vec![ColumnField::Length],
                length: Some(50),
                name: Some("sneaky".into()),
                ..Default::default()
            },
        ),
        (
            "duplicate mask entry",
            ColumnPatch {
                set_fields: vec![ColumnField::Length, ColumnField::Length],
                length: Some(50),
                ..Default::default()
            },
        ),
    ];
    for (what, patch) in cases {
        let error = room.err(
            20,
            vec![Operation::UpdateColumn {
                entity: entity_id(0x10),
                id: column_id(0x30),
                patch,
            }],
        );
        assert!(
            matches!(
                error,
                DiagramError::EmptyChange { .. } | DiagramError::InvalidOperation(_)
            ),
            "{what}: unexpected error {error:?}"
        );
    }
    let email = &room.0.diagram().entities[&entity_id(0x10)].column_data[&column_id(0x30)];
    assert_eq!(email.name, "email", "no rejected patch had any effect");
}

#[test]
fn patch_inverse_restores_every_masked_field() {
    let mut room = Room(head());
    room.ok(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    add_column(&mut room, 0x10, 0x30, "email");
    let before = room.0.diagram().clone();

    let applied = room.ok(
        11,
        vec![Operation::UpdateColumn {
            entity: entity_id(0x10),
            id: column_id(0x30),
            patch: ColumnPatch {
                set_fields: vec![
                    ColumnField::Name,
                    ColumnField::Nullable,
                    ColumnField::Length,
                    ColumnField::Default,
                    ColumnField::Comment,
                ],
                name: Some("email_address".into()),
                nullable: Some(false),
                length: None,
                default: Some(DefaultExpr::Expression("lower(x)".into())),
                comment: Some("the address".into()),
                ..Default::default()
            },
        }],
    );

    assert_ne!(room.0.diagram(), &before);
    room.undo(12, &applied);
    assert_eq!(
        room.0.diagram(),
        &before,
        "the inverse patch restores exactly"
    );
}

#[test]
fn move_entities_inverts_to_previous_positions() {
    let mut room = with_two_entities();
    let before = room.0.diagram().clone();

    let applied = room.ok(
        20,
        vec![Operation::MoveEntities(vec![
            EntityPosition {
                entity: entity_id(0x10),
                position: point(-300, 1200),
            },
            EntityPosition {
                entity: entity_id(0x12),
                position: point(0, 0),
            },
        ])],
    );

    assert_ne!(room.0.diagram(), &before);
    room.undo(21, &applied);
    assert_eq!(room.0.diagram(), &before);
}

#[test]
fn relationship_lifecycle_inverts_exactly() {
    let mut room = with_two_entities();
    add_column(&mut room, 0x10, 0x30, "id");
    add_column(&mut room, 0x12, 0x31, "customer_id");
    let before = room.0.diagram().clone();

    let applied = room.ok(
        12,
        vec![
            Operation::CreateRelationship(relationship(
                relationship_id(0x40),
                entity_id(0x12),
                column_id(0x31),
                entity_id(0x10),
                column_id(0x30),
            )),
            Operation::UpdateRelationship(relationship(
                relationship_id(0x40),
                entity_id(0x12),
                column_id(0x31),
                entity_id(0x10),
                column_id(0x30),
            )),
            Operation::DeleteRelationship(relationship_id(0x40)),
        ],
    );
    assert_eq!(room.0.diagram().relationships.len(), 0);

    room.undo(13, &applied);
    assert_eq!(
        room.0.diagram(),
        &before,
        "delete -> update -> create inverted"
    );
}

#[test]
fn relationship_payloads_are_checked() {
    let mut room = Room(head());
    room.ok(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );

    // Endpoints must exist.
    let error = room.err(
        11,
        vec![Operation::CreateRelationship(relationship(
            relationship_id(0x40),
            entity_id(0x10),
            column_id(0x30),
            entity_id(0x12),
            column_id(0x31),
        ))],
    );
    assert_eq!(error.code(), "not_found");

    room.ok(
        12,
        vec![Operation::CreateEntity(entity(entity_id(0x12), "orders"))],
    );
    add_column(&mut room, 0x10, 0x30, "id");
    add_column(&mut room, 0x12, 0x31, "customer_id");
    room.ok(
        13,
        vec![Operation::CreateRelationship(relationship(
            relationship_id(0x40),
            entity_id(0x12),
            column_id(0x31),
            entity_id(0x10),
            column_id(0x30),
        ))],
    );
    // Duplicate relationship IDs collide.
    let error = room.err(
        14,
        vec![Operation::CreateRelationship(relationship(
            relationship_id(0x40),
            entity_id(0x12),
            column_id(0x31),
            entity_id(0x10),
            column_id(0x30),
        ))],
    );
    assert_eq!(error.code(), "already_exists");

    // Removing a missing relationship is a conflict, not a no-op.
    let error = room.err(
        15,
        vec![Operation::DeleteRelationship(relationship_id(0x41))],
    );
    assert_eq!(error.code(), "not_found");
}

#[test]
fn index_constraint_type_area_note_upserts_invert() {
    let mut room = Room(head());
    room.ok(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    add_column(&mut room, 0x10, 0x30, "id");
    let before = room.0.diagram().clone();

    let applied = room.ok(
        11,
        vec![
            Operation::SetIndex(IndexChange::Set {
                entity: entity_id(0x10),
                index: index(index_id(0x60), "idx", column_id(0x30)),
            }),
            Operation::SetIndex(IndexChange::Remove {
                entity: entity_id(0x10),
                id: index_id(0x60),
            }),
            Operation::SetConstraint(ConstraintChange::Set {
                entity: entity_id(0x10),
                constraint: pk_constraint(constraint_id(0x41), column_id(0x30)),
            }),
            Operation::SetConstraint(ConstraintChange::Remove {
                entity: entity_id(0x10),
                id: constraint_id(0x41),
            }),
            Operation::SetCustomType(TypeChange::Set(custom_type(type_id(0x70), "currency"))),
            Operation::SetCustomType(TypeChange::Remove(type_id(0x70))),
            Operation::SetArea(AreaChange::Set(area(
                area_id(0x80),
                "billing",
                vec![entity_id(0x10)],
            ))),
            Operation::SetArea(AreaChange::Remove(area_id(0x80))),
            Operation::SetNote(NoteChange::Set(note(note_id(0x90), "hello", None))),
            Operation::SetNote(NoteChange::Remove(note_id(0x90))),
        ],
    );
    assert_eq!(
        room.0.diagram(),
        &before,
        "everything set was removed again"
    );

    room.undo(12, &applied);
    assert_eq!(
        room.0.diagram(),
        &before,
        "the undo of a no-net batch is a no-op"
    );
}

#[test]
fn presentation_upserts_and_first_time_writes_undo_cleanly() {
    let mut room = with_two_entities();

    let applied = room.ok(
        20,
        vec![Operation::SetPresentation(PresentationChange {
            display_modes: [(entity_id(0x10), DisplayMode::Compact)]
                .into_iter()
                .collect(),
            z_order: vec![entity_id(0x12), entity_id(0x10)],
            ..PresentationChange::default()
        })],
    );
    assert_eq!(
        room.0.diagram().layout.display_modes[&entity_id(0x10)],
        DisplayMode::Compact
    );
    assert_eq!(
        room.0.diagram().layout.z_order,
        vec![entity_id(0x12), entity_id(0x10)]
    );

    room.undo(21, &applied);
    assert_eq!(
        room.0.diagram().layout.display_modes[&entity_id(0x10)],
        DisplayMode::Expanded,
        "overwritten entries restore"
    );
    assert!(
        room.0.diagram().layout.z_order.is_empty(),
        "first-time z_order write undoes cleanly back to empty via clear_z_order"
    );

    // An all-empty presentation change is rejected outright.
    let error = room.err(
        22,
        vec![Operation::SetPresentation(PresentationChange::default())],
    );
    assert!(matches!(error, DiagramError::EmptyChange { .. }));
}

#[test]
fn area_cycles_and_dangling_anchors_are_rejected() {
    let mut room = with_two_entities();
    room.ok(
        20,
        vec![
            Operation::SetArea(AreaChange::Set(area(
                area_id(0x80),
                "outer",
                vec![entity_id(0x10)],
            ))),
            Operation::SetArea(AreaChange::Set({
                let mut inner = area(area_id(0x81), "inner", vec![entity_id(0x12)]);
                inner.parent = Some(area_id(0x80));
                inner
            })),
        ],
    );

    // parent: 0x80 -> 0x81 -> 0x80 would cycle.
    let mut outer_parent = area(area_id(0x80), "outer", vec![entity_id(0x10)]);
    outer_parent.parent = Some(area_id(0x81));
    let error = room.err(21, vec![Operation::SetArea(AreaChange::Set(outer_parent))]);
    match error {
        DiagramError::Validation(diagnostics) => assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "area_cycle"),
            "expected an area-cycle diagnostic, got {diagnostics:?}"
        ),
        other => panic!("expected validation error, got {other:?}"),
    }

    // A note anchored to a missing entity is rejected.
    let error = room.err(
        22,
        vec![Operation::SetNote(NoteChange::Set(note(
            note_id(0x90),
            "anchor",
            Some(NoteAnchor::Entity(entity_id(0x99))),
        )))],
    );
    match error {
        DiagramError::Validation(diagnostics) => assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "dangling_note_anchor")
        ),
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
fn warnings_pass_through_and_do_not_block_commits() {
    let mut stale = base_diagram();
    stale.layout.positions.insert(entity_id(0x99), point(1, 1));
    let mut warned_head = DocumentHead::new(stale);
    let mut payload = batch(23, vec![Operation::RenameDiagram("renamed".into())]);
    payload.base_revision = warned_head.revision();
    let applied = warned_head
        .submit(&payload)
        .expect("stale layout entries are warnings, not errors");
    assert_eq!(applied.revision, 1);
}

#[test]
fn apply_operations_is_the_shared_kernel_for_committed_events() {
    // Clients apply committed events through the same kernel.
    let mut authority = head();
    let mut payload = batch(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    payload.base_revision = authority.revision();
    let applied = authority.submit(&payload).expect("applies");
    let event: &CommittedEvent = applied.event();

    let mut working = base_diagram();
    let kernel = apply_operations(&mut working, &event.operations).expect("kernel applies");
    assert_eq!(
        sqlly_diagram_model::canonical_hash(&working),
        event.state_hash,
        "the event's hash is the kernel's result"
    );
    assert!(!kernel.bumps.is_empty());
}

#[test]
fn operation_objects_collect_every_named_id() {
    let operations = vec![
        Operation::InsertColumn {
            entity: entity_id(0x10),
            column: column(column_id(0x32), "name", 1),
            after: Some(column_id(0x30)),
        },
        Operation::SetPresentation(PresentationChange {
            display_modes: [(entity_id(0x12), DisplayMode::Compact)]
                .into_iter()
                .collect(),
            edge_waypoints: [(relationship_id(0x40), Vec::new())].into_iter().collect(),
            ..PresentationChange::default()
        }),
        Operation::RenameDiagram("renamed".into()),
    ];
    let objects = operation_objects(&operations);
    assert_eq!(
        objects,
        vec![
            object_id(0x10),
            object_id(0x12),
            object_id(0x30),
            object_id(0x32),
            object_id(0x40),
        ]
    );
}

#[test]
fn committed_events_serde_round_trip() {
    let mut room = with_two_entities();
    let applied = room.ok(
        20,
        vec![Operation::MoveEntities(vec![EntityPosition {
            entity: entity_id(0x10),
            position: point(5, -7),
        }])],
    );
    let event = applied.event().clone();

    let json = serde_json::to_string(&event).expect("serialize");
    let back: CommittedEvent = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, event);
}

#[test]
fn the_same_batch_applied_twice_gives_the_same_result() {
    let state = base_diagram();
    let payload = batch(
        10,
        vec![Operation::CreateEntity(entity(
            entity_id(0x10),
            "customers",
        ))],
    );
    let first = Reducer.apply(&state, &payload).expect("first");
    let second = Reducer.apply(&state, &payload).expect("second");
    assert_eq!(first, second, "the reducer is deterministic");
    // The handed-in state is untouched.
    assert_eq!(state.entities.len(), 0);
}

#[test]
fn two_actors_interleave_without_stepping_on_each_other() {
    // Two actors, one head: distinct objects never conflict.
    let mut room = head();
    for (actor, command, name) in [
        (ActorId::from(uid(3)), 10u128, "customers"),
        (ActorId::from(uid(4)), 11, "orders"),
    ] {
        let mut payload = batch(
            command,
            vec![Operation::CreateEntity(entity(entity_id(command), name))],
        );
        payload.actor = actor;
        payload.base_revision = room.revision();
        room.submit(&payload)
            .unwrap_or_else(|error| panic!("actor {actor} batch must apply: {error:?}"));
    }
    assert_eq!(room.diagram().entities.len(), 2);
}

#[test]
fn delete_entity_and_relationship_clean_layout_and_reparent_nested_areas_with_exact_undo() {
    use sqlly_diagram_model::{LogicalPx, Size, validation::codes};

    let mut room = with_two_entities();
    add_column(&mut room, 0x10, 0x30, "id");
    add_column(&mut room, 0x12, 0x31, "customer_id");

    // Set size, z_order, relationship + waypoints, and nested areas (parent -> child).
    let mut child_area = area(area_id(0x81), "child_zone", vec![entity_id(0x12)]);
    child_area.parent = Some(area_id(0x80));
    room.ok(
        20,
        vec![
            Operation::CreateRelationship(relationship(
                relationship_id(0x40),
                entity_id(0x12),
                column_id(0x31),
                entity_id(0x10),
                column_id(0x30),
            )),
            Operation::SetPresentation(PresentationChange {
                sizes: [(entity_id(0x10), Size::new(LogicalPx(1600), LogicalPx(800)))]
                    .into_iter()
                    .collect(),
                edge_waypoints: [(relationship_id(0x40), vec![point(50, 60)])]
                    .into_iter()
                    .collect(),
                z_order: vec![entity_id(0x10), entity_id(0x12)],
                ..PresentationChange::default()
            }),
            Operation::SetArea(AreaChange::Set(area(
                area_id(0x80),
                "parent_zone",
                vec![entity_id(0x10)],
            ))),
            Operation::SetArea(AreaChange::Set(child_area)),
        ],
    );
    let pre_delete = room.0.diagram().clone();

    // Cascading delete of entity 0x10 removes it, its layout entries, the
    // relationship + its waypoints, empties parent_zone and reparents child_zone to None.
    let applied = room.ok(
        21,
        vec![Operation::DeleteEntity {
            id: entity_id(0x10),
            cascade: true,
        }],
    );
    let diags = validate(room.0.diagram());
    assert!(
        diags.is_empty(),
        "post-delete diagram must have zero errors and zero stale layout warnings: {diags:?}"
    );
    assert!(
        !room
            .0
            .diagram()
            .layout
            .positions
            .contains_key(&entity_id(0x10))
    );
    assert!(!room.0.diagram().layout.sizes.contains_key(&entity_id(0x10)));
    assert!(
        !room
            .0
            .diagram()
            .layout
            .display_modes
            .contains_key(&entity_id(0x10))
    );
    assert!(
        !room
            .0
            .diagram()
            .layout
            .entity_colors
            .contains_key(&entity_id(0x10))
    );
    assert!(!room.0.diagram().layout.z_order.contains(&entity_id(0x10)));
    assert!(
        !room
            .0
            .diagram()
            .layout
            .edge_waypoints
            .contains_key(&relationship_id(0x40))
    );
    assert!(!room.0.diagram().areas.contains_key(&area_id(0x80)));
    assert_eq!(room.0.diagram().areas[&area_id(0x81)].parent, None);
    let _ = codes::STALE_LAYOUT_ENTRY;

    // Undo restores everything byte-for-byte including layout, waypoints and nested area parent.
    room.undo(22, &applied);
    assert_eq!(room.0.diagram(), &pre_delete);
}

#[test]
fn move_entities_first_time_and_duplicate_entries_undo_cleanly() {
    let mut room = Room(head());
    room.ok(
        10,
        vec![
            Operation::CreateEntity(entity(entity_id(0x10), "customers")),
            Operation::CreateEntity(entity(entity_id(0x12), "orders")),
            move_op(entity_id(0x12), 10, 20),
        ],
    );
    let before = room.0.diagram().clone();
    assert!(!before.layout.positions.contains_key(&entity_id(0x10)));

    // Move entity 0x10 (no prior position) and move entity 0x12 twice in one batch.
    let applied = room.ok(
        11,
        vec![Operation::MoveEntities(vec![
            EntityPosition {
                entity: entity_id(0x10),
                position: point(100, 200),
            },
            EntityPosition {
                entity: entity_id(0x12),
                position: point(30, 40),
            },
            EntityPosition {
                entity: entity_id(0x12),
                position: point(50, 60),
            },
        ])],
    );
    assert_eq!(
        room.0.diagram().layout.positions[&entity_id(0x10)],
        point(100, 200)
    );
    assert_eq!(
        room.0.diagram().layout.positions[&entity_id(0x12)],
        point(50, 60)
    );

    room.undo(12, &applied);
    assert_eq!(room.0.diagram(), &before);
}

#[test]
fn new_typed_operations_apply_bump_versions_and_invert_cleanly() {
    use sqlly_diagram_engine::{
        EntityField, EntityPatch, ExtensionChange, SchemaChange, SourceChange, fields,
    };
    use sqlly_diagram_model::{
        EntityKind, LogicalPx, NameComparison, Schema, Size, SourceCapabilities, SourceDescriptor,
        SourceId,
    };

    let mut room = with_two_entities();
    add_column(&mut room, 0x10, 0x30, "a");
    add_column(&mut room, 0x10, 0x31, "b");
    add_column(&mut room, 0x10, 0x32, "c");

    // 1. SetSource
    let src_id = SourceId::from(uid(0x70));
    let before = room.0.diagram().clone();
    let applied = room.ok(
        30,
        vec![Operation::SetSource(SourceChange::Set {
            id: src_id,
            source: SourceDescriptor {
                engine: "postgres".into(),
                catalog: "app".into(),
                connection_ref: None,
                snapshot_fingerprint: [1u8; 32],
                capabilities: SourceCapabilities::default(),
            },
        })],
    );
    assert!(room.0.diagram().sources.contains_key(&src_id));
    room.undo(31, &applied);
    assert_eq!(room.0.diagram(), &before);

    // 2. SetSchema
    let s2 = Schema {
        id: schema_id(0x50),
        source: None,
        name: "billing".into(),
        comment: Some("billing tables".into()),
        comparison: NameComparison::CaseSensitive,
    };
    let applied = room.ok(32, vec![Operation::SetSchema(SchemaChange::Set(s2))]);
    assert!(room.0.diagram().schemas.contains_key(&schema_id(0x50)));
    let after_schema = room.0.diagram().clone();

    // 3. UpdateEntity (explicit patch mask: set schema, kind, comment)
    let applied_ent = room.ok(
        33,
        vec![Operation::UpdateEntity {
            id: entity_id(0x10),
            patch: EntityPatch {
                set_fields: vec![EntityField::Schema, EntityField::Kind, EntityField::Comment],
                schema: Some(schema_id(0x50)),
                kind: Some(EntityKind::View),
                comment: Some("view comment".into()),
                ..EntityPatch::default()
            },
        }],
    );
    assert_eq!(
        room.0.diagram().entities[&entity_id(0x10)].schema,
        schema_id(0x50)
    );
    assert_eq!(
        room.0.diagram().entities[&entity_id(0x10)].kind,
        EntityKind::View
    );
    assert_eq!(
        room.0.diagram().entities[&entity_id(0x10)]
            .comment
            .as_deref(),
        Some("view comment")
    );
    assert_eq!(room.0.version_of(object_id(0x10), fields::SCHEMA), 1);
    assert_eq!(room.0.version_of(object_id(0x10), fields::KIND), 1);
    assert_eq!(room.0.version_of(object_id(0x10), fields::COMMENT), 1);
    room.undo(34, &applied_ent);
    assert_eq!(room.0.diagram(), &after_schema);
    room.undo(35, &applied);
    assert!(!room.0.diagram().schemas.contains_key(&schema_id(0x50)));

    // 4. ReorderColumns
    let before_reorder = room.0.diagram().clone();
    let applied_reorder = room.ok(
        36,
        vec![Operation::ReorderColumns {
            entity: entity_id(0x10),
            columns: vec![column_id(0x32), column_id(0x30), column_id(0x31)],
        }],
    );
    assert_eq!(
        room.0.diagram().entities[&entity_id(0x10)].columns,
        vec![column_id(0x32), column_id(0x30), column_id(0x31)]
    );
    room.undo(37, &applied_reorder);
    assert_eq!(room.0.diagram(), &before_reorder);

    // 5. SetExtension
    let before_ext = room.0.diagram().clone();
    let applied_ext = room.ok(
        38,
        vec![Operation::SetExtension(ExtensionChange::Set {
            namespace: "com.example".into(),
            key: "theme".into(),
            value: serde_json::json!({"z": 1, "a": 2}),
        })],
    );
    assert_eq!(
        room.0.diagram().extensions.get("com.example", "theme"),
        Some(&serde_json::json!({"a": 2, "z": 1}))
    );
    assert_eq!(room.0.version_of(object_id(1), fields::EXTENSIONS), 1);
    room.undo(39, &applied_ext);
    assert_eq!(room.0.diagram(), &before_ext);

    // 6. SetSize / ClearSize + vendor_properties version bump
    let before_size = room.0.diagram().clone();
    let applied_size = room.ok(
        40,
        vec![Operation::SetPresentation(PresentationChange::set_size(
            entity_id(0x10),
            Size::new(LogicalPx(2400), LogicalPx(1200)),
        ))],
    );
    assert_eq!(room.0.version_of(object_id(0x10), fields::SIZE), 1);
    room.undo(41, &applied_size);
    assert_eq!(room.0.diagram(), &before_size);

    let mut idx = index(index_id(0x60), "idx_a", column_id(0x30));
    room.ok(
        42,
        vec![Operation::SetIndex(IndexChange::Set {
            entity: entity_id(0x10),
            index: idx.clone(),
        })],
    );
    idx.vendor_properties
        .insert("fillfactor".into(), "80".into());
    room.ok(
        43,
        vec![Operation::SetIndex(IndexChange::Set {
            entity: entity_id(0x10),
            index: idx,
        })],
    );
    assert_eq!(
        room.0
            .version_of(object_id(0x60), fields::VENDOR_PROPERTIES),
        1
    );
}

#[test]
fn create_entity_rejects_mismatched_constraint_and_index_map_keys() {
    let mut room = Room(head());
    let mut bad_con = entity(entity_id(0x10), "t1");
    bad_con.constraints.insert(
        constraint_id(0x41),
        fk_constraint(
            constraint_id(0x42),
            column_id(0x30),
            entity_id(0x10),
            column_id(0x30),
        ),
    );
    assert!(matches!(
        room.err(10, vec![Operation::CreateEntity(bad_con)]),
        DiagramError::InvalidOperation(_)
    ));

    let mut bad_idx = entity(entity_id(0x11), "t2");
    bad_idx.indexes.insert(
        index_id(0x61),
        index(index_id(0x62), "idx", column_id(0x30)),
    );
    assert!(matches!(
        room.err(11, vec![Operation::CreateEntity(bad_idx)]),
        DiagramError::InvalidOperation(_)
    ));
}
