//! Round trips between the engine's command/event types and the wire
//! messages (feature `convert`).
//!
//! Every `engine::Operation` variant gets a wire round trip here — typed
//! messages only, no opaque payloads. The identity rule of Spec §5 is also
//! pinned: the wire `CommandBatch` has no actor field (the room derives the
//! principal from the authenticated session), so decoding injects the actor
//! the test provides.

#![cfg(feature = "engine-convert")]

use prost::Message as _;
use sqlly_diagram_engine as engine;
use sqlly_diagram_model as model;
use sqlly_diagram_protocol::convert::engine::{
    command_batch_from_wire, command_batch_to_wire, committed_batch_from_wire,
    committed_batch_to_wire, operation_from_wire, operation_to_wire, rejection_from_error,
};
use sqlly_diagram_protocol::error::ProtocolError;
use sqlly_diagram_protocol::wire;

fn uid(n: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(n)
}

fn point(x: i64, y: i64) -> model::Point {
    model::Point {
        x: model::LogicalPx(x),
        y: model::LogicalPx(y),
    }
}

fn sample_column(id: model::ColumnId) -> model::document::Column {
    model::document::Column {
        id,
        name: "email".into(),
        ordinal: 1,
        normalized_type: "character varying".into(),
        raw_type: "varchar(255)".into(),
        length: Some(255),
        precision: None,
        scale: None,
        nullable: false,
        default: Some(model::DefaultExpr::Literal("'n/a'".into())),
        generation: Some(model::document::GenerationKind::Identity),
        collation: None,
        comment: None,
    }
}

fn sample_entity(id: model::EntityId) -> model::Entity {
    let column_id = model::ColumnId::from(uid(0x30));
    let mut entity = model::Entity {
        id,
        schema: model::SchemaId::from(uid(0x11)),
        kind: model::EntityKind::Table,
        name: "customers".into(),
        columns: vec![column_id],
        column_data: Default::default(),
        constraints: Default::default(),
        indexes: Default::default(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    entity
        .column_data
        .insert(column_id, sample_column(column_id));
    entity
}

fn sample_relationship(id: model::RelationshipId) -> model::Relationship {
    model::Relationship {
        id,
        source_entity: model::EntityId::from(uid(0x10)),
        target_entity: model::EntityId::from(uid(0x12)),
        column_pairs: vec![(
            model::ColumnId::from(uid(0x30)),
            model::ColumnId::from(uid(0x31)),
        )],
        kind: model::RelationshipKind::ForeignKey,
        cardinality: model::Cardinality::ManyToOne,
        on_delete: Some(model::ReferentialAction::Cascade),
        on_update: None,
        provenance: model::Provenance::UserCreated,
        constraint_name: None,
    }
}

/// One round-tripping engine operation per variant. Change-payload variants
/// are constructed through the engine's own types; if the engine adds a
/// variant, the exhaustive matches in the conversion force this list to grow.
fn all_operations() -> Vec<engine::Operation> {
    vec![
        engine::Operation::CreateEntity(sample_entity(model::EntityId::from(uid(0x10)))),
        engine::Operation::RenameEntity {
            id: model::EntityId::from(uid(0x10)),
            name: "customers_v2".into(),
        },
        engine::Operation::DeleteEntity {
            id: model::EntityId::from(uid(0x10)),
            cascade: true,
        },
        engine::Operation::InsertColumn {
            entity: model::EntityId::from(uid(0x10)),
            column: sample_column(model::ColumnId::from(uid(0x32))),
            after: Some(model::ColumnId::from(uid(0x30))),
        },
        engine::Operation::UpdateColumn {
            entity: model::EntityId::from(uid(0x10)),
            id: model::ColumnId::from(uid(0x30)),
            patch: engine::ColumnPatch {
                set_fields: vec![
                    engine::ColumnField::Name,
                    engine::ColumnField::Nullable,
                    engine::ColumnField::Comment,
                ],
                name: Some("email_address".into()),
                nullable: Some(true),
                comment: None, // masked + None => clear
                ..engine::ColumnPatch::default()
            },
        },
        engine::Operation::DeleteColumn {
            entity: model::EntityId::from(uid(0x10)),
            id: model::ColumnId::from(uid(0x30)),
            cascade: false,
        },
        engine::Operation::MoveEntities(vec![engine::EntityPosition {
            entity: model::EntityId::from(uid(0x10)),
            position: point(-160, 240),
        }]),
        engine::Operation::CreateRelationship(sample_relationship(model::RelationshipId::from(
            uid(0x40),
        ))),
        engine::Operation::UpdateRelationship(sample_relationship(model::RelationshipId::from(
            uid(0x40),
        ))),
        engine::Operation::DeleteRelationship(model::RelationshipId::from(uid(0x40))),
        engine::Operation::SetIndex(engine::IndexChange::Set {
            entity: model::EntityId::from(uid(0x10)),
            index: engine_index(),
        }),
        engine::Operation::SetIndex(engine::IndexChange::Remove {
            entity: model::EntityId::from(uid(0x10)),
            id: model::IndexId::from(uid(0x60)),
        }),
        engine::Operation::SetConstraint(engine::ConstraintChange::Set {
            entity: model::EntityId::from(uid(0x10)),
            constraint: sample_constraint(),
        }),
        engine::Operation::SetConstraint(engine::ConstraintChange::Remove {
            entity: model::EntityId::from(uid(0x10)),
            id: model::ConstraintId::from(uid(0x41)),
        }),
        engine::Operation::SetCustomType(engine::TypeChange::Set(sample_custom_type())),
        engine::Operation::SetCustomType(engine::TypeChange::Remove(model::TypeId::from(uid(
            0x70,
        )))),
        engine::Operation::SetArea(engine::AreaChange::Set(sample_area())),
        engine::Operation::SetArea(engine::AreaChange::Remove(model::AreaId::from(uid(0x80)))),
        engine::Operation::SetNote(engine::NoteChange::Set(sample_note())),
        engine::Operation::SetNote(engine::NoteChange::Remove(model::NoteId::from(uid(0x90)))),
        engine::Operation::SetPresentation(engine::PresentationChange {
            display_modes: [(
                model::EntityId::from(uid(0x10)),
                model::DisplayMode::Compact,
            )]
            .into_iter()
            .collect(),
            entity_colors: [(
                model::EntityId::from(uid(0x10)),
                model::Rgba8 {
                    r: 1,
                    g: 2,
                    b: 3,
                    a: 255,
                },
            )]
            .into_iter()
            .collect(),
            edge_waypoints: [(model::RelationshipId::from(uid(0x40)), vec![point(80, -40)])]
                .into_iter()
                .collect(),
            z_order: vec![model::EntityId::from(uid(0x10))],
            sizes: [(
                model::EntityId::from(uid(0x10)),
                model::Size::new(model::LogicalPx(2400), model::LogicalPx(1200)),
            )]
            .into_iter()
            .collect(),
            clear_positions: vec![model::EntityId::from(uid(0x12))],
            clear_sizes: vec![model::EntityId::from(uid(0x12))],
            clear_display_modes: vec![model::EntityId::from(uid(0x12))],
            clear_entity_colors: vec![model::EntityId::from(uid(0x12))],
            clear_edge_waypoints: vec![model::RelationshipId::from(uid(0x41))],
            clear_z_order: false,
        }),
        engine::Operation::RenameDiagram("billing_model".into()),
        engine::Operation::SetSchema(engine::SchemaChange::Set(model::Schema {
            id: model::SchemaId::from(uid(0x11)),
            source: None,
            name: "billing".into(),
            comment: Some("billing schema".into()),
            comparison: model::NameComparison::CaseSensitive,
        })),
        engine::Operation::SetSchema(engine::SchemaChange::Remove(model::SchemaId::from(uid(
            0x11,
        )))),
        engine::Operation::UpdateEntity {
            id: model::EntityId::from(uid(0x10)),
            patch: engine::EntityPatch {
                set_fields: vec![
                    engine::EntityField::Schema,
                    engine::EntityField::Kind,
                    engine::EntityField::Comment,
                ],
                schema: Some(model::SchemaId::from(uid(0x11))),
                kind: Some(model::EntityKind::View),
                comment: Some("view note".into()),
                ..engine::EntityPatch::default()
            },
        },
        engine::Operation::ReorderColumns {
            entity: model::EntityId::from(uid(0x10)),
            columns: vec![
                model::ColumnId::from(uid(0x31)),
                model::ColumnId::from(uid(0x30)),
            ],
        },
        engine::Operation::MoveArea {
            id: model::AreaId::from(uid(0x80)),
            dx: model::LogicalPx(160),
            dy: model::LogicalPx(-80),
        },
        engine::Operation::SetSource(engine::SourceChange::Set {
            id: model::SourceId::from(uid(0x09)),
            source: model::SourceDescriptor {
                engine: "postgres".into(),
                catalog: "app".into(),
                connection_ref: None,
                snapshot_fingerprint: [0x2a; 32],
                capabilities: model::SourceCapabilities::default(),
            },
        }),
        engine::Operation::SetSource(engine::SourceChange::Remove(model::SourceId::from(uid(
            0x09,
        )))),
        engine::Operation::SetExtension(engine::ExtensionChange::Set {
            namespace: "com.example".into(),
            key: "panel".into(),
            value: serde_json::json!({"open": true}),
        }),
        engine::Operation::SetExtension(engine::ExtensionChange::Remove {
            namespace: "com.example".into(),
            key: "panel".into(),
        }),
    ]
}

// ENGINE ADAPTATION: payload constructors below assume the engine change
// types mirror the CONTRACTS.md §5 names. Reconcile here if shapes differ.

fn engine_index() -> model::document::Index {
    model::document::Index {
        id: model::IndexId::from(uid(0x60)),
        name: "customers_email_idx".into(),
        method: Some("btree".into()),
        keys: vec![model::document::IndexKey {
            column: Some(model::ColumnId::from(uid(0x30))),
            direction: Some(model::document::SortDirection::Desc),
            expression: None,
        }],
        includes: vec![],
        predicate: Some("deleted_at IS NULL".into()),
        unique: true,
        vendor_properties: Default::default(),
    }
}

fn sample_constraint() -> model::document::Constraint {
    model::document::Constraint {
        id: model::ConstraintId::from(uid(0x41)),
        kind: model::document::ConstraintKind::PrimaryKey,
        columns: vec![model::ColumnId::from(uid(0x30))],
        name: Some("pk_customers".into()),
        expression: None,
        enforcement: model::document::EnforcementMeta {
            enforced: true,
            validated: true,
        },
    }
}

fn sample_custom_type() -> model::document::CustomType {
    model::document::CustomType {
        id: model::TypeId::from(uid(0x70)),
        schema: None,
        name: "currency_code".into(),
        kind: model::document::CustomTypeKind::Domain,
        definition: Some("CHARACTER(3)".into()),
        dependencies: vec![],
    }
}

fn sample_area() -> model::document::Area {
    model::document::Area {
        id: model::AreaId::from(uid(0x80)),
        parent: None,
        name: "billing".into(),
        color: model::Rgba8 {
            r: 0x22,
            g: 0x44,
            b: 0x88,
            a: 0xff,
        },
        members: vec![model::EntityId::from(uid(0x10))],
        rect: model::Rect {
            origin: point(0, 0),
            size: model::Size {
                w: model::LogicalPx(6400),
                h: model::LogicalPx(4800),
            },
        },
        collapsed: false,
    }
}

fn sample_note() -> model::document::Note {
    model::document::Note {
        id: model::NoteId::from(uid(0x90)),
        text: "check the collation".into(),
        anchor: None,
        style: model::document::NoteStyle {
            color: model::Rgba8 {
                r: 0xff,
                g: 0xee,
                b: 0x00,
                a: 0xff,
            },
            font_size: model::LogicalPx(208),
        },
        rect: model::Rect {
            origin: point(1600, -800),
            size: model::Size {
                w: model::LogicalPx(3200),
                h: model::LogicalPx(1600),
            },
        },
    }
}

#[test]
fn every_operation_variant_round_trips() {
    for operation in all_operations() {
        let wire_operation = operation_to_wire(&operation)
            .unwrap_or_else(|err| panic!("{operation:?} must encode: {err}"));
        sqlly_diagram_protocol::validate::ValidateOneof::validate(&wire_operation)
            .expect("an encoded known variant must validate");
        let decoded = operation_from_wire(wire_operation)
            .unwrap_or_else(|err| panic!("{operation:?} must decode: {err}"));
        assert_eq!(decoded, operation, "operations must round trip exactly");
    }
}

#[test]
fn command_batches_round_trip_with_injected_actor() {
    let batch = engine::CommandBatch {
        diagram_id: model::DiagramId::from(uid(1)),
        command_id: model::CommandId::from(uid(2)),
        actor: model::ActorId::from(uid(0xffff)), // never travels
        base_revision: 12,
        operations: vec![engine::Operation::RenameEntity {
            id: model::EntityId::from(uid(0x10)),
            name: "customers_v2".into(),
        }],
        preconditions: vec![engine::Precondition {
            object_id: engine::ObjectId::from(uid(0x10)),
            field: "name",
            expected_version: 3,
        }],
    };

    let wire_batch = command_batch_to_wire(&batch).unwrap();
    assert!(
        !wire_batch.encode_to_vec().is_empty(),
        "the batch must encode"
    );
    let decoded =
        command_batch_from_wire(wire_batch.clone(), model::ActorId::from(uid(0xabcd))).unwrap();

    assert_eq!(decoded.diagram_id, batch.diagram_id);
    assert_eq!(decoded.command_id, batch.command_id);
    assert_eq!(decoded.base_revision, batch.base_revision);
    assert_eq!(decoded.operations, batch.operations);
    assert_eq!(decoded.preconditions, batch.preconditions);
    assert_eq!(
        decoded.actor.as_uuid(),
        uid(0xabcd),
        "the actor comes from the session context, not the wire"
    );
}

#[test]
fn committed_events_round_trip_with_state_hash() {
    let event = engine::CommittedEvent {
        revision: 13,
        command_id: model::CommandId::from(uid(2)),
        actor: model::ActorId::from(uid(0xffff)),
        operations: vec![engine::Operation::RenameDiagram("renamed".into())],
        state_hash: [0x1f; 32],
    };
    let wire_batch = committed_batch_to_wire(&event).unwrap();
    assert_eq!(wire_batch.state_hash.len(), 32);
    assert_eq!(committed_batch_from_wire(wire_batch).unwrap(), event);
}

#[test]
fn a_committed_batch_with_a_short_state_hash_is_rejected() {
    let mut wire_batch = committed_batch_to_wire(&engine::CommittedEvent {
        revision: 1,
        command_id: model::CommandId::from(uid(2)),
        actor: model::ActorId::from(uid(3)),
        operations: vec![],
        state_hash: [0u8; 32],
    })
    .unwrap();
    wire_batch.state_hash.truncate(16);
    let err = committed_batch_from_wire(wire_batch).unwrap_err();
    assert_eq!(
        err,
        ProtocolError::InvalidLength {
            field: "state_hash",
            expected: 32,
            actual: 16
        }
    );
}

#[test]
fn engine_errors_map_to_rejection_codes() {
    let rejection = rejection_from_error(&engine::DiagramError::RevisionConflict {
        base_revision: 4,
        current_revision: 9,
    });
    assert_eq!(rejection.code(), wire::ErrorCode::RevisionConflict);
    assert_eq!(rejection.current_revision, 9);

    let rejection = rejection_from_error(&engine::DiagramError::PreconditionFailed {
        object: engine::ObjectId::from(uid(0x10)),
        field: engine::fields::NAME,
        expected_version: 0,
        current_version: 2,
        current_value: Some("actual_name".into()),
    });
    assert_eq!(rejection.code(), wire::ErrorCode::PreconditionFailed);
    assert_eq!(rejection.object_ids, vec![uid(0x10).as_bytes().to_vec()]);
    assert_eq!(rejection.current_value.as_deref(), Some("actual_name"));

    let rejection = rejection_from_error(&engine::DiagramError::NotFound {
        object: engine::ObjectId::from(uid(0x20)),
        context: "missing entity",
    });
    assert_eq!(rejection.code(), wire::ErrorCode::NotFound);
    assert_eq!(rejection.object_ids, vec![uid(0x20).as_bytes().to_vec()]);

    let rejection = rejection_from_error(&engine::DiagramError::AlreadyExists {
        object: engine::ObjectId::from(uid(0x21)),
        context: "dup entity",
    });
    assert_eq!(rejection.code(), wire::ErrorCode::AlreadyExists);
    assert_eq!(rejection.object_ids, vec![uid(0x21).as_bytes().to_vec()]);

    assert_eq!(
        rejection_from_error(&engine::DiagramError::EmptyBatch).code(),
        wire::ErrorCode::EmptyBatch
    );
    assert_eq!(
        rejection_from_error(&engine::DiagramError::EmptyChange { context: "x" }).code(),
        wire::ErrorCode::EmptyChange
    );
    assert_eq!(
        rejection_from_error(&engine::DiagramError::InvalidOperation("bad".into())).code(),
        wire::ErrorCode::InvalidOperation
    );
    assert_eq!(
        rejection_from_error(&engine::DiagramError::UnknownPreconditionField("bad")).code(),
        wire::ErrorCode::UnknownPreconditionField
    );
    assert_eq!(
        rejection_from_error(&engine::DiagramError::DuplicateCommand {
            command_id: model::CommandId::from(uid(0x33)),
        })
        .code(),
        wire::ErrorCode::DuplicateCommand
    );
    assert_eq!(
        rejection_from_error(&engine::DiagramError::DiagramMismatch {
            batch_diagram: model::DiagramId::from(uid(1)),
            state_diagram: model::DiagramId::from(uid(2)),
        })
        .code(),
        wire::ErrorCode::DiagramMismatch
    );
    let corrupt = rejection_from_error(&engine::DiagramError::CorruptHistory {
        at_revision: 42,
        reason: "hash mismatch".into(),
    });
    assert_eq!(corrupt.code(), wire::ErrorCode::CorruptHistory);
    assert_eq!(corrupt.current_revision, 42);

    let rejection = rejection_from_error(&engine::DiagramError::UnknownOperation);
    assert_eq!(rejection.code(), wire::ErrorCode::UnknownOperation);

    // Validation failures carry their diagnostics onto the wire, including
    // the typed subject and object_ids.
    let validation = engine::DiagramError::Validation(vec![model::Diagnostic {
        severity: model::Severity::Error,
        code: model::validation::codes::DUPLICATE_ENTITY_NAME,
        message: "customers already exists in public".into(),
        subject: Some(model::SubjectId::Entity(model::EntityId::from(uid(0x10)))),
    }]);
    let rejection = rejection_from_error(&validation);
    assert_eq!(rejection.code(), wire::ErrorCode::ValidationFailed);
    assert_eq!(rejection.diagnostics.len(), 1);
    assert_eq!(rejection.diagnostics[0].code, "duplicate_entity_name");
    assert_eq!(rejection.object_ids, vec![uid(0x10).as_bytes().to_vec()]);
}

#[test]
fn precondition_field_rejects_empty_and_unknown_names() {
    use sqlly_diagram_protocol::convert::engine::precondition_from_wire;

    let empty = wire::Precondition {
        object_id: vec![1u8; 16],
        field: String::new(),
        expected_version: 0,
    };
    assert!(matches!(
        precondition_from_wire(empty),
        Err(ProtocolError::InvalidField { field: "field", .. })
    ));

    let unknown = wire::Precondition {
        object_id: vec![1u8; 16],
        field: "not_a_real_field".into(),
        expected_version: 0,
    };
    assert!(matches!(
        precondition_from_wire(unknown),
        Err(ProtocolError::InvalidField { field: "field", .. })
    ));
}

#[test]
fn extension_bag_size_and_note_style_reject_malformed_wire_inputs() {
    // Negative Size rejected
    assert!(matches!(
        model::Size::try_from(wire::Size { w: -1, h: 16 }),
        Err(ProtocolError::InvalidField { field: "w", .. })
    ));
    assert!(matches!(
        model::Size::try_from(wire::Size { w: 16, h: -1 }),
        Err(ProtocolError::InvalidField { field: "h", .. })
    ));

    // Zero or negative NoteStyle.font_size rejected
    assert!(matches!(
        model::NoteStyle::try_from(wire::NoteStyle {
            color_rgba: 0xffffffff,
            font_size: 0,
        }),
        Err(ProtocolError::InvalidField {
            field: "font_size",
            ..
        })
    ));
    assert!(matches!(
        model::NoteStyle::try_from(wire::NoteStyle {
            color_rgba: 0xffffffff,
            font_size: -16,
        }),
        Err(ProtocolError::InvalidField {
            field: "font_size",
            ..
        })
    ));

    // ExtensionBag duplicate namespace rejected
    let dup_ns = wire::ExtensionBag {
        namespaces: vec![
            wire::ExtensionNamespace {
                name: "com.example".into(),
                fields: vec![],
            },
            wire::ExtensionNamespace {
                name: "com.example".into(),
                fields: vec![],
            },
        ],
    };
    assert_eq!(
        model::ExtensionBag::try_from(dup_ns).unwrap_err(),
        ProtocolError::DuplicateKey {
            field: "namespaces"
        }
    );

    // ExtensionBag duplicate key rejected
    let dup_key = wire::ExtensionBag {
        namespaces: vec![wire::ExtensionNamespace {
            name: "com.example".into(),
            fields: vec![
                wire::ExtensionField {
                    key: "k".into(),
                    value_json: b"1".to_vec(),
                },
                wire::ExtensionField {
                    key: "k".into(),
                    value_json: b"2".to_vec(),
                },
            ],
        }],
    };
    assert_eq!(
        model::ExtensionBag::try_from(dup_key).unwrap_err(),
        ProtocolError::DuplicateKey { field: "fields" }
    );

    // Oversized raw value_json rejected BEFORE JSON parsing (invalid JSON bytes
    // over MAX_VALUE_BYTES must fail with TooLarge, not InvalidField).
    let oversized_garbage = wire::ExtensionBag {
        namespaces: vec![wire::ExtensionNamespace {
            name: "com.example".into(),
            fields: vec![wire::ExtensionField {
                key: "big".into(),
                value_json: vec![b'{'; model::extensions::MAX_VALUE_BYTES + 1],
            }],
        }],
    };
    assert!(matches!(
        model::ExtensionBag::try_from(oversized_garbage),
        Err(ProtocolError::TooLarge {
            message: "ExtensionField.value_json",
            ..
        })
    ));
}

#[test]
fn an_unknown_operation_variant_never_becomes_a_noop() {
    // The full path of Spec §6.2's "unknown command variants must fail
    // explicitly": a future operation inside an otherwise valid batch is
    // rejected at the conversion, matching the validate-layer rejection.
    let mut wire_batch = wire::CommandBatch {
        diagram_id: vec![1u8; 16],
        command_id: vec![2u8; 16],
        base_revision: 0,
        operations: vec![wire::Operation { kind: None }],
        preconditions: vec![],
    };
    wire_batch.operations.push(wire::Operation { kind: None });
    let err = command_batch_from_wire(wire_batch, model::ActorId::from(uid(9))).unwrap_err();
    assert_eq!(
        err,
        ProtocolError::UnknownVariant {
            message: "Operation"
        }
    );
}
