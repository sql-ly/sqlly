//! Shared fixtures for the engine test suite: deterministic IDs, a base
//! diagram, and a `ScriptOp` renderer that turns small random scripts into
//! *valid* operation batches for the property tests.
//!
//! Everything here is deterministic — no RNG of its own; the proptest
//! runtime supplies the randomness through the strategies in `props.rs`.

#![allow(dead_code)]

use sqlly_diagram_engine::batch::ObjectId;
use sqlly_diagram_engine::operation::{
    AreaChange, ColumnField, ColumnPatch, ConstraintChange, EntityPosition, IndexChange,
    NoteChange, Operation, PresentationChange, TypeChange,
};
use sqlly_diagram_model::coords::{LogicalPx, Point, Rect, Size};
use sqlly_diagram_model::dialect::{Dialect, NameComparison};
use sqlly_diagram_model::document::{
    Area, Cardinality, Column, Constraint, ConstraintKind, CustomType, CustomTypeKind, Diagram,
    DisplayMode, Entity, EntityKind, Index, IndexKey, Note, NoteAnchor, Provenance, Relationship,
    RelationshipKind, Rgba8,
};
use sqlly_diagram_model::ids::{
    AreaId, ColumnId, ConstraintId, DiagramId, EntityId, IndexId, NoteId, RelationshipId, SchemaId,
    TypeId,
};
use std::collections::BTreeMap;

/// Deterministic UUID from a small integer.
pub fn uid(n: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(n)
}

pub fn diagram_id(n: u128) -> DiagramId {
    DiagramId::from(uid(n))
}

pub fn schema_id(n: u128) -> SchemaId {
    SchemaId::from(uid(n))
}

pub fn entity_id(n: u128) -> EntityId {
    EntityId::from(uid(n))
}

pub fn column_id(n: u128) -> ColumnId {
    ColumnId::from(uid(n))
}

pub fn relationship_id(n: u128) -> RelationshipId {
    RelationshipId::from(uid(n))
}

pub fn index_id(n: u128) -> IndexId {
    IndexId::from(uid(n))
}

pub fn constraint_id(n: u128) -> ConstraintId {
    ConstraintId::from(uid(n))
}

pub fn type_id(n: u128) -> TypeId {
    TypeId::from(uid(n))
}

pub fn area_id(n: u128) -> AreaId {
    AreaId::from(uid(n))
}

pub fn note_id(n: u128) -> NoteId {
    NoteId::from(uid(n))
}

pub fn object_id(n: u128) -> ObjectId {
    ObjectId::from(uid(n))
}

/// Fixed-point units for a logical pixel value.
pub fn px(units: i64) -> LogicalPx {
    LogicalPx(units * LogicalPx::UNITS_PER_LOGICAL_PX)
}

pub fn point(x: i64, y: i64) -> Point {
    Point { x: px(x), y: px(y) }
}

/// The default card/area/note rectangle used by fixtures.
pub fn default_rect() -> Rect {
    Rect::new(point(0, 0), Size::new(px(160), px(120)))
}

/// An empty Postgres diagram with one `public` schema, at diagram ID 1.
pub fn base_diagram() -> Diagram {
    let mut diagram = Diagram::new(diagram_id(1), "Base", Dialect::Postgres);
    diagram.schemas.insert(
        schema_id(0x11),
        sqlly_diagram_model::document::Schema {
            id: schema_id(0x11),
            source: None,
            name: "public".to_string(),
            comment: None,
            comparison: NameComparison::from_dialect(Dialect::Postgres),
        },
    );
    diagram
}

/// A column record with the given identity; other fields are plain defaults.
pub fn column(id: ColumnId, name: &str, ordinal: u32) -> Column {
    Column {
        id,
        name: name.to_string(),
        ordinal,
        normalized_type: "integer".to_string(),
        raw_type: "INTEGER".to_string(),
        length: None,
        precision: None,
        scale: None,
        nullable: true,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    }
}

/// An empty table entity in the base schema.
pub fn entity(id: EntityId, name: &str) -> Entity {
    Entity {
        id,
        schema: schema_id(0x11),
        kind: EntityKind::Table,
        name: name.to_string(),
        columns: Vec::new(),
        column_data: BTreeMap::new(),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    }
}

/// A foreign-key relationship between two entities over one column pair.
pub fn relationship(
    id: RelationshipId,
    source: EntityId,
    source_column: ColumnId,
    target: EntityId,
    target_column: ColumnId,
) -> Relationship {
    Relationship {
        id,
        source_entity: source,
        target_entity: target,
        column_pairs: vec![(source_column, target_column)],
        kind: RelationshipKind::ForeignKey,
        cardinality: Cardinality::ManyToOne,
        on_delete: None,
        on_update: None,
        provenance: Provenance::UserCreated,
        constraint_name: None,
    }
}

/// A single-column index.
pub fn index(id: IndexId, name: &str, key: ColumnId) -> Index {
    Index {
        id,
        name: name.to_string(),
        method: None,
        keys: vec![IndexKey {
            column: Some(key),
            direction: None,
            expression: None,
        }],
        includes: Vec::new(),
        predicate: None,
        unique: false,
        vendor_properties: BTreeMap::new(),
    }
}

/// A primary-key constraint over one column.
pub fn pk_constraint(id: ConstraintId, key: ColumnId) -> Constraint {
    Constraint {
        id,
        kind: ConstraintKind::PrimaryKey,
        columns: vec![key],
        name: None,
        expression: None,
        enforcement: Default::default(),
    }
}

/// A foreign-key constraint over one column pair.
pub fn fk_constraint(
    id: ConstraintId,
    column: ColumnId,
    ref_entity: EntityId,
    ref_column: ColumnId,
) -> Constraint {
    Constraint {
        id,
        kind: ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns: vec![ref_column],
            on_delete: None,
            on_update: None,
        },
        columns: vec![column],
        name: None,
        expression: None,
        enforcement: Default::default(),
    }
}

/// A custom (enum) type with no dependencies.
pub fn custom_type(id: TypeId, name: &str) -> CustomType {
    CustomType {
        id,
        schema: None,
        name: name.to_string(),
        kind: CustomTypeKind::Enum,
        definition: Some("VALUES ('a', 'b')".to_string()),
        dependencies: Vec::new(),
    }
}

/// An area over the given members.
pub fn area(id: AreaId, name: &str, members: Vec<EntityId>) -> Area {
    Area {
        id,
        parent: None,
        name: name.to_string(),
        color: Rgba8::NEUTRAL,
        members,
        rect: default_rect(),
        collapsed: false,
    }
}

/// A free-standing note.
pub fn note(id: NoteId, text: &str, anchor: Option<NoteAnchor>) -> Note {
    Note {
        id,
        text: text.to_string(),
        anchor,
        style: Default::default(),
        rect: default_rect(),
    }
}

/// A `MoveEntities` operation over one entity.
pub fn move_op(entity: EntityId, x: i64, y: i64) -> Operation {
    Operation::MoveEntities(vec![EntityPosition {
        entity,
        position: point(x, y),
    }])
}

// ---------------------------------------------------------------------------
// Script renderer: random ScriptOps -> valid operation batches
// ---------------------------------------------------------------------------

/// A small random script instruction, rendered by [`World`] into valid
/// operations against a tracked shadow of the head state.
#[derive(Copy, Clone, Debug)]
pub enum ScriptOp {
    CreateEntity {
        slot: u8,
    },
    RenameEntity {
        slot: u8,
        name_index: u8,
    },
    DeleteEntity {
        slot: u8,
        cascade: bool,
    },
    InsertColumn {
        slot: u8,
        column: u8,
        after: Option<u8>,
    },
    UpdateColumnPatch {
        slot: u8,
        column: u8,
        kind: u8,
    },
    DeleteColumn {
        slot: u8,
        column: u8,
        cascade: bool,
    },
    Move {
        slot: u8,
        x: i16,
        y: i16,
    },
    CreateRelationship {
        slot: u8,
        from: u8,
        to: u8,
    },
    UpdateRelationship {
        slot: u8,
    },
    DeleteRelationship {
        slot: u8,
    },
    SetIndex {
        slot: u8,
        index: u8,
    },
    SetIndexRemove {
        slot: u8,
        index: u8,
    },
    SetConstraintPk {
        slot: u8,
        constraint: u8,
    },
    SetConstraintFk {
        slot: u8,
        constraint: u8,
        target: u8,
    },
    SetConstraintRemove {
        slot: u8,
        constraint: u8,
    },
    SetType {
        slot: u8,
    },
    SetTypeRemove {
        slot: u8,
    },
    SetArea {
        slot: u8,
    },
    SetAreaRemove {
        slot: u8,
    },
    SetNote {
        slot: u8,
    },
    SetNoteRemove {
        slot: u8,
    },
    RenameDiagram {
        name_index: u8,
    },
}

/// One rendered batch: the operations to submit, and whether undoing it must
/// restore the exact prior state (entity creates seed first-time layout
/// entries, which the operation vocabulary cannot remove).
#[derive(Clone, Debug)]
pub struct RenderedBatch {
    pub operations: Vec<Operation>,
    pub invertible: bool,
}

/// A shadow of the head state, precise enough to render only batches that
/// apply cleanly — including mirroring the reducer's cascade decisions, so a
/// later instruction never references an object a cascade already removed.
pub struct World {
    generation: u32,
    entities: BTreeMap<u8, EntityShadow>,
    relationships: BTreeMap<u8, RelationshipShadow>,
    indexes: BTreeMap<(u8, u8), IndexShadow>,
    constraints: BTreeMap<(u8, u8), ConstraintShadow>,
    types: BTreeMap<u8, TypeId>,
    areas: BTreeMap<u8, AreaShadow>,
    notes: BTreeMap<u8, NoteShadow>,
}

struct EntityShadow {
    id: EntityId,
    columns: Vec<(u8, ColumnId)>,
}

struct RelationshipShadow {
    id: RelationshipId,
    source: u8,
    target: u8,
    pairs: Vec<(ColumnId, ColumnId)>,
    cardinality: Cardinality,
}

struct IndexShadow {
    entity: u8,
    id: IndexId,
    uses: Vec<ColumnId>,
}

struct ConstraintShadow {
    entity: u8,
    id: ConstraintId,
    columns: Vec<ColumnId>,
    ref_entity: Option<u8>,
    /// What a foreign key points to in `ref_entity`.
    ref_column: Option<ColumnId>,
}

impl ConstraintShadow {
    fn uses(&self, column: ColumnId) -> bool {
        self.columns.contains(&column) || self.ref_column == Some(column)
    }
}

struct AreaShadow {
    id: AreaId,
    members: Vec<u8>,
}

struct NoteShadow {
    id: NoteId,
    anchor: Option<AnchorShadow>,
}

#[derive(Copy, Clone, PartialEq)]
enum AnchorShadow {
    Entity(u8),
    Column(u8, u8),
}

impl World {
    /// A world shadowing an untouched [`base_diagram`].
    pub fn new() -> Self {
        Self {
            generation: 0,
            entities: BTreeMap::new(),
            relationships: BTreeMap::new(),
            indexes: BTreeMap::new(),
            constraints: BTreeMap::new(),
            types: BTreeMap::new(),
            areas: BTreeMap::new(),
            notes: BTreeMap::new(),
        }
    }

    fn next_name(&mut self, stem: &str) -> String {
        self.generation += 1;
        format!("{stem}_{}", self.generation)
    }

    fn entity_id_of(&self, slot: u8) -> Option<EntityId> {
        self.entities.get(&slot).map(|shadow| shadow.id)
    }

    fn column(&self, slot: u8, column: u8) -> Option<ColumnId> {
        let shadow = self.entities.get(&slot)?;
        shadow
            .columns
            .iter()
            .find(|(index, _)| *index == column)
            .map(|(_, id)| *id)
    }

    fn first_column(&self, slot: u8) -> Option<ColumnId> {
        let shadow = self.entities.get(&slot)?;
        shadow.columns.first().map(|(_, id)| *id)
    }

    /// True when deleting `slot` without a cascade would leave dangling
    /// references behind.
    fn entity_has_dependents(&self, slot: u8) -> bool {
        self.relationships
            .values()
            .any(|relationship| relationship.source == slot || relationship.target == slot)
            || self
                .constraints
                .values()
                .any(|constraint| constraint.ref_entity == Some(slot))
            || self
                .areas
                .values()
                .any(|area_shadow| area_shadow.members.contains(&slot))
            || self
                .notes
                .values()
                .any(|note_shadow| match note_shadow.anchor {
                    Some(AnchorShadow::Entity(anchor)) => anchor == slot,
                    Some(AnchorShadow::Column(anchor, _)) => anchor == slot,
                    None => false,
                })
    }

    /// Mirrors the reducer's entity cascade: drops every shadow object that
    /// the engine's `preview_cascade`-expanded removal takes with it.
    fn shadow_delete_entity(&mut self, slot: u8) {
        if !self.entities.contains_key(&slot) {
            return;
        }
        self.relationships
            .retain(|_, relationship| relationship.source != slot && relationship.target != slot);
        // Constraints on other entities whose FK targeted the deleted entity.
        self.constraints.retain(|_, constraint| {
            constraint.entity != slot && constraint.ref_entity != Some(slot)
        });
        self.indexes
            .retain(|_, index_shadow| index_shadow.entity != slot);
        self.notes
            .retain(|_, note_shadow| match note_shadow.anchor {
                Some(AnchorShadow::Entity(anchor)) => anchor != slot,
                Some(AnchorShadow::Column(anchor, _)) => anchor != slot,
                None => true,
            });
        for area_shadow in self.areas.values_mut() {
            area_shadow.members.retain(|member| *member != slot);
        }
        let emptied: Vec<u8> = self
            .areas
            .iter()
            // Every shadow area is created with members, so an empty member
            // list after pruning means the preview drops the area.
            .filter(|(_, area_shadow)| area_shadow.members.is_empty())
            .map(|(area_slot, _)| *area_slot)
            .collect();
        for area_slot in emptied {
            self.areas.remove(&area_slot);
        }
        self.entities.remove(&slot);
    }

    /// True when deleting `column` without a cascade would leave dangling
    /// references behind.
    fn column_has_dependents(&self, slot: u8, column_slot: u8) -> bool {
        let Some(column_id) = self.column(slot, column_slot) else {
            return false;
        };
        self.relationships.values().any(|relationship| {
            relationship
                .pairs
                .iter()
                .any(|(source, target)| *source == column_id || *target == column_id)
        }) || self
            .constraints
            .values()
            .any(|constraint| constraint.uses(column_id))
            || self.indexes.values().any(|index_shadow| {
                index_shadow.entity == slot && index_shadow.uses.contains(&column_id)
            })
            || self.notes.values().any(|note_shadow| {
                note_shadow.anchor == Some(AnchorShadow::Column(slot, column_slot))
            })
    }
    /// Mirrors the reducer's column cascade.
    fn shadow_delete_column(&mut self, slot: u8, column: u8) {
        let Some(column_id) = self.column(slot, column) else {
            return;
        };
        self.relationships.retain(|_, relationship| {
            let touches_removed = relationship
                .pairs
                .iter()
                .any(|(source, target)| *source == column_id || *target == column_id);
            !touches_removed
        });
        self.constraints
            .retain(|_, constraint| !constraint.uses(column_id));
        self.indexes.retain(|_, index_shadow| {
            index_shadow.entity != slot || !index_shadow.uses.contains(&column_id)
        });
        self.notes.retain(|_, note_shadow| {
            note_shadow.anchor != Some(AnchorShadow::Column(slot, column))
        });
        if let Some(entity_shadow) = self.entities.get_mut(&slot) {
            entity_shadow.columns.retain(|(index, _)| *index != column);
        }
    }

    /// Renders one script instruction into a batch. An empty operation list
    /// means the instruction had no valid target and should be skipped.
    pub fn render(&mut self, script: &ScriptOp) -> RenderedBatch {
        match *script {
            ScriptOp::CreateEntity { slot } => {
                if self.entities.contains_key(&slot) {
                    return empty();
                }
                let id = entity_id(0x100 + u128::from(slot));
                let name = self.next_name(&format!("e{slot}"));
                self.entities.insert(
                    slot,
                    EntityShadow {
                        id,
                        columns: Vec::new(),
                    },
                );
                // Creates seed first-time layout entries, which no operation
                // can remove — their undo is not exactly invertible.
                RenderedBatch {
                    operations: vec![
                        Operation::CreateEntity(entity(id, &name)),
                        move_op(id, 100 + i64::from(slot) * 40, 100),
                        Operation::SetPresentation(PresentationChange {
                            display_modes: [(id, DisplayMode::Expanded)].into_iter().collect(),
                            entity_colors: [(id, Rgba8::NEUTRAL)].into_iter().collect(),
                            ..PresentationChange::default()
                        }),
                    ],
                    invertible: true,
                }
            }
            ScriptOp::RenameEntity { slot, name_index } => {
                let Some(id) = self.entity_id_of(slot) else {
                    return empty();
                };
                let name = self.next_name(&format!("e{slot}_{name_index}"));
                RenderedBatch {
                    operations: vec![Operation::RenameEntity { id, name }],
                    invertible: true,
                }
            }
            ScriptOp::DeleteEntity { slot, cascade } => {
                let Some(id) = self.entity_id_of(slot) else {
                    return empty();
                };
                // A non-cascading delete of a referenced entity would fail
                // validation — the renderer never emits it.
                if !cascade && self.entity_has_dependents(slot) {
                    return empty();
                }
                self.shadow_delete_entity(slot);
                RenderedBatch {
                    operations: vec![Operation::DeleteEntity { id, cascade }],
                    invertible: true,
                }
            }
            ScriptOp::InsertColumn {
                slot,
                column: column_slot,
                after,
            } => {
                let Some(entity_slot_id) = self.entity_id_of(slot) else {
                    return empty();
                };
                if self.column(slot, column_slot).is_some() {
                    return empty();
                }
                let after_id = after.and_then(|after| self.column(slot, after));
                let id = column_id(0x1000 + u128::from(slot) * 8 + u128::from(column_slot));
                let name = self.next_name(&format!("c{slot}_{column_slot}"));
                let ordinal = self
                    .entities
                    .get(&slot)
                    .map(|shadow| shadow.columns.len() as u32)
                    .unwrap_or_default();
                self.entities
                    .get_mut(&slot)
                    .expect("checked")
                    .columns
                    .push((column_slot, id));
                RenderedBatch {
                    operations: vec![Operation::InsertColumn {
                        entity: entity_slot_id,
                        column: column(id, &name, ordinal),
                        after: after_id,
                    }],
                    invertible: true,
                }
            }
            ScriptOp::UpdateColumnPatch {
                slot,
                column: column_slot,
                kind,
            } => {
                let Some(id) = self.column(slot, column_slot) else {
                    return empty();
                };
                let entity_slot_id = entity_id(0x100 + u128::from(slot));
                let patch = match kind % 8 {
                    0 => ColumnPatch {
                        set_fields: vec![ColumnField::Name],
                        name: Some(self.next_name(&format!("c{slot}_{column_slot}_r"))),
                        ..Default::default()
                    },
                    1 => ColumnPatch {
                        set_fields: vec![ColumnField::Length],
                        length: Some(50),
                        ..Default::default()
                    },
                    2 => ColumnPatch {
                        set_fields: vec![ColumnField::Length],
                        length: None,
                        ..Default::default()
                    },
                    3 => ColumnPatch {
                        set_fields: vec![ColumnField::Nullable],
                        nullable: Some(kind % 2 == 0),
                        ..Default::default()
                    },
                    4 => ColumnPatch {
                        set_fields: vec![ColumnField::Default],
                        default: Some(sqlly_diagram_model::DefaultExpr::Literal("'x'".into())),
                        ..Default::default()
                    },
                    5 => ColumnPatch {
                        set_fields: vec![ColumnField::Default],
                        default: None,
                        ..Default::default()
                    },
                    6 => ColumnPatch {
                        set_fields: vec![ColumnField::Comment],
                        comment: Some(self.next_name("note")),
                        ..Default::default()
                    },
                    _ => ColumnPatch {
                        set_fields: vec![ColumnField::Comment],
                        comment: None,
                        ..Default::default()
                    },
                };
                RenderedBatch {
                    operations: vec![Operation::UpdateColumn {
                        entity: entity_slot_id,
                        id,
                        patch,
                    }],
                    invertible: true,
                }
            }
            ScriptOp::DeleteColumn {
                slot,
                column,
                cascade,
            } => {
                let Some(id) = self.column(slot, column) else {
                    return empty();
                };
                // A non-cascading delete of a referenced column would fail
                // validation — the renderer never emits it.
                if !cascade && self.column_has_dependents(slot, column) {
                    return empty();
                }
                let entity_slot_id = entity_id(0x100 + u128::from(slot));
                self.shadow_delete_column(slot, column);
                RenderedBatch {
                    operations: vec![Operation::DeleteColumn {
                        entity: entity_slot_id,
                        id,
                        cascade,
                    }],
                    invertible: true,
                }
            }
            ScriptOp::Move { slot, x, y } => {
                let Some(id) = self.entity_id_of(slot) else {
                    return empty();
                };
                RenderedBatch {
                    operations: vec![move_op(id, i64::from(x), i64::from(y))],
                    invertible: true,
                }
            }
            ScriptOp::CreateRelationship { slot, from, to } => {
                if self.relationships.contains_key(&slot) || from == to {
                    return empty();
                }
                let (Some(source_id), Some(target_id)) =
                    (self.entity_id_of(from), self.entity_id_of(to))
                else {
                    return empty();
                };
                let (Some(source_column), Some(target_column)) =
                    (self.first_column(from), self.first_column(to))
                else {
                    return empty();
                };
                let id = relationship_id(0x2000 + u128::from(slot));
                self.relationships.insert(
                    slot,
                    RelationshipShadow {
                        id,
                        source: from,
                        target: to,
                        pairs: vec![(source_column, target_column)],
                        cardinality: Cardinality::ManyToOne,
                    },
                );
                RenderedBatch {
                    operations: vec![Operation::CreateRelationship(relationship(
                        id,
                        source_id,
                        source_column,
                        target_id,
                        target_column,
                    ))],
                    invertible: true,
                }
            }
            ScriptOp::UpdateRelationship { slot } => {
                let Some(shadow) = self.relationships.get(&slot) else {
                    return empty();
                };
                let flipped = match shadow.cardinality {
                    Cardinality::ManyToOne => Cardinality::OneToMany,
                    _ => Cardinality::ManyToOne,
                };
                let (Some(source_id), Some(target_id)) = (
                    self.entity_id_of(shadow.source),
                    self.entity_id_of(shadow.target),
                ) else {
                    return empty();
                };
                let (first_source, first_target) = (shadow.pairs[0].0, shadow.pairs[0].1);
                let mut updated =
                    relationship(shadow.id, source_id, first_source, target_id, first_target);
                updated.cardinality = flipped;
                self.relationships
                    .get_mut(&slot)
                    .expect("checked")
                    .cardinality = flipped;
                RenderedBatch {
                    operations: vec![Operation::UpdateRelationship(updated)],
                    invertible: true,
                }
            }
            ScriptOp::DeleteRelationship { slot } => {
                let Some(shadow) = self.relationships.remove(&slot) else {
                    return empty();
                };
                RenderedBatch {
                    operations: vec![Operation::DeleteRelationship(shadow.id)],
                    invertible: true,
                }
            }
            ScriptOp::SetIndex {
                slot,
                index: index_slot,
            } => {
                let (Some(entity_slot_id), Some(key)) =
                    (self.entity_id_of(slot), self.first_column(slot))
                else {
                    return empty();
                };
                let id = index_id(0x3000 + u128::from(slot) * 8 + u128::from(index_slot));
                let name = self.next_name(&format!("i{slot}_{index_slot}"));
                self.indexes.insert(
                    (slot, index_slot),
                    IndexShadow {
                        entity: slot,
                        id,
                        uses: vec![key],
                    },
                );
                RenderedBatch {
                    operations: vec![Operation::SetIndex(IndexChange::Set {
                        entity: entity_slot_id,
                        index: index(id, &name, key),
                    })],
                    invertible: true,
                }
            }
            ScriptOp::SetIndexRemove { slot, index } => {
                let Some(removed) = self.indexes.remove(&(slot, index)) else {
                    return empty();
                };
                RenderedBatch {
                    operations: vec![Operation::SetIndex(IndexChange::Remove {
                        entity: entity_id(0x100 + u128::from(slot)),
                        id: removed.id,
                    })],
                    invertible: true,
                }
            }
            ScriptOp::SetConstraintPk { slot, constraint } => {
                let (Some(entity_slot_id), Some(key)) =
                    (self.entity_id_of(slot), self.first_column(slot))
                else {
                    return empty();
                };
                let id = constraint_id(0x4000 + u128::from(slot) * 8 + u128::from(constraint));
                self.constraints.insert(
                    (slot, constraint),
                    ConstraintShadow {
                        entity: slot,
                        id,
                        columns: vec![key],
                        ref_entity: None,
                        ref_column: None,
                    },
                );
                RenderedBatch {
                    operations: vec![Operation::SetConstraint(ConstraintChange::Set {
                        entity: entity_slot_id,
                        constraint: pk_constraint(id, key),
                    })],
                    invertible: true,
                }
            }
            ScriptOp::SetConstraintFk {
                slot,
                constraint,
                target,
            } => {
                let (Some(entity_slot_id), Some(key)) =
                    (self.entity_id_of(slot), self.first_column(slot))
                else {
                    return empty();
                };
                let (Some(target_id), Some(target_column)) =
                    (self.entity_id_of(target), self.first_column(target))
                else {
                    return empty();
                };
                let id = constraint_id(0x4000 + u128::from(slot) * 8 + u128::from(constraint));
                self.constraints.insert(
                    (slot, constraint),
                    ConstraintShadow {
                        entity: slot,
                        id,
                        columns: vec![key],
                        ref_entity: Some(target),
                        ref_column: Some(target_column),
                    },
                );
                RenderedBatch {
                    operations: vec![Operation::SetConstraint(ConstraintChange::Set {
                        entity: entity_slot_id,
                        constraint: fk_constraint(id, key, target_id, target_column),
                    })],
                    invertible: true,
                }
            }
            ScriptOp::SetConstraintRemove { slot, constraint } => {
                let Some(removed) = self.constraints.remove(&(slot, constraint)) else {
                    return empty();
                };
                RenderedBatch {
                    operations: vec![Operation::SetConstraint(ConstraintChange::Remove {
                        entity: entity_id(0x100 + u128::from(slot)),
                        id: removed.id,
                    })],
                    invertible: true,
                }
            }
            ScriptOp::SetType { slot } => {
                let id = type_id(0x5000 + u128::from(slot));
                let name = self.next_name(&format!("t{slot}"));
                self.types.insert(slot, id);
                RenderedBatch {
                    operations: vec![Operation::SetCustomType(TypeChange::Set(custom_type(
                        id, &name,
                    )))],
                    invertible: true,
                }
            }
            ScriptOp::SetTypeRemove { slot } => {
                let Some(id) = self.types.remove(&slot) else {
                    return empty();
                };
                RenderedBatch {
                    operations: vec![Operation::SetCustomType(TypeChange::Remove(id))],
                    invertible: true,
                }
            }
            ScriptOp::SetArea { slot } => {
                let members: Vec<u8> = self.entities.keys().copied().take(2).collect();
                if members.is_empty() {
                    return empty();
                }
                let id = area_id(0x6000 + u128::from(slot));
                let name = self.next_name(&format!("a{slot}"));
                let member_ids: Vec<EntityId> = members
                    .iter()
                    .filter_map(|member| self.entity_id_of(*member))
                    .collect();
                self.areas.insert(slot, AreaShadow { id, members });
                RenderedBatch {
                    operations: vec![Operation::SetArea(AreaChange::Set(area(
                        id, &name, member_ids,
                    )))],
                    invertible: true,
                }
            }
            ScriptOp::SetAreaRemove { slot } => {
                let Some(removed) = self.areas.remove(&slot) else {
                    return empty();
                };
                RenderedBatch {
                    operations: vec![Operation::SetArea(AreaChange::Remove(removed.id))],
                    invertible: true,
                }
            }
            ScriptOp::SetNote { slot } => {
                let Some(anchor_id) = self.entity_id_of(0) else {
                    return empty();
                };
                let id = note_id(0x7000 + u128::from(slot));
                let text = self.next_name(&format!("n{slot}"));
                self.notes.insert(
                    slot,
                    NoteShadow {
                        id,
                        anchor: Some(AnchorShadow::Entity(0)),
                    },
                );
                RenderedBatch {
                    operations: vec![Operation::SetNote(NoteChange::Set(note(
                        id,
                        &text,
                        Some(NoteAnchor::Entity(anchor_id)),
                    )))],
                    invertible: true,
                }
            }
            ScriptOp::SetNoteRemove { slot } => {
                let Some(removed) = self.notes.remove(&slot) else {
                    return empty();
                };
                RenderedBatch {
                    operations: vec![Operation::SetNote(NoteChange::Remove(removed.id))],
                    invertible: true,
                }
            }
            ScriptOp::RenameDiagram { name_index: _ } => {
                let name = self.next_name("d");
                RenderedBatch {
                    operations: vec![Operation::RenameDiagram(name)],
                    invertible: true,
                }
            }
        }
    }
}

fn empty() -> RenderedBatch {
    RenderedBatch {
        operations: Vec::new(),
        invertible: false,
    }
}
