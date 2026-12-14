//! Shared fixtures for the client test-suite.

#![allow(dead_code)]

use sqlly_diagram_client::engine_api::{
    self, AppliedBatch, CommandBatch, DiagramError, DiagramReducer,
};
use sqlly_diagram_model as model;
use sqlly_diagram_model::{ActorId, ColumnId, DiagramId, EntityId, RelationshipId, SchemaId};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Deterministic UUID from a counter.
#[must_use]
pub fn uuid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// The two entity ids the fixture diagram carries.
#[must_use]
pub fn users_id() -> EntityId {
    EntityId::new(uuid(3))
}

#[must_use]
pub fn orders_id() -> EntityId {
    EntityId::new(uuid(4))
}

/// The fixture diagram (same shape as the room crate's, rebuilt here
/// because client cannot depend on room).
#[must_use]
pub fn fixture_diagram() -> model::Diagram {
    let diagram_id = DiagramId::new(uuid(1));
    let schema_id = SchemaId::new(uuid(2));
    let users = users_id();
    let orders = orders_id();
    let users_pk = ColumnId::new(uuid(5));
    let users_email = ColumnId::new(uuid(6));
    let orders_pk = ColumnId::new(uuid(7));
    let orders_user = ColumnId::new(uuid(8));

    let entity = |id: EntityId, name: &str, columns: &[(ColumnId, &str)]| model::Entity {
        id,
        schema: schema_id,
        kind: model::EntityKind::Table,
        name: name.to_owned(),
        columns: columns.iter().map(|(id, _)| *id).collect(),
        column_data: columns
            .iter()
            .map(|(id, name)| {
                (
                    *id,
                    model::Column {
                        id: *id,
                        name: (*name).to_owned(),
                        ordinal: 0,
                        normalized_type: "integer".into(),
                        raw_type: "int4".into(),
                        length: None,
                        precision: None,
                        scale: None,
                        nullable: false,
                        default: None,
                        generation: None,
                        collation: None,
                        comment: None,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>(),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };

    model::Diagram {
        id: diagram_id,
        format_version: model::FORMAT_VERSION,
        name: "fixture".into(),
        dialect: model::Dialect::Postgres,
        sources: BTreeMap::new(),
        schemas: BTreeMap::from([(
            schema_id,
            model::Schema {
                id: schema_id,
                source: None,
                name: "public".into(),
                comment: None,
                comparison: model::NameComparison::CaseInsensitive,
            },
        )]),
        entities: BTreeMap::from([
            (
                users,
                entity(users, "users", &[(users_pk, "id"), (users_email, "email")]),
            ),
            (
                orders,
                entity(
                    orders,
                    "orders",
                    &[(orders_pk, "id"), (orders_user, "user_id")],
                ),
            ),
        ]),
        relationships: BTreeMap::from([(
            RelationshipId::new(uuid(9)),
            model::Relationship {
                id: RelationshipId::new(uuid(9)),
                source_entity: orders,
                target_entity: users,
                column_pairs: vec![(orders_user, users_pk)],
                kind: model::RelationshipKind::ForeignKey,
                cardinality: model::Cardinality::ManyToOne,
                on_delete: None,
                on_update: None,
                provenance: model::Provenance::UserCreated,
                constraint_name: None,
            },
        )]),
        custom_types: BTreeMap::new(),
        areas: BTreeMap::new(),
        notes: BTreeMap::new(),
        layout: model::DiagramLayout {
            positions: BTreeMap::from([
                (
                    users,
                    model::Point {
                        x: model::LogicalPx(0),
                        y: model::LogicalPx(0),
                    },
                ),
                (
                    orders,
                    model::Point {
                        x: model::LogicalPx(6400),
                        y: model::LogicalPx(0),
                    },
                ),
            ]),
            sizes: BTreeMap::new(),
            display_modes: BTreeMap::new(),
            entity_colors: BTreeMap::new(),
            edge_waypoints: BTreeMap::new(),
            z_order: vec![users, orders],
        },
        extensions: model::ExtensionBag::default(),
    }
}

/// A reducer that always fails (local pre-check tests).
#[derive(Debug, Default)]
pub struct FailingReducer;

impl DiagramReducer for FailingReducer {
    fn apply(
        &self,
        _state: &model::Diagram,
        _batch: &CommandBatch,
    ) -> Result<AppliedBatch, DiagramError> {
        Err(DiagramError::EmptyBatch)
    }
}

/// A single-shot snapshot response for `diagram` at `revision`.
#[must_use]
pub fn snapshot_response(
    diagram: &model::Diagram,
    revision: u64,
) -> sqlly_diagram_protocol::wire::SnapshotResponse {
    let document = sqlly_diagram_protocol::wire::Document::try_from(diagram).expect("encodes");
    let bytes = {
        use prost::Message as _;
        document.encode_to_vec()
    };
    sqlly_diagram_protocol::wire::SnapshotResponse {
        revision,
        sha256: sqlly_diagram_client::session::sha256(&bytes).to_vec(),
        payload: Some(sqlly_diagram_protocol::wire::snapshot_response::Payload::Document(bytes)),
    }
}

/// A fresh open session bound to the fixture diagram: cold open, snapshot
/// applied (the honest flow — the room always demands a snapshot on a cold
/// open, Spec §6).
#[must_use]
pub fn open_session() -> sqlly_diagram_client::DiagramSession {
    let mut session = sqlly_diagram_client::DiagramSession::new(
        ActorId::new(uuid(100)),
        "ana",
        Box::new(sqlly_diagram_engine::Reducer),
        sqlly_diagram_client::SessionConfig::default(),
    );
    let _request = session.connect_request(DiagramId::new(uuid(1)));
    session
        .open_room(response_open(0, true))
        .expect("handshake applies");
    assert_eq!(
        session.state(),
        sqlly_diagram_client::SessionState::Resyncing
    );
    session
        .apply_snapshot(&snapshot_response(&fixture_diagram(), 0))
        .expect("snapshot applies");
    session
}

/// An `OpenRoomResponse` with the given revision / snapshot flag.
#[must_use]
pub fn response_open(
    revision: u64,
    snapshot_required: bool,
) -> sqlly_diagram_protocol::wire::OpenRoomResponse {
    sqlly_diagram_protocol::wire::OpenRoomResponse {
        session_id: uuid(500).as_bytes().to_vec(),
        revision,
        protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
        snapshot_required,
        capability_mask: sqlly_diagram_client::DiagramSession::requested_capabilities(),
        role: sqlly_diagram_protocol::wire::SessionRole::Editor as i32,
        color_rgba: 0xE548_4DFF,
    }
}

/// The wire commit for a mechanical rename at the given revision.
#[must_use]
pub fn commit_rename(
    command: u128,
    revision: u64,
    entity: EntityId,
    name: &str,
    actor: u128,
) -> sqlly_diagram_protocol::wire::ServerEnvelope {
    let batch = engine_api::CommandBatch {
        diagram_id: DiagramId::new(uuid(1)),
        command_id: sqlly_diagram_model::CommandId::new(uuid(command)),
        actor: ActorId::new(uuid(actor)),
        base_revision: revision - 1,
        operations: vec![engine_api::Operation::RenameEntity {
            id: entity,
            name: name.to_owned(),
        }],
        preconditions: vec![],
    };
    let event = engine_api::CommittedEvent {
        revision,
        command_id: batch.command_id,
        actor: batch.actor,
        operations: batch.operations.clone(),
        state_hash: [0u8; 32],
    };
    let commit = engine_api::committed_batch_to_wire(&event).expect("commit encodes");
    sqlly_diagram_protocol::wire::ServerEnvelope {
        body: Some(sqlly_diagram_protocol::wire::server_envelope::Body::Commit(
            commit,
        )),
    }
}
