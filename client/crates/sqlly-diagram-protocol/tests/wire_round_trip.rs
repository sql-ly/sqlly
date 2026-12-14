//! Serialize/decode round trips for every `sqlly.diagram.v1` message.
//!
//! Every message type in both proto files gets: encode → decode → value
//! equality, plus a canonical re-encode check (`decode(encode(x))`
//! re-encodes to the same bytes). The re-encode check catches fields that are
//! written but never read back (prost would silently drop them on decode,
//! and the byte comparison fails).

use sqlly_diagram_protocol::wire;
use sqlly_diagram_protocol::wire::{
    area_change, client_envelope, constraint_change, default_expr, index_change, note_anchor,
    note_change, operation, provenance, server_envelope, snapshot_response, subject, type_change,
};

/// A valid 16-byte UUID payload, distinct per `n`.
fn id_bytes(n: u128) -> Vec<u8> {
    uuid_to_vec(uuid::Uuid::from_u128(n))
}

fn uuid_to_vec(id: uuid::Uuid) -> Vec<u8> {
    id.as_bytes().as_slice().to_vec()
}

fn round_trip<T>(message: T)
where
    T: prost::Message + Default + PartialEq + std::fmt::Debug,
{
    let encoded = message.encode_to_vec();
    let decoded = T::decode(encoded.as_slice()).expect("decode must succeed for a valid message");
    assert_eq!(decoded, message, "decode(encode(x)) must equal x");
    let re_encoded = decoded.encode_to_vec();
    assert_eq!(
        re_encoded, encoded,
        "encode(decode(encode(x))) must be byte-identical"
    );
}

// ---------------------------------------------------------------------------
// Handshake, snapshots, changes
// ---------------------------------------------------------------------------

#[test]
fn open_room_round_trips() {
    round_trip(wire::OpenRoomRequest {
        diagram_id: id_bytes(1),
        protocol_major: 1,
        protocol_minor: 0,
        last_revision: 42,
        capability_mask: sqlly_diagram_protocol::capability::KNOWN_MASK,
    });
    round_trip(wire::OpenRoomResponse {
        session_id: id_bytes(2),
        revision: 42,
        protocol_minor: 0,
        snapshot_required: true,
        capability_mask: sqlly_diagram_protocol::capability::KNOWN_MASK,
        role: wire::SessionRole::Editor as i32,
        color_rgba: 0x33_99_ff_ff,
    });
}

#[test]
fn snapshot_messages_round_trip() {
    round_trip(wire::SnapshotRequest {
        diagram_id: id_bytes(1),
        page_size: 4,
        page_token: Some(vec![9u8; 8]),
    });

    round_trip(wire::SnapshotResponse {
        revision: 7,
        sha256: vec![3u8; 32],
        payload: Some(snapshot_response::Payload::Document(vec![1, 2, 3])),
    });
    round_trip(wire::SnapshotResponse {
        revision: 7,
        sha256: vec![3u8; 32],
        payload: Some(snapshot_response::Payload::Page(wire::SnapshotPage {
            revision: 7,
            chunks: vec![
                wire::SnapshotChunk {
                    chunk_index: 2,
                    chunk_count: 5,
                    data: vec![4u8; 64],
                },
                wire::SnapshotChunk {
                    chunk_index: 3,
                    chunk_count: 5,
                    data: vec![5u8; 64],
                },
            ],
            sha256: vec![3u8; 32],
            final_page: false,
            next_page_token: Some(vec![8u8; 8]),
        })),
    });
    round_trip(wire::SnapshotPage {
        revision: 1,
        chunks: vec![wire::SnapshotChunk::default()],
        sha256: vec![0u8; 32],
        final_page: true,
        next_page_token: None,
    });
    round_trip(wire::SnapshotChunk {
        chunk_index: 0,
        chunk_count: 1,
        data: vec![7u8; 16],
    });
}

#[test]
fn changes_replay_round_trips() {
    round_trip(wire::ChangesRequest {
        diagram_id: id_bytes(1),
        after_revision: 10,
        limit: 100,
    });
    let batch = sample_committed_batch(11);
    round_trip(wire::ChangesResponse {
        events: vec![batch.clone()],
        snapshot_required: false,
    });
    round_trip(batch);
}

// ---------------------------------------------------------------------------
// Commands and operations — one round trip per Operation variant
// ---------------------------------------------------------------------------

fn sample_committed_batch(revision: u64) -> wire::CommittedBatch {
    wire::CommittedBatch {
        revision,
        command_id: id_bytes(0x100),
        actor_id: id_bytes(0x101),
        operations: vec![wire::Operation {
            kind: Some(operation::Kind::RenameDiagram("fact_tables".into())),
        }],
        state_hash: vec![5u8; 32],
    }
}

#[test]
fn command_batch_round_trips() {
    round_trip(wire::CommandBatch {
        diagram_id: id_bytes(1),
        command_id: id_bytes(2),
        base_revision: 5,
        operations: vec![wire::Operation {
            kind: Some(operation::Kind::RenameEntity(wire::RenameEntity {
                entity_id: id_bytes(3),
                name: "customers".into(),
            })),
        }],
        preconditions: vec![wire::Precondition {
            object_id: id_bytes(3),
            field: "name".into(),
            expected_version: 2,
        }],
    });
}

#[test]
fn operation_all_variants_round_trip() {
    let point = wire::Point { x: -160, y: 240 };
    let column = wire::Column {
        id: id_bytes(0x30),
        name: "email".into(),
        ordinal: 2,
        normalized_type: "character varying".into(),
        raw_type: "varchar(50)".into(),
        length: Some(50),
        precision: None,
        scale: None,
        nullable: false,
        default_expr: Some(wire::DefaultExpr {
            kind: Some(default_expr::Kind::Literal("'n/a'".into())),
        }),
        generation: wire::GenerationKind::Identity as i32,
        collation: None,
        comment: None,
    };
    let entity = wire::Entity {
        id: id_bytes(0x10),
        schema: id_bytes(0x11),
        kind: wire::EntityKind::Table as i32,
        name: "customers".into(),
        columns: vec![id_bytes(0x30)],
        column_data: vec![wire::ColumnEntry {
            id: id_bytes(0x30),
            value: Some(column.clone()),
        }],
        constraints: vec![],
        indexes: vec![],
        comment: None,
        definition: None,
        source_identity: None,
    };
    let relationship = wire::Relationship {
        id: id_bytes(0x40),
        source_entity: id_bytes(0x10),
        target_entity: id_bytes(0x12),
        column_pairs: vec![wire::ColumnPair {
            source_column: id_bytes(0x30),
            target_column: id_bytes(0x31),
        }],
        kind: wire::RelationshipKind::ForeignKey as i32,
        cardinality: wire::Cardinality::ManyToOne as i32,
        on_delete: Some(wire::ReferentialAction::Restrict as i32),
        on_update: None,
        provenance: Some(wire::Provenance {
            kind: Some(provenance::Kind::Imported(wire::ImportedProvenance {
                source: id_bytes(0x50),
                constraint: Some(id_bytes(0x41)),
            })),
        }),
        constraint_name: Some("fk_customers_region".into()),
    };

    let variants = vec![
        wire::Operation {
            kind: Some(operation::Kind::RenameEntity(wire::RenameEntity {
                entity_id: id_bytes(0x10),
                name: "customers".into(),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::MoveEntities(wire::MoveEntities {
                positions: vec![wire::EntityPosition {
                    entity_id: id_bytes(0x10),
                    position: Some(point),
                }],
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::CreateEntity(entity.clone())),
        },
        wire::Operation {
            kind: Some(operation::Kind::DeleteEntity(wire::DeleteEntity {
                entity_id: id_bytes(0x10),
                cascade: true,
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::InsertColumn(wire::InsertColumn {
                entity_id: id_bytes(0x10),
                column: Some(column.clone()),
                after_column_id: Some(id_bytes(0x31)),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::UpdateColumn(wire::UpdateColumn {
                entity_id: id_bytes(0x10),
                column_id: id_bytes(0x30),
                patch: Some(wire::ColumnPatch {
                    set_fields: vec![
                        wire::ColumnField::Name as i32,
                        wire::ColumnField::Nullable as i32,
                    ],
                    name: Some("email_address".into()),
                    nullable: Some(true),
                    ..wire::ColumnPatch::default()
                }),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::DeleteColumn(wire::DeleteColumn {
                entity_id: id_bytes(0x10),
                column_id: id_bytes(0x30),
                cascade: false,
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::CreateRelationship(relationship.clone())),
        },
        wire::Operation {
            kind: Some(operation::Kind::UpdateRelationship(relationship.clone())),
        },
        wire::Operation {
            kind: Some(operation::Kind::DeleteRelationship(
                wire::DeleteRelationship {
                    relationship_id: id_bytes(0x40),
                },
            )),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetIndex(wire::IndexChange {
                entity_id: id_bytes(0x10),
                change: Some(index_change::Change::Set(wire::Index {
                    id: id_bytes(0x60),
                    name: "customers_email_idx".into(),
                    method: Some("btree".into()),
                    keys: vec![wire::IndexKey {
                        column_id: Some(id_bytes(0x30)),
                        direction: wire::SortDirection::Desc as i32,
                        expression: None,
                    }],
                    includes: vec![id_bytes(0x32)],
                    predicate: Some("WHERE deleted_at IS NULL".into()),
                    unique: true,
                    vendor_properties: [("fillfactor".to_owned(), "80".to_owned())]
                        .into_iter()
                        .collect(),
                })),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetIndex(wire::IndexChange {
                entity_id: id_bytes(0x10),
                change: Some(index_change::Change::Remove(id_bytes(0x60))),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetConstraint(wire::ConstraintChange {
                entity_id: id_bytes(0x10),
                change: Some(constraint_change::Change::Set(wire::Constraint {
                    id: id_bytes(0x41),
                    kind: wire::ConstraintKind::PrimaryKey as i32,
                    columns: vec![id_bytes(0x30)],
                    name: Some("pk_customers".into()),
                    expression: None,
                    enforcement: Some(wire::EnforcementMeta {
                        enforced: true,
                        validated: true,
                    }),
                    referenced_entity: None,
                    referenced_columns: vec![],
                    on_delete: None,
                    on_update: None,
                })),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetCustomType(wire::TypeChange {
                change: Some(type_change::Change::Set(wire::CustomType {
                    id: id_bytes(0x70),
                    schema: Some(id_bytes(0x11)),
                    name: "currency_code".into(),
                    kind: wire::CustomTypeKind::Domain as i32,
                    definition: Some("CHARACTER(3)".into()),
                    dependencies: vec![],
                })),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetCustomType(wire::TypeChange {
                change: Some(type_change::Change::Remove(id_bytes(0x70))),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetArea(wire::AreaChange {
                change: Some(area_change::Change::Set(wire::Area {
                    id: id_bytes(0x80),
                    parent: None,
                    name: "billing".into(),
                    color_rgba: 0x22_44_88_ff,
                    members: vec![id_bytes(0x10)],
                    rect: Some(wire::Rect {
                        origin: Some(point),
                        size: Some(wire::Size { w: 6400, h: 4800 }),
                    }),
                    collapsed: false,
                })),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetArea(wire::AreaChange {
                change: Some(area_change::Change::Remove(id_bytes(0x80))),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetNote(wire::NoteChange {
                change: Some(note_change::Change::Set(wire::Note {
                    id: id_bytes(0x90),
                    text: "check the collation".into(),
                    anchor: None,
                    style: Some(wire::NoteStyle {
                        color_rgba: 0xff_ee_00_ff,
                        font_size: 208,
                    }),
                    rect: Some(wire::Rect {
                        origin: Some(wire::Point { x: 1600, y: -800 }),
                        size: Some(wire::Size { w: 3200, h: 1600 }),
                    }),
                })),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetPresentation(wire::PresentationChange {
                display_modes: vec![wire::DisplayModeEntry {
                    entity_id: id_bytes(0x10),
                    mode: wire::DisplayMode::Compact as i32,
                }],
                entity_colors: vec![wire::EntityColorEntry {
                    entity_id: id_bytes(0x10),
                    rgba: 0xff_88_00_ff,
                }],
                edge_waypoints: vec![wire::WaypointsEntry {
                    relationship_id: id_bytes(0x40),
                    points: vec![point],
                }],
                z_order: vec![id_bytes(0x10), id_bytes(0x12)],
                sizes: vec![wire::SizeEntry {
                    entity_id: id_bytes(0x10),
                    size: Some(wire::Size { w: 2400, h: 1200 }),
                }],
                clear_positions: vec![id_bytes(0x12)],
                clear_sizes: vec![],
                clear_display_modes: vec![],
                clear_entity_colors: vec![],
                clear_edge_waypoints: vec![],
                clear_z_order: false,
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::RenameDiagram("billing_model".into())),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetSchema(wire::SchemaChange {
                change: Some(wire::schema_change::Change::Remove(id_bytes(0x11))),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::UpdateEntity(wire::UpdateEntity {
                entity_id: id_bytes(0x10),
                patch: Some(wire::EntityPatch {
                    set_fields: vec![wire::EntityField::Comment as i32],
                    comment: Some("updated".into()),
                    ..wire::EntityPatch::default()
                }),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::ReorderColumns(wire::ReorderColumns {
                entity_id: id_bytes(0x10),
                columns: vec![id_bytes(0x31), id_bytes(0x30)],
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::MoveArea(wire::MoveArea {
                area_id: id_bytes(0x80),
                dx: 160,
                dy: -80,
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetSource(wire::SourceChange {
                change: Some(wire::source_change::Change::Remove(id_bytes(0x09))),
            })),
        },
        wire::Operation {
            kind: Some(operation::Kind::SetExtension(wire::ExtensionChange {
                change: Some(wire::extension_change::Change::Set(wire::ExtensionSet {
                    namespace: "com.example".into(),
                    key: "k".into(),
                    value_json: br#"{"a":1}"#.to_vec(),
                })),
            })),
        },
    ];

    for variant in variants {
        // The typed payload must survive decode, and validate must see a kind.
        round_trip(variant.clone());
        sqlly_diagram_protocol::validate::ValidateOneof::validate(&variant)
            .expect("a decoded known variant must validate");
    }
}

// ---------------------------------------------------------------------------
// Command results, rejections, diagnostics
// ---------------------------------------------------------------------------

#[test]
fn command_result_round_trips() {
    round_trip(wire::CommandResult {
        command_id: id_bytes(2),
        revision: 6,
        result: Some(wire::command_result::Result::Accepted(true)),
    });
    round_trip(wire::CommandResult {
        command_id: id_bytes(2),
        revision: 6,
        result: Some(wire::command_result::Result::Rejected(wire::Rejection {
            code: wire::ErrorCode::RevisionConflict as i32,
            message: "base revision 5 is stale".into(),
            object_ids: vec![id_bytes(3)],
            diagnostics: vec![wire::Diagnostic {
                severity: wire::DiagnosticSeverity::Error as i32,
                code: "duplicate_entity_name".into(),
                message: "customers already exists".into(),
                subject: Some(wire::Subject {
                    kind: Some(subject::Kind::Entity(id_bytes(0x10))),
                }),
            }],
            current_revision: 8,
            current_value: Some("latest".into()),
        })),
    });
}

// ---------------------------------------------------------------------------
// Presence, resume, heartbeat, resync, envelopes
// ---------------------------------------------------------------------------

#[test]
fn presence_messages_round_trip() {
    round_trip(wire::Cursor {
        x: -3200,
        y: 800,
        visible: true,
    });
    round_trip(wire::Presence {
        sequence: 4,
        cursor: Some(wire::Cursor {
            x: 160,
            y: -80,
            visible: false,
        }),
        selection: vec![id_bytes(0x10), id_bytes(0x12)],
        drag_preview: Some(wire::EntityPosition {
            entity_id: id_bytes(0x10),
            position: Some(wire::Point { x: 480, y: 960 }),
        }),
    });
    round_trip(wire::PresenceEvent {
        session_id: id_bytes(2),
        display_name: "matt".into(),
        presence: Some(wire::Presence::default()),
        departed: true,
    });
}

#[test]
fn envelopes_round_trip_all_bodies() {
    use client_envelope::Body as Client;
    use server_envelope::Body as Server;

    for body in [
        Client::Command(wire::CommandBatch {
            diagram_id: id_bytes(1),
            command_id: id_bytes(2),
            base_revision: 0,
            operations: vec![],
            preconditions: vec![],
        }),
        Client::Presence(wire::Presence::default()),
        Client::Resume(wire::Resume {
            last_revision: 12,
            pending_command_ids: vec![id_bytes(2), id_bytes(3)],
        }),
        Client::Ping(wire::Heartbeat { nonce: 99 }),
    ] {
        round_trip(wire::ClientEnvelope { body: Some(body) });
    }
    for body in [
        Server::Commit(sample_committed_batch(9)),
        Server::Result(wire::CommandResult {
            command_id: id_bytes(2),
            revision: 9,
            result: Some(wire::command_result::Result::Accepted(true)),
        }),
        Server::Presence(wire::PresenceEvent::default()),
        Server::Resync(wire::ResyncRequired {
            revision: 4,
            reason: "replay log compacted".into(),
        }),
        Server::Pong(wire::Heartbeat { nonce: 99 }),
    ] {
        round_trip(wire::ServerEnvelope { body: Some(body) });
    }
}

// ---------------------------------------------------------------------------
// Document and records
// ---------------------------------------------------------------------------

#[test]
fn geometry_round_trips() {
    round_trip(wire::Point { x: -16, y: 32 });
    round_trip(wire::Size { w: 0, h: 65536 });
    round_trip(wire::Rect {
        origin: Some(wire::Point { x: 1, y: 2 }),
        size: Some(wire::Size { w: 3, h: 4 }),
    });
}

#[test]
fn value_types_round_trip() {
    round_trip(wire::DefaultExpr {
        kind: Some(default_expr::Kind::Literal("42".into())),
    });
    round_trip(wire::DefaultExpr {
        kind: Some(default_expr::Kind::Expression("now()".into())),
    });
    round_trip(wire::Provenance {
        kind: Some(provenance::Kind::UserCreated(
            wire::UserCreatedProvenance {},
        )),
    });
    round_trip(wire::Provenance {
        kind: Some(provenance::Kind::Inferred(wire::InferredProvenance {})),
    });
    round_trip(wire::Provenance {
        kind: Some(provenance::Kind::Imported(wire::ImportedProvenance {
            source: id_bytes(0x50),
            constraint: None,
        })),
    });
    round_trip(wire::NoteAnchor {
        kind: Some(note_anchor::Kind::Entity(wire::note_anchor::EntityAnchor {
            entity_id: id_bytes(0x10),
        })),
    });
    round_trip(wire::NoteAnchor {
        kind: Some(note_anchor::Kind::Column(wire::note_anchor::ColumnAnchor {
            entity_id: id_bytes(0x10),
            column_id: id_bytes(0x30),
        })),
    });
    round_trip(wire::NoteStyle {
        color_rgba: 0x10_20_30_40,
        font_size: 208,
    });
    round_trip(wire::SourceCapabilities {
        supports_schemas: true,
        supports_indexes: true,
        supports_custom_types: false,
        supports_materialized_views: false,
        supports_check_constraints: true,
        supports_referential_actions: true,
    });
    round_trip(wire::EnforcementMeta {
        enforced: true,
        validated: false,
    });
    round_trip(wire::SourceIdentity {
        source: id_bytes(0x50),
        qualified_name: "dbo.customers".into(),
        object_ref: Some("2451793".into()),
        fingerprint: vec![1u8; 32],
    });
    round_trip(wire::IndexKey {
        column_id: None,
        direction: wire::SortDirection::Asc as i32,
        expression: Some("lower(email)".into()),
    });
    round_trip(wire::ColumnPair {
        source_column: id_bytes(0x30),
        target_column: id_bytes(0x31),
    });
}

#[test]
fn full_document_round_trips() {
    let document = sample_document();
    round_trip(document);
}

/// A small but complete document: one source, schema, entity with a column,
/// constraint and index, one relationship, custom type, area, note, layout
/// and one namespaced extension field.
pub(crate) fn sample_document() -> wire::Document {
    let entity_id = id_bytes(0x10);
    let column_id = id_bytes(0x30);
    let relationship_id = id_bytes(0x40);
    wire::Document {
        id: id_bytes(1),
        format_version: 1,
        name: "billing".into(),
        dialect: wire::Dialect::Postgres as i32,
        sources: vec![wire::SourceEntry {
            id: id_bytes(0x50),
            value: Some(wire::SourceDescriptor {
                engine: "postgres".into(),
                catalog: "appdb".into(),
                connection_ref: None,
                snapshot_fingerprint: vec![2u8; 32],
                capabilities: Some(wire::SourceCapabilities {
                    supports_schemas: true,
                    ..wire::SourceCapabilities::default()
                }),
            }),
        }],
        schemas: vec![wire::SchemaEntry {
            id: id_bytes(0x11),
            value: Some(wire::Schema {
                id: id_bytes(0x11),
                source: Some(id_bytes(0x50)),
                name: "public".into(),
                comment: None,
                comparison: wire::NameComparison::CaseSensitive as i32,
            }),
        }],
        entities: vec![wire::EntityEntry {
            id: entity_id.clone(),
            value: Some(wire::Entity {
                id: entity_id.clone(),
                schema: id_bytes(0x11),
                kind: wire::EntityKind::Table as i32,
                name: "customers".into(),
                columns: vec![column_id.clone()],
                column_data: vec![wire::ColumnEntry {
                    id: column_id.clone(),
                    value: Some(wire::Column {
                        id: column_id.clone(),
                        name: "email".into(),
                        ordinal: 1,
                        normalized_type: "character varying".into(),
                        raw_type: "varchar(255)".into(),
                        length: Some(255),
                        precision: None,
                        scale: None,
                        nullable: false,
                        default_expr: None,
                        generation: 0,
                        collation: None,
                        comment: None,
                    }),
                }],
                constraints: vec![wire::ConstraintEntry {
                    id: id_bytes(0x41),
                    value: Some(wire::Constraint {
                        id: id_bytes(0x41),
                        kind: wire::ConstraintKind::Unique as i32,
                        columns: vec![column_id.clone()],
                        name: None,
                        expression: None,
                        enforcement: Some(wire::EnforcementMeta {
                            enforced: true,
                            validated: true,
                        }),
                        referenced_entity: None,
                        referenced_columns: vec![],
                        on_delete: None,
                        on_update: None,
                    }),
                }],
                indexes: vec![],
                comment: Some("mailing list members".into()),
                definition: None,
                source_identity: None,
            }),
        }],
        relationships: vec![wire::RelationshipEntry {
            id: relationship_id.clone(),
            value: Some(wire::Relationship {
                id: relationship_id.clone(),
                source_entity: entity_id.clone(),
                target_entity: id_bytes(0x12),
                column_pairs: vec![],
                kind: wire::RelationshipKind::Logical as i32,
                cardinality: wire::Cardinality::OneToMany as i32,
                on_delete: None,
                on_update: None,
                provenance: Some(wire::Provenance {
                    kind: Some(provenance::Kind::UserCreated(
                        wire::UserCreatedProvenance {},
                    )),
                }),
                constraint_name: None,
            }),
        }],
        custom_types: vec![],
        areas: vec![],
        notes: vec![wire::NoteEntry {
            id: id_bytes(0x90),
            value: Some(wire::Note {
                id: id_bytes(0x90),
                text: "check the collation".into(),
                anchor: Some(wire::NoteAnchor {
                    kind: Some(note_anchor::Kind::Entity(wire::note_anchor::EntityAnchor {
                        entity_id: entity_id.clone(),
                    })),
                }),
                style: Some(wire::NoteStyle {
                    color_rgba: 0xff_ee_00_ff,
                    font_size: 208,
                }),
                rect: Some(wire::Rect {
                    origin: Some(wire::Point { x: 1600, y: -800 }),
                    size: Some(wire::Size { w: 3200, h: 1600 }),
                }),
            }),
        }],
        layout: Some(wire::DiagramLayout {
            positions: vec![wire::PositionEntry {
                entity_id: entity_id.clone(),
                position: Some(wire::Point { x: 0, y: 0 }),
            }],
            sizes: vec![wire::SizeEntry {
                entity_id: entity_id.clone(),
                size: Some(wire::Size { w: 2400, h: 3200 }),
            }],
            display_modes: vec![wire::DisplayModeEntry {
                entity_id: entity_id.clone(),
                mode: wire::DisplayMode::Expanded as i32,
            }],
            entity_colors: vec![],
            edge_waypoints: vec![],
            z_order: vec![entity_id],
        }),
        extensions: Some(wire::ExtensionBag {
            namespaces: vec![wire::ExtensionNamespace {
                name: "com.example".into(),
                fields: vec![wire::ExtensionField {
                    key: "pinned".into(),
                    value_json: br#"{"row":3}"#.to_vec(),
                }],
            }],
        }),
    }
}
