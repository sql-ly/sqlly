//! Shared fixtures for the harness integration tests.

#![allow(dead_code)]

use sqlly_diagram_model as model;
use sqlly_diagram_model::{ColumnId, DiagramId, EntityId, RelationshipId, SchemaId};
use sqlly_diagram_protocol::capability::{CHUNKED_SNAPSHOT, DRAG_PREVIEWS, PRESENCE, RESUME};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_transport_local::{LinkConditions, LocalRoomHarness, WireMode};
use std::collections::BTreeMap;
use uuid::Uuid;

/// All capabilities a test client declares.
pub const ALL_CAPS: u64 = CHUNKED_SNAPSHOT | PRESENCE | DRAG_PREVIEWS | RESUME;

/// Deterministic UUID from a counter.
#[must_use]
pub fn uuid(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// `users` entity in the fixture.
#[must_use]
pub fn users_id() -> EntityId {
    EntityId::new(uuid(3))
}

/// `orders` entity in the fixture.
#[must_use]
pub fn orders_id() -> EntityId {
    EntityId::new(uuid(4))
}

/// A minimal two-entity, one-relationship diagram.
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

    let column = |id: ColumnId, name: &str| model::Column {
        id,
        name: name.to_owned(),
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
    };
    let mut users_columns = BTreeMap::new();
    users_columns.insert(users_pk, column(users_pk, "id"));
    users_columns.insert(users_email, column(users_email, "email"));
    let mut orders_columns = BTreeMap::new();
    orders_columns.insert(orders_pk, column(orders_pk, "id"));
    orders_columns.insert(orders_user, column(orders_user, "user_id"));

    let users_entity = model::Entity {
        id: users,
        schema: schema_id,
        kind: model::EntityKind::Table,
        name: "users".to_owned(),
        columns: vec![users_pk, users_email],
        column_data: users_columns,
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
        column_data: orders_columns,
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    let fk = model::Relationship {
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
        entities: BTreeMap::from([(users, users_entity), (orders, orders_entity)]),
        relationships: BTreeMap::from([(RelationshipId::new(uuid(9)), fk)]),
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

/// A rename operation (client mirror type).
#[must_use]
pub fn rename_op(entity: EntityId, name: &str) -> sqlly_diagram_client::engine_api::Operation {
    sqlly_diagram_client::engine_api::Operation::RenameEntity {
        id: entity,
        name: name.to_owned(),
    }
}

/// A move operation (client mirror type).
#[must_use]
pub fn move_op(
    positions: Vec<(EntityId, i64, i64)>,
) -> sqlly_diagram_client::engine_api::Operation {
    sqlly_diagram_client::engine_api::Operation::MoveEntities(
        positions
            .into_iter()
            .map(
                |(entity, x, y)| sqlly_diagram_client::engine_api::EntityPosition {
                    entity,
                    position: model::Point {
                        x: model::LogicalPx(x),
                        y: model::LogicalPx(y),
                    },
                },
            )
            .collect(),
    )
}

/// A harness in `wire_mode` with two linked clients ("ana", "bob") fully
/// opened (snapshot applied).
#[must_use]
pub fn two_clients(wire_mode: WireMode) -> LocalRoomHarness {
    let mut harness = LocalRoomHarness::with_test_reducers(
        fixture_diagram(),
        sqlly_diagram_room::RoomConfig::default(),
        42,
        wire_mode,
    );
    let _ana = harness.add_client("ana");
    let _bob = harness.add_client("bob");
    harness.run_until_idle(1_000);
    harness
}

/// Default link conditions, parameterizable.
#[must_use]
pub fn link(latency_ms: u64, drop_rate: f64, reorder: bool) -> LinkConditions {
    LinkConditions {
        latency_ms,
        drop_rate,
        reorder,
    }
}

/// The presence event for `session` in a client's event log.
pub fn presence_updates(
    harness: &LocalRoomHarness,
    client: usize,
) -> Vec<(Uuid, String, &wire::Presence)> {
    harness
        .events(client)
        .iter()
        .filter_map(|event| match event {
            sqlly_diagram_client::ClientEvent::PresenceUpdated {
                session,
                display_name,
                presence,
            } => Some((session.as_uuid(), display_name.clone(), presence)),
            _ => None,
        })
        .collect()
}

/// Commit events in a client's log.
pub fn commits(harness: &LocalRoomHarness, client: usize) -> Vec<(Uuid, u64, bool)> {
    harness
        .events(client)
        .iter()
        .filter_map(|event| match event {
            sqlly_diagram_client::ClientEvent::BatchCommitted {
                command_id,
                revision,
                own,
            } => Some((command_id.as_uuid(), *revision, *own)),
            _ => None,
        })
        .collect()
}
