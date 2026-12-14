//! The typed operations a command batch carries.
//!
//! Every payload is a typed record — there is no opaque SQL or JSON escape
//! hatch on either side of the wire. The shapes mirror `sqlly.diagram.v1`'s
//! `Operation` oneof exactly; the conversion layer in `sqlly-diagram-protocol`
//! maps them 1:1.
//!
//! # Patch masks
//!
//! Per Spec §5, patches distinguish *unset* from *clear*:
//!
//! * [`ColumnPatch`] and [`EntityPatch`] carry explicit field masks. A field
//!   absent from the mask is untouched; a masked optional-model field with no
//!   value (`None`) clears it; a masked non-optional field must carry a value.
//! * [`PresentationChange`] supports both upserts (display modes, colors,
//!   sizes, edge waypoints, z-order) and explicit clears (`clear_positions`,
//!   `clear_sizes`, `clear_display_modes`, `clear_entity_colors`,
//!   `clear_edge_waypoints`, `clear_z_order`) so first-time presentation
//!   writes undo cleanly to the exact prior state.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use sqlly_diagram_model::{
    Area, AreaId, Column, ColumnId, Constraint, CustomType, DefaultExpr, Entity, EntityId,
    EntityKind, GenerationKind, Index, IndexId, LogicalPx, Note, NoteId, Point, Relationship,
    RelationshipId, Schema, SchemaId, Size, SourceDescriptor, SourceId, SourceIdentity, TypeId,
};

/// One engine operation. Applied in batch order; see the crate docs for the
/// semantics each variant enforces at apply time.
///
/// The payloads are owned model records — they are large, and boxing them
/// would push the cost onto every conversion; the enum is intentionally
/// allowed to be wide (`large_enum_variant`).
#[allow(clippy::large_enum_variant)]
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum Operation {
    /// Insert a whole entity, with its columns, constraints and indexes.
    /// The schema must exist and the entity ID must not.
    CreateEntity(Entity),
    /// Rename an entity.
    RenameEntity {
        /// The entity to rename.
        id: EntityId,
        /// The new name.
        name: String,
    },
    /// Delete an entity. With `cascade: true` the engine expands the model's
    /// cascade preview into explicit removals (relationships, anchored notes,
    /// emptied areas, orphaned foreign keys) within the same batch; committed
    /// events therefore never carry a `cascade: true` operation.
    DeleteEntity {
        /// The entity to delete.
        id: EntityId,
        /// Whether dependent objects are removed with it.
        cascade: bool,
    },
    /// Insert a column into an entity's ordered list: after `after`, or at
    /// the front when `after` is `None` (to append, anchor to the entity's
    /// last column). A missing anchor is a conflict. The None-is-front rule
    /// is what makes deletion inverses exact: undoing the deletion of a
    /// front column re-inserts it at the front.
    InsertColumn {
        /// The entity receiving the column.
        entity: EntityId,
        /// The column record, carrying its own ID.
        column: Column,
        /// The column to insert after; `None` inserts at index 0 (the front of the list).
        after: Option<ColumnId>,
    },
    /// Patch selected fields of a column; untouched fields keep their values.
    UpdateColumn {
        /// The entity owning the column.
        entity: EntityId,
        /// The column to patch.
        id: ColumnId,
        /// The masked patch.
        patch: ColumnPatch,
    },
    /// Remove a column from an entity. With `cascade: true`, constraints,
    /// indexes, relationships and anchored notes that would lose a member are
    /// removed explicitly in the same batch.
    DeleteColumn {
        /// The entity owning the column.
        entity: EntityId,
        /// The column to remove.
        id: ColumnId,
        /// Whether dependent objects are removed with it.
        cascade: bool,
    },
    /// Reposition entities to explicit positions (group drags are expanded to
    /// per-entity positions before commit, Spec §5.1).
    MoveEntities(Vec<EntityPosition>),
    /// Insert a relationship edge. Both endpoints must exist.
    CreateRelationship(Relationship),
    /// Replace a relationship record wholesale; the ID identifies it.
    UpdateRelationship(Relationship),
    /// Remove a relationship edge.
    DeleteRelationship(RelationshipId),
    /// Upsert or remove an index of an entity.
    SetIndex(IndexChange),
    /// Upsert or remove a constraint of an entity.
    SetConstraint(ConstraintChange),
    /// Upsert or remove a user-defined type (diagram-level).
    SetCustomType(TypeChange),
    /// Upsert or remove an area.
    SetArea(AreaChange),
    /// Upsert or remove a note.
    SetNote(NoteChange),
    /// Upsert or clear shared presentation state; absent fields are untouched.
    SetPresentation(PresentationChange),
    /// Rename the diagram itself.
    RenameDiagram(String),
    /// Upsert or remove a schema.
    SetSchema(SchemaChange),
    /// Patch selected metadata fields of an entity (explicit patch mask).
    UpdateEntity {
        /// The entity to patch.
        id: EntityId,
        /// The masked patch.
        patch: EntityPatch,
    },
    /// Reorder an entity's columns to an exact permutation of its existing columns.
    ReorderColumns {
        /// The entity whose column order changes.
        entity: EntityId,
        /// The new column ordering (exact permutation of the entity's columns).
        columns: Vec<ColumnId>,
    },
    /// Move an area and its member entities by a fixed-point delta. Expanded to
    /// explicit `SetArea` + `MoveEntities` in committed events (Spec §5.1).
    MoveArea {
        /// The area to move.
        id: AreaId,
        /// Horizontal delta in fixed-point logical pixels.
        dx: LogicalPx,
        /// Vertical delta in fixed-point logical pixels.
        dy: LogicalPx,
    },
    /// Upsert or remove a database source descriptor.
    SetSource(SourceChange),
    /// Set or remove a namespaced extension entry on the diagram.
    SetExtension(ExtensionChange),
}

/// One entity reposition within [`Operation::MoveEntities`].
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct EntityPosition {
    /// The entity being moved.
    pub entity: EntityId,
    /// The new world position.
    pub position: Point,
}

/// Upsert or remove an index of an entity.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum IndexChange {
    /// Insert the index, or replace the entity's index with the same ID.
    Set {
        /// The entity owning the index.
        entity: EntityId,
        /// The index record, carrying its own ID.
        index: Index,
    },
    /// Remove the entity's index with this ID. A missing index is a conflict.
    Remove {
        /// The entity owning the index.
        entity: EntityId,
        /// The index to remove.
        id: IndexId,
    },
}

/// Upsert or remove a constraint of an entity.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum ConstraintChange {
    /// Insert the constraint, or replace the entity's constraint with the
    /// same ID. Composite constraints are updated whole (Spec §5.1).
    Set {
        /// The entity owning the constraint.
        entity: EntityId,
        /// The constraint record, carrying its own ID.
        constraint: Constraint,
    },
    /// Remove the entity's constraint with this ID. A missing constraint is
    /// a conflict.
    Remove {
        /// The entity owning the constraint.
        entity: EntityId,
        /// The constraint to remove.
        id: sqlly_diagram_model::ConstraintId,
    },
}

/// Upsert or remove a user-defined type.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum TypeChange {
    /// Insert the type, or replace the type with the same ID.
    Set(CustomType),
    /// Remove the type with this ID. A missing type is a conflict.
    Remove(TypeId),
}

/// Upsert or remove an area.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum AreaChange {
    /// Insert the area, or replace the area with the same ID.
    Set(Area),
    /// Remove the area with this ID. A missing area is a conflict.
    Remove(AreaId),
}

/// Upsert or remove a note.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum NoteChange {
    /// Insert the note, or replace the note with the same ID.
    Set(Note),
    /// Remove the note with this ID. A missing note is a conflict.
    Remove(NoteId),
}

/// Upsert or remove a schema.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum SchemaChange {
    /// Insert the schema, or replace the schema with the same ID.
    Set(Schema),
    /// Remove the schema with this ID. A missing schema is a conflict.
    Remove(SchemaId),
}

/// Upsert or remove a database source descriptor.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum SourceChange {
    /// Insert the source, or replace the source with the same ID.
    Set {
        /// The source's stable identity.
        id: SourceId,
        /// The source descriptor record.
        source: SourceDescriptor,
    },
    /// Remove the source with this ID. A missing source is a conflict.
    Remove(SourceId),
}

/// Set or remove a namespaced extension entry on the diagram.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum ExtensionChange {
    /// Insert or replace an extension entry under `(namespace, key)`.
    Set {
        /// Reverse-DNS namespace (e.g. `"com.example"`).
        namespace: String,
        /// Key inside the namespace.
        key: String,
        /// JSON value, canonicalized on insert.
        value: serde_json::Value,
    },
    /// Remove an existing extension entry. A missing entry is a conflict.
    Remove {
        /// Reverse-DNS namespace.
        namespace: String,
        /// Key inside the namespace.
        key: String,
    },
}

/// Which fields an [`EntityPatch`] assigns. Mirrors the wire `EntityField`
/// enum one to one.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityField {
    /// The entity's schema.
    Schema,
    /// The entity's kind (table, view, materialized view, external placeholder).
    Kind,
    /// The entity's comment.
    Comment,
    /// The entity's SQL definition.
    Definition,
    /// The entity's imported source identity.
    SourceIdentity,
}

/// A masked patch over an entity (Spec §5: distinguish unset from clear).
///
/// * A field absent from [`set_fields`](Self::set_fields) is untouched, and
///   its value slot must be `None`.
/// * A masked optional field (`comment`, `definition`, `source_identity`) with
///   `None` clears it.
/// * A masked non-optional field (`schema`, `kind`) must carry a value.
#[derive(Clone, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
pub struct EntityPatch {
    /// The fields the patch assigns; duplicates and empty masks are invalid.
    pub set_fields: Vec<EntityField>,
    /// New schema (masked field must carry a value).
    pub schema: Option<SchemaId>,
    /// New kind (masked field must carry a value).
    pub kind: Option<EntityKind>,
    /// New comment; `None` while masked clears it.
    pub comment: Option<String>,
    /// New SQL definition; `None` while masked clears it.
    pub definition: Option<String>,
    /// New source identity; `None` while masked clears it.
    pub source_identity: Option<SourceIdentity>,
}

impl EntityPatch {
    /// True when no field is masked — a patch that could never change anything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.set_fields.is_empty()
    }
}

/// Patch over the shared canonical presentation — the model's
/// [`sqlly_diagram_model::DiagramLayout`] fields. Absent/empty fields are
/// untouched; populated maps upsert per entry; `clear_*` lists remove entries
/// (so first-time presentation writes and moves undo cleanly to the exact prior
/// state); non-empty `z_order` replaces the draw order while `clear_z_order`
/// clears it to empty.
#[derive(Clone, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
pub struct PresentationChange {
    /// Display modes to upsert.
    #[serde(default)]
    pub display_modes: BTreeMap<EntityId, sqlly_diagram_model::DisplayMode>,
    /// Shared entity colors to upsert.
    #[serde(default)]
    pub entity_colors: BTreeMap<EntityId, sqlly_diagram_model::Rgba8>,
    /// Manual edge waypoints to upsert, per relationship.
    #[serde(default)]
    pub edge_waypoints: BTreeMap<RelationshipId, Vec<Point>>,
    /// Replacement entity draw order, back to front. Empty means untouched
    /// unless `clear_z_order` is true.
    #[serde(default)]
    pub z_order: Vec<EntityId>,
    /// Entity card sizes to upsert.
    #[serde(default)]
    pub sizes: BTreeMap<EntityId, Size>,
    /// Entities whose stored position should be cleared.
    #[serde(default)]
    pub clear_positions: Vec<EntityId>,
    /// Entities whose stored size should be cleared.
    #[serde(default)]
    pub clear_sizes: Vec<EntityId>,
    /// Entities whose stored display mode should be cleared.
    #[serde(default)]
    pub clear_display_modes: Vec<EntityId>,
    /// Entities whose stored color should be cleared.
    #[serde(default)]
    pub clear_entity_colors: Vec<EntityId>,
    /// Relationships whose stored manual edge waypoints should be cleared.
    #[serde(default)]
    pub clear_edge_waypoints: Vec<RelationshipId>,
    /// When true, clears `layout.z_order` back to empty.
    #[serde(default)]
    pub clear_z_order: bool,
}

impl PresentationChange {
    /// True when no upsert or clear is specified.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.display_modes.is_empty()
            && self.entity_colors.is_empty()
            && self.edge_waypoints.is_empty()
            && self.z_order.is_empty()
            && self.sizes.is_empty()
            && self.clear_positions.is_empty()
            && self.clear_sizes.is_empty()
            && self.clear_display_modes.is_empty()
            && self.clear_entity_colors.is_empty()
            && self.clear_edge_waypoints.is_empty()
            && !self.clear_z_order
    }

    /// Convenience constructor setting a single entity card size.
    #[must_use]
    pub fn set_size(entity: EntityId, size: Size) -> Self {
        Self {
            sizes: [(entity, size)].into_iter().collect(),
            ..Self::default()
        }
    }

    /// Convenience constructor clearing a single entity card size.
    #[must_use]
    pub fn clear_size(entity: EntityId) -> Self {
        Self {
            clear_sizes: vec![entity],
            ..Self::default()
        }
    }

    /// Convenience constructor clearing a single entity position.
    #[must_use]
    pub fn clear_position(entity: EntityId) -> Self {
        Self {
            clear_positions: vec![entity],
            ..Self::default()
        }
    }

    /// Convenience constructor clearing a single entity display mode.
    #[must_use]
    pub fn clear_display_mode(entity: EntityId) -> Self {
        Self {
            clear_display_modes: vec![entity],
            ..Self::default()
        }
    }

    /// Convenience constructor clearing a single entity color.
    #[must_use]
    pub fn clear_entity_color(entity: EntityId) -> Self {
        Self {
            clear_entity_colors: vec![entity],
            ..Self::default()
        }
    }

    /// Convenience constructor clearing a single relationship's manual edge waypoints.
    #[must_use]
    pub fn clear_edge_waypoints(relationship: RelationshipId) -> Self {
        Self {
            clear_edge_waypoints: vec![relationship],
            ..Self::default()
        }
    }
}

/// Which fields a [`ColumnPatch`] assigns. Mirrors the wire `ColumnField`
/// enum one to one.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnField {
    /// The column's name.
    Name,
    /// The column's ordinal.
    Ordinal,
    /// The column's normalized SQLLY type.
    NormalizedType,
    /// The column's vendor type string.
    RawType,
    /// The column's length parameter.
    Length,
    /// The column's precision parameter.
    Precision,
    /// The column's scale parameter.
    Scale,
    /// Whether the column accepts NULL.
    Nullable,
    /// The column's default expression.
    Default,
    /// The column's identity/generated classification.
    Generation,
    /// The column's collation.
    Collation,
    /// The column's comment.
    Comment,
}

/// A masked patch over a column (Spec §5: distinguish unset from clear).
///
/// * A field absent from [`set_fields`](Self::set_fields) is untouched, and
///   its value slot must be `None`.
/// * A masked field of an `Option<T>` model column with no value (`None`)
///   clears it.
/// * A masked field that is not optional in the model (`name`, `ordinal`,
///   `normalized_type`, `raw_type`, `nullable`) must carry a value.
///
/// The reducer rejects masks that disagree with their values, duplicate mask
/// entries and empty masks.
#[derive(Clone, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
pub struct ColumnPatch {
    /// The fields the patch assigns; duplicates and empty masks are invalid.
    pub set_fields: Vec<ColumnField>,
    /// New name (masked field must carry a value).
    pub name: Option<String>,
    /// New ordinal (masked field must carry a value).
    pub ordinal: Option<u32>,
    /// New normalized type (masked field must carry a value).
    pub normalized_type: Option<String>,
    /// New vendor type string (masked field must carry a value).
    pub raw_type: Option<String>,
    /// New length; `None` while masked clears it.
    pub length: Option<u32>,
    /// New precision; `None` while masked clears it.
    pub precision: Option<u32>,
    /// New scale; `None` while masked clears it.
    pub scale: Option<i32>,
    /// New nullability (masked field must carry a value).
    pub nullable: Option<bool>,
    /// New default; `None` while masked clears it.
    pub default: Option<DefaultExpr>,
    /// New generation classification; `None` while masked clears it.
    pub generation: Option<GenerationKind>,
    /// New collation; `None` while masked clears it.
    pub collation: Option<String>,
    /// New comment; `None` while masked clears it.
    pub comment: Option<String>,
}

impl ColumnPatch {
    /// True when no field is masked — a patch that could never change
    /// anything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.set_fields.is_empty()
    }
}
