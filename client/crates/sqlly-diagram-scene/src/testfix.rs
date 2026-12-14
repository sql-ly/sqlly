//! Shared unit-test fixture: a two-entity diagram with one FK relationship,
//! an area and a note. Compiled only for tests (see `lib.rs`).

use std::collections::BTreeMap;

use sqlly_diagram_geometry::{Fixed, Size};
use sqlly_diagram_model::{
    Area, Cardinality, Column, Diagram, DiagramLayout, Dialect, Entity, EntityKind, LogicalPx,
    Note, Point as ModelPoint, Provenance, Rect as ModelRect, Relationship, RelationshipKind,
    Rgba8, Schema, Size as ModelSize,
};
use sqlly_diagram_model::{
    AreaId, ColumnId, ConstraintKind, DiagramId, EntityId, NoteId, RelationshipId, SchemaId,
};

/// Deterministic UUID from a counter.
pub fn uuid(n: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(n)
}

/// Logical px helper from a float.
pub fn px(v: f64) -> LogicalPx {
    LogicalPx::from_f64(v).expect("in range")
}

/// Geometry fixed-point helper from a float.
pub fn fx(v: f64) -> Fixed {
    Fixed::from_f64(v).expect("in range")
}

/// The fixture ids.
pub struct Fixture {
    /// Diagram id.
    pub diagram: DiagramId,
    /// Schema id.
    pub schema: SchemaId,
    /// The `users` entity (columns: id, email).
    pub users: EntityId,
    /// The `orders` entity (columns: id, user_id).
    pub orders: EntityId,
    /// `users.id`.
    pub users_id: ColumnId,
    /// `users.email`.
    pub users_email: ColumnId,
    /// `orders.id`.
    pub orders_id: ColumnId,
    /// `orders.user_id`.
    pub orders_user: ColumnId,
    /// The `orders -> users` FK edge.
    pub rel: RelationshipId,
    /// The area grouping both entities.
    pub area: AreaId,
    /// The free note.
    pub note: NoteId,
    /// `users` primary key constraint.
    pub users_pk: sqlly_diagram_model::ConstraintId,
    /// `orders` primary key constraint.
    pub orders_pk: sqlly_diagram_model::ConstraintId,
    /// `orders_user -> users.id` foreign-key constraint.
    pub orders_fk: sqlly_diagram_model::ConstraintId,
}

impl Fixture {
    /// Builds the fixture: users at (40,40), orders at (360,40), both
    /// 180x80, FK orders.user_id -> users.id, one area, one note.
    pub fn build() -> (Fixture, Diagram) {
        let f = Fixture {
            diagram: DiagramId::new(uuid(1)),
            schema: SchemaId::new(uuid(2)),
            users: EntityId::new(uuid(3)),
            orders: EntityId::new(uuid(4)),
            users_id: ColumnId::new(uuid(5)),
            users_email: ColumnId::new(uuid(6)),
            orders_id: ColumnId::new(uuid(7)),
            orders_user: ColumnId::new(uuid(8)),
            rel: RelationshipId::new(uuid(9)),
            area: AreaId::new(uuid(10)),
            note: NoteId::new(uuid(11)),
            users_pk: sqlly_diagram_model::ConstraintId::new(uuid(12)),
            orders_pk: sqlly_diagram_model::ConstraintId::new(uuid(13)),
            orders_fk: sqlly_diagram_model::ConstraintId::new(uuid(14)),
        };
        let column = |id: ColumnId, name: &str, nullable: bool| Column {
            id,
            name: name.to_owned(),
            ordinal: 0,
            normalized_type: "integer".into(),
            raw_type: "int4".into(),
            length: None,
            precision: None,
            scale: None,
            nullable,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        };
        let users = Entity {
            id: f.users,
            schema: f.schema,
            kind: EntityKind::Table,
            name: "users".into(),
            columns: vec![f.users_id, f.users_email],
            column_data: BTreeMap::from([
                (f.users_id, column(f.users_id, "id", false)),
                (f.users_email, column(f.users_email, "email", true)),
            ]),
            constraints: BTreeMap::from([(
                f.users_pk,
                sqlly_diagram_model::Constraint {
                    id: f.users_pk,
                    kind: ConstraintKind::PrimaryKey,
                    columns: vec![f.users_id],
                    name: Some("users_pkey".into()),
                    expression: None,
                    enforcement: Default::default(),
                },
            )]),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        };
        let orders = Entity {
            id: f.orders,
            schema: f.schema,
            kind: EntityKind::Table,
            name: "orders".into(),
            columns: vec![f.orders_id, f.orders_user],
            column_data: BTreeMap::from([
                (f.orders_id, column(f.orders_id, "id", false)),
                (f.orders_user, column(f.orders_user, "user_id", true)),
            ]),
            constraints: BTreeMap::from([
                (
                    f.orders_pk,
                    sqlly_diagram_model::Constraint {
                        id: f.orders_pk,
                        kind: ConstraintKind::PrimaryKey,
                        columns: vec![f.orders_id],
                        name: Some("orders_pkey".into()),
                        expression: None,
                        enforcement: Default::default(),
                    },
                ),
                (
                    f.orders_fk,
                    sqlly_diagram_model::Constraint {
                        id: f.orders_fk,
                        kind: ConstraintKind::ForeignKey {
                            ref_entity: f.users,
                            ref_columns: vec![f.users_id],
                            on_delete: None,
                            on_update: None,
                        },
                        columns: vec![f.orders_user],
                        name: Some("orders_user_fkey".into()),
                        expression: None,
                        enforcement: Default::default(),
                    },
                ),
            ]),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        };
        let relationship = Relationship {
            id: f.rel,
            source_entity: f.orders,
            target_entity: f.users,
            column_pairs: vec![(f.orders_user, f.users_id)],
            kind: RelationshipKind::ForeignKey,
            cardinality: Cardinality::OneToMany,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        };
        let area = Area {
            id: f.area,
            parent: None,
            name: "Core".into(),
            color: Rgba8::new(59, 130, 246, 255),
            members: vec![f.users, f.orders],
            rect: ModelRect {
                origin: ModelPoint {
                    x: px(0.0),
                    y: px(0.0),
                },
                size: ModelSize {
                    w: px(620.0),
                    h: px(200.0),
                },
            },
            collapsed: false,
        };
        let note = Note {
            id: f.note,
            text: "check the cascade rules".into(),
            anchor: None,
            style: Default::default(),
            rect: ModelRect {
                origin: ModelPoint {
                    x: px(40.0),
                    y: px(260.0),
                },
                size: ModelSize {
                    w: px(160.0),
                    h: px(48.0),
                },
            },
        };
        let layout = DiagramLayout {
            positions: BTreeMap::from([
                (
                    f.users,
                    ModelPoint {
                        x: px(40.0),
                        y: px(40.0),
                    },
                ),
                (
                    f.orders,
                    ModelPoint {
                        x: px(360.0),
                        y: px(40.0),
                    },
                ),
            ]),
            sizes: BTreeMap::from([
                (
                    f.users,
                    ModelSize {
                        w: px(180.0),
                        h: px(80.0),
                    },
                ),
                (
                    f.orders,
                    ModelSize {
                        w: px(180.0),
                        h: px(80.0),
                    },
                ),
            ]),
            display_modes: BTreeMap::new(),
            entity_colors: BTreeMap::new(),
            edge_waypoints: BTreeMap::new(),
            z_order: Vec::new(),
        };
        let mut diagram = Diagram::new(f.diagram, "fixture", Dialect::Postgres);
        diagram.schemas.insert(
            f.schema,
            Schema {
                id: f.schema,
                source: None,
                name: "public".into(),
                comment: None,
                comparison: sqlly_diagram_model::NameComparison::from_dialect(Dialect::Postgres),
            },
        );
        diagram.entities.insert(f.users, users);
        diagram.entities.insert(f.orders, orders);
        diagram.relationships.insert(f.rel, relationship);
        diagram.areas.insert(f.area, area);
        diagram.notes.insert(f.note, note);
        diagram.layout = layout;
        (f, diagram)
    }
}

/// A viewport 800x600 in geometry units.
pub fn viewport() -> Size {
    Size::new(fx(800.0), fx(600.0))
}
