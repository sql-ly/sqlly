//! Shared fixtures for the room test-suite: a tiny two-entity diagram plus
//! helpers to join sessions and drive batches.

#![allow(dead_code)] // helpers are shared across several test binaries

use sqlly_diagram_model as model;
use sqlly_diagram_model::{
    ActorId, ColumnId, CommandId, DiagramId, EntityId, RelationshipId, SchemaId, SessionId,
};
use sqlly_diagram_protocol::capability::{CHUNKED_SNAPSHOT, DRAG_PREVIEWS, PRESENCE, RESUME};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::engine_api as engine;
use sqlly_diagram_room::{Room, RoomConfig, SessionJoin};
use std::collections::BTreeMap;
use uuid::Uuid;

/// All capabilities a test client declares.
pub const ALL_CAPS: u64 = CHUNKED_SNAPSHOT | PRESENCE | DRAG_PREVIEWS | RESUME;

/// Deterministic UUID from a small counter.
#[must_use]
pub fn uuid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// A minimal two-entity, one-relationship diagram (`public.users` and
/// `public.orders` with a foreign key).
#[must_use]
pub fn fixture_diagram() -> model::Diagram {
    let diagram_id = DiagramId::new(uuid(1));
    let schema_id = SchemaId::new(uuid(2));
    let users = EntityId::new(uuid(3));
    let orders = EntityId::new(uuid(4));
    let users_pk = ColumnId::new(uuid(5));
    let users_email = ColumnId::new(uuid(6));
    let orders_pk = ColumnId::new(uuid(7));
    let orders_user = ColumnId::new(uuid(8));
    let relationship = RelationshipId::new(uuid(9));

    let users_entity = model::Entity {
        id: users,
        schema: schema_id,
        kind: model::EntityKind::Table,
        name: "users".to_owned(),
        columns: vec![users_pk, users_email],
        column_data: BTreeMap::from([
            (users_pk, column(users_pk, "id", 0)),
            (users_email, column(users_email, "email", 1)),
        ]),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    let orders_entity = model::Entity {
        id: orders,
        schema: schema_id,
        kind: model::EntityKind::Table,
        name: "orders".to_owned(),
        columns: vec![orders_pk, orders_user],
        column_data: BTreeMap::from([
            (orders_pk, column(orders_pk, "id", 0)),
            (orders_user, column(orders_user, "user_id", 1)),
        ]),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    let fk = model::Relationship {
        id: relationship,
        source_entity: orders,
        target_entity: users,
        column_pairs: vec![(orders_user, users_pk)],
        kind: model::RelationshipKind::ForeignKey,
        cardinality: model::Cardinality::ManyToOne,
        on_delete: None,
        on_update: None,
        provenance: model::Provenance::UserCreated,
        constraint_name: None,
    };

    model::Diagram {
        id: diagram_id,
        format_version: model::FORMAT_VERSION,
        name: "fixture".to_owned(),
        dialect: model::Dialect::Postgres,
        sources: BTreeMap::new(),
        schemas: BTreeMap::from([(
            schema_id,
            model::Schema {
                id: schema_id,
                source: None,
                name: "public".to_owned(),
                comment: None,
                comparison: model::NameComparison::CaseInsensitive,
            },
        )]),
        entities: BTreeMap::from([(users, users_entity), (orders, orders_entity)]),
        relationships: BTreeMap::from([(relationship, fk)]),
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
                        x: model::LogicalPx(400),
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

/// A plain column record.
#[must_use]
pub fn column(id: ColumnId, name: &str, ordinal: u32) -> model::Column {
    model::Column {
        id,
        name: name.to_owned(),
        ordinal,
        normalized_type: "integer".to_owned(),
        raw_type: "int4".to_owned(),
        length: None,
        precision: None,
        scale: None,
        nullable: false,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    }
}

/// Identity bundle for one test session.
pub struct TestActor {
    pub actor: ActorId,
    pub session: SessionId,
}

/// Join a session named `name` to `room` at `now_ms`, cold (revision 0).
pub fn join(room: &mut Room, n: u128, name: &str, now_ms: u64) -> TestActor {
    let join = SessionJoin {
        session_id: SessionId::new(uuid(n)),
        actor: ActorId::new(uuid(n + 100)),
        display_name: name.to_owned(),
        role: wire::SessionRole::Editor,
        request: wire::OpenRoomRequest {
            diagram_id: uuid(1).as_bytes().to_vec(),
            protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
            protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
            last_revision: 0,
            capability_mask: ALL_CAPS,
        },
    };
    room.open_session(join, now_ms).expect("session opens");
    TestActor {
        actor: ActorId::new(uuid(n + 100)),
        session: SessionId::new(uuid(n)),
    }
}

/// Join a viewer-role session.
pub fn join_viewer(room: &mut Room, n: u128, name: &str, now_ms: u64) -> TestActor {
    let join = SessionJoin {
        session_id: SessionId::new(uuid(n)),
        actor: ActorId::new(uuid(n + 100)),
        display_name: name.to_owned(),
        role: wire::SessionRole::Viewer,
        request: wire::OpenRoomRequest {
            diagram_id: uuid(1).as_bytes().to_vec(),
            protocol_major: sqlly_diagram_protocol::PROTOCOL_MAJOR,
            protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
            last_revision: 0,
            capability_mask: ALL_CAPS,
        },
    };
    room.open_session(join, now_ms).expect("session opens");
    TestActor {
        actor: ActorId::new(uuid(n + 100)),
        session: SessionId::new(uuid(n)),
    }
}

/// A room with the fixture diagram and the engine's reference reducer.
#[must_use]
pub fn test_room(config: RoomConfig) -> Room {
    Room::new(fixture_diagram(), Box::new(engine::Reducer), config)
}

/// Rename-entity command with a fresh deterministic command id.
#[must_use]
pub fn rename_batch(
    actor: ActorId,
    command_n: u128,
    entity: EntityId,
    name: &str,
    base_revision: u64,
) -> engine::CommandBatch {
    engine::CommandBatch {
        diagram_id: DiagramId::new(uuid(1)),
        command_id: CommandId::new(uuid(command_n)),
        actor,
        base_revision,
        operations: vec![engine::Operation::RenameEntity {
            id: entity,
            name: name.to_owned(),
        }],
        preconditions: vec![],
    }
}

/// Submit an engine batch through the room's envelope path with the actor
/// derived from the session.
pub fn submit_engine_batch(
    room: &mut Room,
    session: SessionId,
    batch: engine::CommandBatch,
    now_ms: u64,
) {
    let actor = room.session_info(session).expect("session exists").actor;
    let wire_batch = engine::command_batch_to_wire(&batch).expect("batch encodes");
    // The room stamps the actor from the session, so clear it in the wire
    // form (it is not carried on the wire at all).
    let _ = actor;
    room.handle_envelope(
        session,
        &wire::ClientEnvelope {
            body: Some(wire::client_envelope::Body::Command(wire_batch)),
        },
        now_ms,
    )
    .expect("envelope handles");
}

/// Every commit revision seen in an outbox drain.
pub fn commit_revisions(outputs: &[sqlly_diagram_room::RoomOutput]) -> Vec<u64> {
    outputs
        .iter()
        .filter_map(|output| match output {
            sqlly_diagram_room::RoomOutput::Envelope(env) => match &env.body {
                Some(wire::server_envelope::Body::Commit(batch)) => Some(batch.revision),
                _ => None,
            },
            _ => None,
        })
        .collect()
}
