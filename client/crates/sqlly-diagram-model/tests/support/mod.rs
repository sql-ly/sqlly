//! Shared fixture builders for the model test suite.
//!
//! IDs are deterministic (derived from small integers) so diagnostics and
//! hash assertions are stable across runs and platforms.

#![allow(dead_code)]

use sqlly_diagram_model::coords::{LogicalPx, Point, Rect, Size};
use sqlly_diagram_model::dialect::{Dialect, NameComparison};
use sqlly_diagram_model::document::{
    Area, Column, Constraint, ConstraintKind, Diagram, DiagramLayout, DisplayMode, Entity,
    EntityKind, Index, IndexKey, Note, NoteAnchor, NoteStyle, Relationship, RelationshipKind,
    Rgba8,
};
use sqlly_diagram_model::extensions::ExtensionBag;
use sqlly_diagram_model::ids::{
    AreaId, ColumnId, ConstraintId, DiagramId, EntityId, IndexId, NoteId, RelationshipId, SchemaId,
    SourceId,
};
use std::collections::BTreeMap;

/// Deterministic UUID from a small integer.
pub fn uuid(n: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(n)
}

pub fn diagram_id(n: u128) -> DiagramId {
    DiagramId::from(uuid(n))
}

pub fn source_id(n: u128) -> SourceId {
    SourceId::from(uuid(n))
}

pub fn schema_id(n: u128) -> SchemaId {
    SchemaId::from(uuid(n))
}

pub fn entity_id(n: u128) -> EntityId {
    EntityId::from(uuid(n))
}

pub fn column_id(n: u128) -> ColumnId {
    ColumnId::from(uuid(n))
}

pub fn type_id(n: u128) -> sqlly_diagram_model::TypeId {
    sqlly_diagram_model::TypeId::from(uuid(n))
}

pub fn constraint_id(n: u128) -> ConstraintId {
    ConstraintId::from(uuid(n))
}

pub fn index_id(n: u128) -> IndexId {
    IndexId::from(uuid(n))
}

pub fn relationship_id(n: u128) -> RelationshipId {
    RelationshipId::from(uuid(n))
}

pub fn area_id(n: u128) -> AreaId {
    AreaId::from(uuid(n))
}

pub fn note_id(n: u128) -> NoteId {
    NoteId::from(uuid(n))
}

/// A fixed-point value from logical pixels (rounded to the 1/16 grid).
pub fn px(value: f64) -> LogicalPx {
    LogicalPx::from_f64(value).expect("fixture coordinates are in range")
}

/// An empty Postgres diagram with a deterministic identity.
pub fn empty_diagram() -> Diagram {
    Diagram::new(diagram_id(1), "Test diagram", Dialect::Postgres)
}

/// Adds a schema in the diagram's own scope, returning its ID.
pub fn add_schema(diagram: &mut Diagram, n: u128, name: &str) -> SchemaId {
    add_schema_scoped(
        diagram,
        n,
        name,
        None,
        NameComparison::from_dialect(diagram.dialect),
    )
}

/// Adds a schema with an explicit source and comparison policy.
pub fn add_schema_scoped(
    diagram: &mut Diagram,
    n: u128,
    name: &str,
    source: Option<SourceId>,
    comparison: NameComparison,
) -> SchemaId {
    let id = schema_id(n);
    diagram.schemas.insert(
        id,
        sqlly_diagram_model::document::Schema {
            id,
            source,
            name: name.to_string(),
            comment: None,
            comparison,
        },
    );
    id
}

/// Adds an entity, returning its ID.
pub fn add_entity(diagram: &mut Diagram, schema: SchemaId, n: u128, name: &str) -> EntityId {
    add_entity_of_kind(diagram, schema, n, name, EntityKind::Table)
}

/// Adds an entity of a specific kind, returning its ID.
pub fn add_entity_of_kind(
    diagram: &mut Diagram,
    schema: SchemaId,
    n: u128,
    name: &str,
    kind: EntityKind,
) -> EntityId {
    let id = entity_id(n);
    diagram.entities.insert(
        id,
        Entity {
            id,
            schema,
            kind,
            name: name.to_string(),
            columns: Vec::new(),
            column_data: BTreeMap::new(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        },
    );
    id
}

/// Adds a column to an entity (updating both the record map and the ordered
/// list), returning its ID.
pub fn add_column(
    diagram: &mut Diagram,
    entity: EntityId,
    n: u128,
    name: &str,
    normalized_type: &str,
    ordinal: u32,
) -> ColumnId {
    let id = column_id(n);
    let target = diagram.entities.get_mut(&entity).expect("entity exists");
    target.columns.push(id);
    target.column_data.insert(
        id,
        Column {
            id,
            name: name.to_string(),
            ordinal,
            normalized_type: normalized_type.to_string(),
            raw_type: normalized_type.to_string(),
            length: None,
            precision: None,
            scale: None,
            nullable: true,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        },
    );
    id
}

/// Adds a fully-specified constraint to an entity, returning its ID.
pub fn add_constraint(diagram: &mut Diagram, entity: EntityId, constraint: Constraint) {
    let target = diagram.entities.get_mut(&entity).expect("entity exists");
    target.constraints.insert(constraint.id, constraint);
}

/// Adds a foreign-key constraint to an entity, returning its ID.
pub fn add_fk_constraint(
    diagram: &mut Diagram,
    entity: EntityId,
    n: u128,
    columns: Vec<ColumnId>,
    ref_entity: EntityId,
    ref_columns: Vec<ColumnId>,
) -> ConstraintId {
    let id = constraint_id(n);
    add_constraint(
        diagram,
        entity,
        Constraint {
            id,
            kind: ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                on_delete: None,
                on_update: None,
            },
            columns,
            name: None,
            expression: None,
            enforcement: Default::default(),
        },
    );
    id
}

/// Adds a secondary index to an entity, returning its ID.
pub fn add_index(
    diagram: &mut Diagram,
    entity: EntityId,
    n: u128,
    name: &str,
    keys: Vec<IndexKey>,
) -> IndexId {
    let id = index_id(n);
    let target = diagram.entities.get_mut(&entity).expect("entity exists");
    target.indexes.insert(
        id,
        Index {
            id,
            name: name.to_string(),
            method: None,
            keys,
            includes: Vec::new(),
            predicate: None,
            unique: false,
            vendor_properties: BTreeMap::new(),
        },
    );
    id
}

/// Adds a foreign-key relationship edge, returning its ID.
pub fn add_relationship(
    diagram: &mut Diagram,
    n: u128,
    source_entity: EntityId,
    target_entity: EntityId,
    column_pairs: Vec<(ColumnId, ColumnId)>,
) -> RelationshipId {
    let id = relationship_id(n);
    diagram.relationships.insert(
        id,
        Relationship {
            id,
            source_entity,
            target_entity,
            column_pairs,
            kind: RelationshipKind::ForeignKey,
            cardinality: sqlly_diagram_model::document::Cardinality::ManyToOne,
            on_delete: None,
            on_update: None,
            provenance: sqlly_diagram_model::document::Provenance::UserCreated,
            constraint_name: None,
        },
    );
    id
}

/// Adds an area, returning its ID.
pub fn add_area(
    diagram: &mut Diagram,
    n: u128,
    name: &str,
    parent: Option<AreaId>,
    members: Vec<EntityId>,
) -> AreaId {
    let id = area_id(n);
    diagram.areas.insert(
        id,
        Area {
            id,
            parent,
            name: name.to_string(),
            color: Rgba8::NEUTRAL,
            members,
            rect: Rect::new(Point::ORIGIN, Size::new(px(100.0), px(80.0))),
            collapsed: false,
        },
    );
    id
}

/// Adds a note, returning its ID.
pub fn add_note(diagram: &mut Diagram, n: u128, text: &str, anchor: Option<NoteAnchor>) -> NoteId {
    let id = note_id(n);
    diagram.notes.insert(
        id,
        Note {
            id,
            text: text.to_string(),
            anchor,
            style: NoteStyle::default(),
            rect: Rect::new(Point::ORIGIN, Size::new(px(120.0), px(60.0))),
        },
    );
    id
}

/// Places and sizes an entity in the layout.
pub fn place_entity(diagram: &mut Diagram, entity: EntityId, x: f64, y: f64, w: f64, h: f64) {
    diagram.layout.positions.insert(
        entity,
        Point::from_f64s(x, y).expect("fixture coordinates are in range"),
    );
    diagram.layout.sizes.insert(
        entity,
        Size::from_f64s(w, h).expect("fixture coordinates are in range"),
    );
    diagram
        .layout
        .display_modes
        .insert(entity, DisplayMode::Expanded);
}

/// A column-key index key.
pub fn column_key(column: ColumnId) -> IndexKey {
    IndexKey {
        column: Some(column),
        direction: None,
        expression: None,
    }
}

/// An empty layout, for fixtures that build one piecewise.
pub fn empty_layout() -> DiagramLayout {
    DiagramLayout::default()
}

/// An empty extension bag, for fixtures that hand-build a diagram.
pub fn empty_extensions() -> ExtensionBag {
    ExtensionBag::new()
}
