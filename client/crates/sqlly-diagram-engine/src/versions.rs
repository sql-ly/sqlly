//! Field-level version tracking, deletion tombstones and precondition
//! validation (Spec §5.1).
//!
//! [`FieldVersions`] is the shared concurrency state used by both
//! [`crate::DocumentHead`] and external room hosts (such as
//! `sqlly-diagram-room`) via [`crate::Reducer::apply_with_versions`] and
//! [`crate::Reducer::apply_at_revision`]. Keeping precondition evaluation,
//! delete tombstones and current-value extraction in one module ensures that
//! every authority enforces the exact same Spec §5.1 rules.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use sqlly_diagram_model::{
    AreaId, ColumnId, ConstraintId, Diagram, EntityId, IndexId, NoteId, RelationshipId, SchemaId,
    SourceId, TypeId,
};

use crate::batch::{CommandBatch, ObjectId, fields};
use crate::error::DiagramError;
use crate::operation::{
    AreaChange, ConstraintChange, IndexChange, NoteChange, Operation, SchemaChange, SourceChange,
    TypeChange,
};
use crate::reducer::AppliedOperations;

/// The raw version table: one counter per `(object, field)` pair the engine
/// tracks. Versions start at 0 for objects that do not exist (or fields never
/// touched) and increase by exactly 1 per accepted batch that touches the pair.
pub type VersionTable = BTreeMap<(ObjectId, &'static str), u64>;

/// Per-`(object, field)` version counters plus deletion tombstones.
///
/// Tombstones prevent edit-after-delete resurrection (Spec §5.1):
/// * Any field-level precondition (`field != fields::OBJECT`) targeting a
///   deleted object always fails with [`DiagramError::PreconditionFailed`].
/// * Any whole-object precondition (`field == fields::OBJECT`) targeting a
///   deleted object fails unless `expected_version` matches the post-delete
///   `OBJECT` version (which only a client that already observed the deletion,
///   such as an undo of that delete, can supply).
/// * When rebasing a batch with `base_revision < current_revision`, an upsert
///   (`Set*`) or create targeting a tombstoned object is rejected unless the
///   batch explicitly pins `(object_id, fields::OBJECT, current_version)`.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct FieldVersions {
    counters: VersionTable,
    deleted: BTreeSet<ObjectId>,
}

impl FieldVersions {
    /// An empty version map with no counters and no tombstones.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuilds from a raw version table and deleted-object set (for snapshot
    /// restore).
    #[must_use]
    pub fn from_parts(counters: VersionTable, deleted: BTreeSet<ObjectId>) -> Self {
        Self { counters, deleted }
    }

    /// Current version of `(object, field)`; 0 when never touched.
    #[must_use]
    pub fn version_of(&self, object: ObjectId, field: &'static str) -> u64 {
        self.counters.get(&(object, field)).copied().unwrap_or(0)
    }

    /// True when `object` was deleted and has not been explicitly recreated.
    #[must_use]
    pub fn is_deleted(&self, object: ObjectId) -> bool {
        self.deleted.contains(&object)
    }

    /// Underlying `(object, field) -> version` map.
    #[must_use]
    pub fn counters(&self) -> &VersionTable {
        &self.counters
    }

    /// Set of currently tombstoned object IDs.
    #[must_use]
    pub fn deleted_objects(&self) -> &BTreeSet<ObjectId> {
        &self.deleted
    }

    /// Increments `(object, field)` by 1.
    pub fn bump(&mut self, object: ObjectId, field: &'static str) {
        *self.counters.entry((object, field)).or_insert(0) += 1;
    }

    /// Marks `object` as deleted (tombstoned) and ensures its `OBJECT` version
    /// is bumped.
    pub fn mark_deleted(&mut self, object: ObjectId) {
        self.deleted.insert(object);
        self.bump(object, fields::OBJECT);
    }

    /// Marks `object` as created / restored, clearing any tombstone.
    pub fn mark_created(&mut self, object: ObjectId) {
        self.deleted.remove(&object);
    }

    /// Records a deletion tombstone without bumping `OBJECT` (used when the
    /// caller already applied `AppliedOperations::bumps`).
    pub(crate) fn record_tombstone_only(&mut self, object: ObjectId) {
        self.deleted.insert(object);
    }

    /// Folds the effects of an [`AppliedOperations`] into this version state:
    /// bumps every touched `(object, field)`, clears tombstones for newly
    /// created/restored objects, and records tombstones for deleted objects.
    pub fn record_applied(&mut self, applied: &AppliedOperations) {
        self.record_effects(&applied.bumps, &applied.created, &applied.deleted);
    }

    /// Folds version bumps and object lifecycle transitions directly without
    /// requiring a full [`AppliedOperations`] container.
    pub fn record_effects(
        &mut self,
        bumps: &[(ObjectId, &'static str)],
        created: &[ObjectId],
        deleted: &[ObjectId],
    ) {
        for &(object, field) in bumps {
            self.bump(object, field);
        }
        for &object in created {
            self.deleted.remove(&object);
        }
        for &object in deleted {
            self.deleted.insert(object);
        }
    }

    /// Validates all preconditions of `batch` against `self` and `diagram`,
    /// plus guards against stale-base resurrection of tombstoned objects when
    /// `is_rebased` is true (`batch.base_revision < current_revision`).
    pub fn check_batch(
        &self,
        diagram: &Diagram,
        batch: &CommandBatch,
        is_rebased: bool,
    ) -> Result<(), DiagramError> {
        for precondition in &batch.preconditions {
            if !fields::is_known(precondition.field) {
                return Err(DiagramError::UnknownPreconditionField(precondition.field));
            }
            let current_version = self.version_of(precondition.object_id, precondition.field);
            if self.is_deleted(precondition.object_id) {
                // Any field-level pin on a deleted object fails unconditionally
                // (delete invalidates stale field edits even if that field's
                // counter was still 0). A whole-object pin fails unless it
                // explicitly matches the post-delete OBJECT version (undo).
                let object_version = self.version_of(precondition.object_id, fields::OBJECT);
                if precondition.field != fields::OBJECT
                    || precondition.expected_version != object_version
                {
                    return Err(DiagramError::PreconditionFailed {
                        object: precondition.object_id,
                        field: precondition.field,
                        expected_version: precondition.expected_version,
                        current_version: object_version.max(current_version),
                        current_value: None,
                    });
                }
                continue;
            }
            if current_version != precondition.expected_version {
                return Err(DiagramError::PreconditionFailed {
                    object: precondition.object_id,
                    field: precondition.field,
                    expected_version: precondition.expected_version,
                    current_version,
                    current_value: current_field_value(
                        diagram,
                        precondition.object_id,
                        precondition.field,
                    ),
                });
            }
        }

        // Guard against stale-base `Set*` / `Create*` resurrection of deleted
        // objects (Spec §5.1: "Delete invalidates stale edit; never resurrect
        // automatically").
        if is_rebased && !self.deleted.is_empty() {
            for target in batch.operations.iter().filter_map(upsert_or_create_target) {
                if self.is_deleted(target) {
                    let object_version = self.version_of(target, fields::OBJECT);
                    let explicitly_acknowledged = batch.preconditions.iter().any(|p| {
                        p.object_id == target
                            && p.field == fields::OBJECT
                            && p.expected_version == object_version
                    });
                    if !explicitly_acknowledged {
                        return Err(DiagramError::PreconditionFailed {
                            object: target,
                            field: fields::OBJECT,
                            expected_version: object_version.saturating_sub(1),
                            current_version: object_version,
                            current_value: None,
                        });
                    }
                }
            }
        }

        Ok(())
    }
}

/// Object ID that an operation would create or upsert via `Set*`, if any.
fn upsert_or_create_target(operation: &Operation) -> Option<ObjectId> {
    match operation {
        Operation::CreateEntity(entity) => Some(ObjectId::from(entity.id.as_uuid())),
        Operation::InsertColumn { column, .. } => Some(ObjectId::from(column.id.as_uuid())),
        Operation::CreateRelationship(rel) => Some(ObjectId::from(rel.id.as_uuid())),
        Operation::SetIndex(IndexChange::Set { index, .. }) => {
            Some(ObjectId::from(index.id.as_uuid()))
        }
        Operation::SetConstraint(ConstraintChange::Set { constraint, .. }) => {
            Some(ObjectId::from(constraint.id.as_uuid()))
        }
        Operation::SetCustomType(TypeChange::Set(ct)) => Some(ObjectId::from(ct.id.as_uuid())),
        Operation::SetArea(AreaChange::Set(area)) => Some(ObjectId::from(area.id.as_uuid())),
        Operation::SetNote(NoteChange::Set(note)) => Some(ObjectId::from(note.id.as_uuid())),
        Operation::SetSchema(SchemaChange::Set(schema)) => {
            Some(ObjectId::from(schema.id.as_uuid()))
        }
        Operation::SetSource(SourceChange::Set { id, .. }) => Some(ObjectId::from(id.as_uuid())),
        _ => None,
    }
}

impl Serialize for FieldVersions {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeStruct};

        struct SingleObjectFields<'a>(&'a VersionTable, ObjectId);
        impl Serialize for SingleObjectFields<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(None)?;
                for (&(_, field), &version) in self
                    .0
                    .range((self.1, "")..)
                    .take_while(|&(&(obj, _), _)| obj == self.1)
                {
                    map.serialize_entry(field, &version)?;
                }
                map.end()
            }
        }

        struct GroupedCounters<'a>(&'a VersionTable);
        impl Serialize for GroupedCounters<'_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(None)?;
                let mut prev: Option<ObjectId> = None;
                for &(object, _) in self.0.keys() {
                    if prev != Some(object) {
                        prev = Some(object);
                        map.serialize_entry(&object, &SingleObjectFields(self.0, object))?;
                    }
                }
                map.end()
            }
        }

        let mut state = serializer.serialize_struct("Shadow", 2)?;
        state.serialize_field("counters", &GroupedCounters(&self.counters))?;
        state.serialize_field("deleted", &self.deleted)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for FieldVersions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Shadow {
            counters: BTreeMap<ObjectId, BTreeMap<String, u64>>,
            #[serde(default)]
            deleted: BTreeSet<ObjectId>,
        }
        let shadow = Shadow::deserialize(deserializer)?;
        let mut counters = VersionTable::new();
        for (object, fields_map) in shadow.counters {
            for (field_name, version) in fields_map {
                let field = fields::lookup(&field_name).ok_or_else(|| {
                    serde::de::Error::custom(format!("unknown precondition field `{field_name}`"))
                })?;
                counters.insert((object, field), version);
            }
        }
        Ok(Self {
            counters,
            deleted: shadow.deleted,
        })
    }
}

/// Extracts a human/machine-readable representation of the current value of
/// `(object, field)` from `diagram`, for [`DiagramError::PreconditionFailed`]
/// conflict reporting (Spec §5.1). Returns `None` when the object does not
/// exist, the field is cleared, or `field` is [`fields::OBJECT`].
#[must_use]
pub fn current_field_value(diagram: &Diagram, object: ObjectId, field: &str) -> Option<String> {
    if field == fields::OBJECT {
        return None;
    }
    let raw = object.as_uuid();

    // Diagram itself
    if raw == diagram.id.as_uuid() {
        return match field {
            fields::NAME => Some(diagram.name.clone()),
            fields::Z_ORDER => Some(format!("{:?}", diagram.layout.z_order)),
            fields::EXTENSIONS => serde_json::to_string(&diagram.extensions).ok(),
            _ => None,
        };
    }

    // Schema
    if let Some(schema) = diagram.schemas.get(&SchemaId::from(raw)) {
        return match field {
            fields::NAME => Some(schema.name.clone()),
            fields::SOURCE => schema.source.map(|s| s.to_string()),
            fields::COMMENT => schema.comment.clone(),
            fields::COMPARISON => Some(format!("{:?}", schema.comparison)),
            _ => None,
        };
    }

    // Source
    if let Some(source) = diagram.sources.get(&SourceId::from(raw)) {
        return Some(format!("{}:{}", source.engine, source.catalog));
    }

    // Entity
    let entity_id = EntityId::from(raw);
    if let Some(entity) = diagram.entities.get(&entity_id) {
        return match field {
            fields::NAME => Some(entity.name.clone()),
            fields::SCHEMA => Some(entity.schema.to_string()),
            fields::KIND => Some(format!("{:?}", entity.kind)),
            fields::COMMENT => entity.comment.clone(),
            fields::DEFINITION => entity.definition.clone(),
            fields::SOURCE_IDENTITY => entity
                .source_identity
                .as_ref()
                .map(|s| s.qualified_name.clone()),
            fields::COLUMNS => Some(format!("{:?}", entity.columns)),
            fields::POSITION => diagram
                .layout
                .positions
                .get(&entity_id)
                .map(ToString::to_string),
            fields::SIZE => diagram
                .layout
                .sizes
                .get(&entity_id)
                .map(ToString::to_string),
            fields::DISPLAY_MODE => diagram
                .layout
                .display_modes
                .get(&entity_id)
                .map(|m| format!("{m:?}")),
            fields::COLOR => diagram
                .layout
                .entity_colors
                .get(&entity_id)
                .map(|c| c.to_hex()),
            _ => None,
        };
    }

    // Column
    if let Some((_entity, column)) = diagram.find_column(ColumnId::from(raw)) {
        return match field {
            fields::NAME => Some(column.name.clone()),
            fields::ORDINAL => Some(column.ordinal.to_string()),
            fields::NORMALIZED_TYPE => Some(column.normalized_type.clone()),
            fields::RAW_TYPE => Some(column.raw_type.clone()),
            fields::LENGTH => column.length.map(|v| v.to_string()),
            fields::PRECISION => column.precision.map(|v| v.to_string()),
            fields::SCALE => column.scale.map(|v| v.to_string()),
            fields::NULLABLE => Some(column.nullable.to_string()),
            fields::DEFAULT => column.default.as_ref().map(|d| format!("{d:?}")),
            fields::GENERATION => column.generation.map(|g| format!("{g:?}")),
            fields::COLLATION => column.collation.clone(),
            fields::COMMENT => column.comment.clone(),
            _ => None,
        };
    }

    // Relationship
    let rel_id = RelationshipId::from(raw);
    if let Some(rel) = diagram.relationships.get(&rel_id) {
        return match field {
            fields::SOURCE => Some(rel.source_entity.to_string()),
            fields::TARGET => Some(rel.target_entity.to_string()),
            fields::COLUMN_PAIRS => Some(format!("{:?}", rel.column_pairs)),
            fields::KIND => Some(format!("{:?}", rel.kind)),
            fields::CARDINALITY => Some(format!("{:?}", rel.cardinality)),
            fields::ON_DELETE => rel.on_delete.map(|a| format!("{a:?}")),
            fields::ON_UPDATE => rel.on_update.map(|a| format!("{a:?}")),
            fields::PROVENANCE => Some(format!("{:?}", rel.provenance)),
            fields::CONSTRAINT_NAME => rel.constraint_name.clone(),
            fields::WAYPOINTS => diagram
                .layout
                .edge_waypoints
                .get(&rel_id)
                .map(|pts| format!("{pts:?}")),
            _ => None,
        };
    }

    // Custom type
    if let Some(ct) = diagram.custom_types.get(&TypeId::from(raw)) {
        return match field {
            fields::SCHEMA => ct.schema.map(|s| s.to_string()),
            fields::NAME => Some(ct.name.clone()),
            fields::KIND => Some(format!("{:?}", ct.kind)),
            fields::DEFINITION => ct.definition.clone(),
            fields::DEPENDENCIES => Some(format!("{:?}", ct.dependencies)),
            _ => None,
        };
    }

    // Area
    if let Some(area) = diagram.areas.get(&AreaId::from(raw)) {
        return match field {
            fields::PARENT => area.parent.map(|p| p.to_string()),
            fields::NAME => Some(area.name.clone()),
            fields::COLOR => Some(area.color.to_hex()),
            fields::MEMBERS => Some(format!("{:?}", area.members)),
            fields::RECT => Some(area.rect.to_string()),
            fields::COLLAPSED => Some(area.collapsed.to_string()),
            _ => None,
        };
    }

    // Note
    if let Some(note) = diagram.notes.get(&NoteId::from(raw)) {
        return match field {
            fields::TEXT => Some(note.text.clone()),
            fields::ANCHOR => note.anchor.map(|a| format!("{a:?}")),
            fields::STYLE => Some(format!("{:?}", note.style)),
            fields::RECT => Some(note.rect.to_string()),
            _ => None,
        };
    }

    // Constraint or Index on any entity
    let con_id = ConstraintId::from(raw);
    let idx_id = IndexId::from(raw);
    for entity in diagram.entities.values() {
        if let Some(con) = entity.constraints.get(&con_id) {
            return match field {
                fields::NAME => con.name.clone(),
                fields::KIND => Some(format!("{:?}", con.kind)),
                fields::COLUMNS => Some(format!("{:?}", con.columns)),
                fields::EXPRESSION => con.expression.clone(),
                fields::ENFORCEMENT => Some(format!("{:?}", con.enforcement)),
                _ => None,
            };
        }
        if let Some(idx) = entity.indexes.get(&idx_id) {
            return match field {
                fields::NAME => Some(idx.name.clone()),
                fields::METHOD => idx.method.clone(),
                fields::KEYS => Some(format!("{:?}", idx.keys)),
                fields::INCLUDES => Some(format!("{:?}", idx.includes)),
                fields::PREDICATE => idx.predicate.clone(),
                fields::UNIQUE => Some(idx.unique.to_string()),
                fields::VENDOR_PROPERTIES => Some(format!("{:?}", idx.vendor_properties)),
                _ => None,
            };
        }
    }

    None
}
