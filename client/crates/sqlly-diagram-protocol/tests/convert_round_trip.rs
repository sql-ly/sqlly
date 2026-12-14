//! Round trips between the canonical `sqlly-diagram-model` types and the
//! wire `Document`/record messages (feature `convert`).
//!
//! The encode direction borrows model state; the decode direction validates
//! everything the wire types cannot express: UUID lengths, unknown enum
//! values, duplicate entry keys, entry/record id agreement, coordinate
//! bounds. Each rejection rule gets its own test.

#![cfg(feature = "convert")]

use prost::Message as _;
use sqlly_diagram_model as model;
use sqlly_diagram_protocol::error::ProtocolError;
use sqlly_diagram_protocol::wire;
use std::collections::BTreeMap;

fn uid(n: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(n)
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> model::Rgba8 {
    model::Rgba8 { r, g, b, a }
}

/// A small but complete diagram touching every record kind.
fn sample_diagram() -> model::Diagram {
    let mut diagram = model::Diagram::new(
        model::DiagramId::from(uid(1)),
        "billing",
        model::Dialect::Postgres,
    );
    diagram.format_version = model::FORMAT_VERSION;

    diagram.sources.insert(
        model::SourceId::from(uid(0x50)),
        model::SourceDescriptor {
            engine: "postgres".into(),
            catalog: "appdb".into(),
            connection_ref: None,
            snapshot_fingerprint: [7u8; 32],
            capabilities: model::SourceCapabilities {
                supports_schemas: true,
                supports_indexes: true,
                supports_custom_types: false,
                supports_materialized_views: false,
                supports_check_constraints: true,
                supports_referential_actions: true,
            },
        },
    );

    diagram.schemas.insert(
        model::SchemaId::from(uid(0x11)),
        model::Schema {
            id: model::SchemaId::from(uid(0x11)),
            source: Some(model::SourceId::from(uid(0x50))),
            name: "public".into(),
            comment: None,
            comparison: model::NameComparison::CaseSensitive,
        },
    );

    let column_id = model::ColumnId::from(uid(0x30));
    let entity_id = model::EntityId::from(uid(0x10));
    let constraint_id = model::ConstraintId::from(uid(0x41));
    let mut entity = model::Entity {
        id: entity_id,
        schema: model::SchemaId::from(uid(0x11)),
        kind: model::EntityKind::Table,
        name: "customers".into(),
        columns: vec![column_id],
        column_data: BTreeMap::new(),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: Some("mailing list members".into()),
        definition: None,
        source_identity: Some(model::SourceIdentity {
            source: model::SourceId::from(uid(0x50)),
            qualified_name: "public.customers".into(),
            object_ref: Some("2451793".into()),
            fingerprint: [9u8; 32],
        }),
    };
    entity.column_data.insert(
        column_id,
        model::Column {
            id: column_id,
            name: "email".into(),
            ordinal: 1,
            normalized_type: "character varying".into(),
            raw_type: "varchar(255)".into(),
            length: Some(255),
            precision: None,
            scale: None,
            nullable: false,
            default: Some(model::DefaultExpr::Literal("'n/a'".into())),
            generation: Some(model::GenerationKind::Computed { stored: true }),
            collation: None,
            comment: None,
        },
    );
    entity.constraints.insert(
        constraint_id,
        model::Constraint {
            id: constraint_id,
            kind: model::ConstraintKind::ForeignKey {
                ref_entity: model::EntityId::from(uid(0x12)),
                ref_columns: vec![model::ColumnId::from(uid(0x31))],
                on_delete: Some(model::ReferentialAction::Restrict),
                on_update: None,
            },
            columns: vec![column_id],
            name: Some("fk_customers_region".into()),
            expression: None,
            enforcement: model::EnforcementMeta {
                enforced: true,
                validated: true,
            },
        },
    );
    entity.indexes.insert(
        model::IndexId::from(uid(0x60)),
        model::Index {
            id: model::IndexId::from(uid(0x60)),
            name: "customers_email_idx".into(),
            method: Some("btree".into()),
            keys: vec![model::IndexKey {
                column: Some(column_id),
                direction: Some(model::SortDirection::Desc),
                expression: None,
            }],
            includes: vec![],
            predicate: Some("deleted_at IS NULL".into()),
            unique: true,
            vendor_properties: BTreeMap::from([("fillfactor".to_owned(), "80".to_owned())]),
        },
    );
    diagram.entities.insert(entity_id, entity);

    diagram.custom_types.insert(
        model::TypeId::from(uid(0x70)),
        model::CustomType {
            id: model::TypeId::from(uid(0x70)),
            schema: Some(model::SchemaId::from(uid(0x11))),
            name: "currency_code".into(),
            kind: model::CustomTypeKind::Domain,
            definition: Some("CHARACTER(3)".into()),
            dependencies: vec![],
        },
    );

    let area_id = model::AreaId::from(uid(0x80));
    diagram.areas.insert(
        area_id,
        model::Area {
            id: area_id,
            parent: None,
            name: "billing".into(),
            color: rgba(0x22, 0x44, 0x88, 0xff),
            members: vec![model::EntityId::from(uid(0x10))],
            rect: model::Rect {
                origin: model::Point {
                    x: model::LogicalPx(0),
                    y: model::LogicalPx(0),
                },
                size: model::Size {
                    w: model::LogicalPx(6400),
                    h: model::LogicalPx(4800),
                },
            },
            collapsed: false,
        },
    );

    diagram.notes.insert(
        model::NoteId::from(uid(0x90)),
        model::Note {
            id: model::NoteId::from(uid(0x90)),
            text: "check the collation".into(),
            anchor: Some(model::NoteAnchor::Column(
                model::EntityId::from(uid(0x10)),
                model::ColumnId::from(uid(0x30)),
            )),
            style: model::NoteStyle {
                color: rgba(0xff, 0xee, 0x00, 0xff),
                font_size: model::LogicalPx(208),
            },
            rect: model::Rect {
                origin: model::Point {
                    x: model::LogicalPx(1600),
                    y: model::LogicalPx(-800),
                },
                size: model::Size {
                    w: model::LogicalPx(3200),
                    h: model::LogicalPx(1600),
                },
            },
        },
    );

    diagram.layout.positions.insert(
        model::EntityId::from(uid(0x10)),
        model::Point {
            x: model::LogicalPx(-160),
            y: model::LogicalPx(240),
        },
    );
    diagram.layout.sizes.insert(
        model::EntityId::from(uid(0x10)),
        model::Size {
            w: model::LogicalPx(2400),
            h: model::LogicalPx(3200),
        },
    );
    diagram.layout.display_modes.insert(
        model::EntityId::from(uid(0x10)),
        model::DisplayMode::Expanded,
    );
    diagram.layout.entity_colors.insert(
        model::EntityId::from(uid(0x10)),
        rgba(0x10, 0x20, 0x30, 0x40),
    );
    diagram.layout.edge_waypoints.insert(
        model::RelationshipId::from(uid(0x40)),
        vec![model::Point {
            x: model::LogicalPx(800),
            y: model::LogicalPx(-400),
        }],
    );
    diagram.layout.z_order = vec![model::EntityId::from(uid(0x10))];

    diagram
        .extensions
        .insert(
            "com.example",
            "pinned",
            serde_json::json!({ "row": 3, "note": null }),
        )
        .expect("the sample extension is within limits");

    diagram.relationships.insert(
        model::RelationshipId::from(uid(0x40)),
        model::Relationship {
            id: model::RelationshipId::from(uid(0x40)),
            source_entity: model::EntityId::from(uid(0x10)),
            target_entity: model::EntityId::from(uid(0x12)),
            column_pairs: vec![(
                model::ColumnId::from(uid(0x30)),
                model::ColumnId::from(uid(0x31)),
            )],
            kind: model::RelationshipKind::ForeignKey,
            cardinality: model::Cardinality::ManyToOne,
            on_delete: Some(model::ReferentialAction::SetNull),
            on_update: None,
            provenance: model::Provenance::Imported {
                source: model::SourceId::from(uid(0x50)),
                constraint: Some(model::ConstraintId::from(uid(0x41))),
            },
            constraint_name: Some("fk_customers_region".into()),
        },
    );

    diagram
}

#[test]
fn absent_optional_enums_round_trip_as_none() {
    // A plain column (`generation: None`) and an engine-default index key
    // (`direction: None`) are the common case. The wire stores both as
    // zero-valued implicit-presence enums, which prost never serializes —
    // so decode must treat absent/zero as `None`, not as an unknown value.
    let mut diagram = sample_diagram();
    let (entity_id, entity) = diagram.entities.iter_mut().next().unwrap();
    for column in entity.column_data.values_mut() {
        column.generation = None;
    }
    for index in entity.indexes.values_mut() {
        for key in &mut index.keys {
            key.direction = None;
        }
    }
    let _ = entity_id;

    let wire_document = wire::Document::try_from(&diagram).expect("a valid diagram encodes");
    let decoded: model::Diagram = wire_document.try_into().expect("decodes");
    assert_eq!(decoded, diagram, "absent optional enums decode as None");
}

#[test]
fn document_round_trips_through_the_model() {
    let diagram = sample_diagram();
    let wire_document = wire::Document::try_from(&diagram).expect("a valid diagram encodes");
    let decoded: model::Diagram = wire_document
        .clone()
        .try_into()
        .expect("a valid wire document decodes");
    assert_eq!(
        decoded, diagram,
        "decode(encode(diagram)) must equal the diagram"
    );

    // Canonical bytes: re-encoding the decoded diagram is byte-identical.
    let re_encoded = wire::Document::try_from(&decoded).unwrap();
    assert_eq!(
        re_encoded.encode_to_vec(),
        wire_document.encode_to_vec(),
        "the wire encoding must be canonical"
    );
}

#[test]
fn wire_entries_may_arrive_unsorted_and_reencode_canonically() {
    let diagram = sample_diagram();
    let mut wire_document = wire::Document::try_from(&diagram).unwrap();
    // Reverse the entity entry order: a foreign sender's ordering must not
    // survive into the model (BTreeMaps) or the re-encode.
    wire_document.entities.reverse();

    let decoded: model::Diagram = wire_document.try_into().unwrap();
    let re_encoded = wire::Document::try_from(&decoded).unwrap();
    let canonical = wire::Document::try_from(&diagram).unwrap();
    assert_eq!(
        re_encoded.encode_to_vec(),
        canonical.encode_to_vec(),
        "decode must canonicalize entry order"
    );
}

#[test]
fn duplicate_entry_keys_are_rejected() {
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    wire_document.schemas.push(wire_document.schemas[0].clone());
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert_eq!(err, ProtocolError::DuplicateKey { field: "schemas" });
}

#[test]
fn entry_keys_must_agree_with_record_ids() {
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    wire_document.schemas[0].id = vec![1u8; 16]; // no longer the record's id
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::InvalidField {
            field: "schemas",
            ..
        }
    ));
}

#[test]
fn unknown_dialect_values_are_rejected_not_defaulted() {
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    wire_document.dialect = 99;
    let err =
        <wire::Document as TryInto<model::Diagram>>::try_into(wire_document.clone()).unwrap_err();
    assert_eq!(
        err,
        ProtocolError::UnknownEnumValue {
            field: "dialect",
            value: 99
        }
    );
    wire_document.dialect = 0; // the unspecified sentinel is equally rejected
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert_eq!(
        err,
        ProtocolError::UnknownEnumValue {
            field: "dialect",
            value: 0
        }
    );
}

#[test]
fn out_of_range_coordinates_are_rejected_in_both_directions() {
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    let position = wire_document.layout.as_mut().unwrap().positions[0]
        .position
        .as_mut()
        .unwrap();
    position.x = model::LogicalPx::MAX_UNITS + 1;
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::CoordinateOutOfRange { field: "x", .. }
    ));

    // And on the encode side: a hand-built model with out-of-range units.
    let mut diagram = sample_diagram();
    let entity = model::EntityId::from(uid(0x10));
    diagram.layout.positions.insert(
        entity,
        model::Point {
            x: model::LogicalPx(model::LogicalPx::MAX_UNITS + 1),
            y: model::LogicalPx(0),
        },
    );
    let err = wire::Document::try_from(&diagram).unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::CoordinateOutOfRange { field: "x", .. }
    ));
}

#[test]
fn extensions_preserve_unknown_json_verbatim() {
    let mut diagram = sample_diagram();
    let payload = serde_json::json!({
        "vendor_flags": [1, 2, 5],
        "nested": { "z": null, "a": true },
        "text": "❤ preserved"
    });
    diagram
        .extensions
        .insert("io.acme.widget", "flags", payload.clone())
        .unwrap();

    let wire_document = wire::Document::try_from(&diagram).unwrap();
    let decoded: model::Diagram = wire_document.try_into().unwrap();
    assert_eq!(
        decoded.extensions.get("io.acme.widget", "flags"),
        Some(&payload),
        "extension entries survive verbatim"
    );
}

#[test]
fn extension_limits_are_enforced_on_decode() {
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    // An oversized extension value is rejected before JSON parsing, surfaced
    // as `ProtocolError::TooLarge`.
    let oversized = "x".repeat(17 * 1024);
    wire_document.extensions.as_mut().unwrap().namespaces[0]
        .fields
        .push(wire::ExtensionField {
            key: "huge".into(),
            value_json: serde_json::to_vec(&serde_json::json!({ "blob": oversized })).unwrap(),
        });
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::TooLarge {
            message: "ExtensionField.value_json",
            ..
        }
    ));
}

#[test]
fn short_ids_inside_records_are_rejected_by_name() {
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    // Corrupt one nested column id.
    let entity = wire_document.entities[0].value.as_mut().unwrap();
    entity.columns[0] = vec![3u8; 15];
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert_eq!(
        err,
        ProtocolError::InvalidUuid {
            field: "columns",
            len: 15
        }
    );
}

#[test]
fn geometry_and_value_records_round_trip() {
    let point = model::Point {
        x: model::LogicalPx(-160),
        y: model::LogicalPx(240),
    };
    let wire_point = wire::Point::try_from(&point).unwrap();
    assert_eq!(model::Point::try_from(wire_point).unwrap(), point);

    let expr = model::DefaultExpr::Expression("now()".into());
    let wire_expr = wire::DefaultExpr::try_from(&expr).unwrap();
    assert_eq!(model::DefaultExpr::try_from(wire_expr).unwrap(), expr);

    let provenance = model::Provenance::Imported {
        source: model::SourceId::from(uid(0x50)),
        constraint: None,
    };
    let wire_provenance = wire::Provenance::try_from(&provenance).unwrap();
    assert_eq!(
        model::Provenance::try_from(wire_provenance).unwrap(),
        provenance
    );

    let anchor = model::NoteAnchor::Entity(model::EntityId::from(uid(0x10)));
    let wire_anchor = wire::NoteAnchor::try_from(&anchor).unwrap();
    assert_eq!(model::NoteAnchor::try_from(wire_anchor).unwrap(), anchor);
}

#[test]
fn foreign_key_constraints_round_trip_with_actions() {
    let constraint = model::Constraint {
        id: model::ConstraintId::from(uid(0x41)),
        kind: model::ConstraintKind::ForeignKey {
            ref_entity: model::EntityId::from(uid(0x12)),
            ref_columns: vec![
                model::ColumnId::from(uid(0x31)),
                model::ColumnId::from(uid(0x32)),
            ],
            on_delete: Some(model::ReferentialAction::Cascade),
            on_update: Some(model::ReferentialAction::SetDefault),
        },
        columns: vec![
            model::ColumnId::from(uid(0x30)),
            model::ColumnId::from(uid(0x33)),
        ],
        name: None,
        expression: None,
        enforcement: model::EnforcementMeta {
            enforced: true,
            validated: false,
        },
    };
    let wire_constraint = wire::Constraint::try_from(&constraint).unwrap();
    assert_eq!(
        model::Constraint::try_from(wire_constraint).unwrap(),
        constraint,
        "composite foreign keys with referential actions must survive"
    );
}

#[test]
fn a_wire_document_missing_required_payloads_is_rejected() {
    // A layout entry without its point.
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    wire_document.layout.as_mut().unwrap().positions[0].position = None;
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::InvalidField {
            field: "position",
            ..
        }
    ));

    // A schema entry without its record.
    let mut wire_document = wire::Document::try_from(&sample_diagram()).unwrap();
    wire_document.schemas[0].value = None;
    let err = <wire::Document as TryInto<model::Diagram>>::try_into(wire_document).unwrap_err();
    assert!(matches!(
        err,
        ProtocolError::InvalidField { field: "value", .. }
    ));
}
